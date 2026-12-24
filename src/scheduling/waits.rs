//! Nested admissions can form a cycle despite an acyclic startup plan.
//! Lock order is provider -> wait graph. The graph never locks another
//! provider, runtime, or executor. No future, handler or task is retained.
use super::{Caller, ServiceSchedule};
use crate::{Context, ScheduleError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Target {
    id: usize,
    capacity: usize,
}

type Edges = BTreeMap<usize, Outgoing>;
#[derive(Default)]
pub(crate) struct Graph(Mutex<Edges>);
pub(crate) type WaitGraph = Arc<Graph>;

pub(super) struct Destination {
    target: Target,
    graph: WaitGraph,
}

// One small table per (source, destination) pair, not one tree node
// per request. Removing a ticket never invalidates another ticket.
enum Cell {
    Live(usize),
    Free(usize),
}
struct Tickets {
    entries: Vec<Cell>,
    free: usize,
    len: usize,
}
impl Default for Tickets {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            free: usize::MAX,
            len: 0,
        }
    }
}
impl Tickets {
    fn insert(&mut self, token: usize) -> usize {
        self.len += 1;
        let index = self.free;
        if index == usize::MAX {
            self.entries.push(Cell::Live(token));
            return self.entries.len() - 1;
        }
        let Cell::Free(next) = self.entries[index] else {
            unreachable!("occupied wait ticket")
        };
        self.free = next;
        self.entries[index] = Cell::Live(token);
        index
    }

    fn remove(&mut self, index: usize) {
        debug_assert!(matches!(self.entries[index], Cell::Live(_)));
        self.entries[index] = Cell::Free(self.free);
        self.free = index;
        self.len -= 1;
    }
}

#[derive(Default)]
struct Outgoing {
    // Only set while an automatic singleton is above its initial width.
    // Existing wait tickets keep a stable key when the width changes.
    window: Option<std::num::NonZeroUsize>,
    count: usize,
    peers: BTreeMap<Target, Tickets>,
}
impl Outgoing {
    fn add(&mut self, target: Target, token: usize) -> usize {
        self.count += 1;
        self.peers.entry(target).or_default().insert(token)
    }

    fn capacity(&self, target: Target) -> usize {
        self.window.map_or(target.capacity, |w| w.get())
    }

    // Sibling calls can share one permit. Count distinct blocked handlers,
    // stopping as soon as the caller has enough evidence.
    fn blocked(&self, limit: usize, include: impl Fn(usize) -> bool) -> usize {
        let mut seen = BTreeSet::new();
        for (child, tickets) in &self.peers {
            if !include(child.id) {
                continue;
            }
            for cell in &tickets.entries {
                if let Cell::Live(token) = cell {
                    if limit <= 1 {
                        return limit;
                    }
                    seen.insert(*token);
                    if seen.len() == limit {
                        return limit;
                    }
                }
            }
        }
        seen.len()
    }
}

// A single caller needs no per-request allocation. The queue exclusively
// owns this registration until a grant (before wake) or cancellation.
type Ticket = (usize, usize); // source activation, index in its outgoing row
pub(super) enum Wait {
    One(Ticket),
    Chain(Box<[Ticket]>),
}
impl Wait {
    fn tickets(&self) -> &[Ticket] {
        match self {
            Self::One(t) => std::slice::from_ref(t),
            Self::Chain(path) => path,
        }
    }
}

impl Destination {
    pub(super) fn for_owner(
        policy: ServiceSchedule,
        ctx: &Context,
        graph: &OnceLock<WaitGraph>,
    ) -> Option<Self> {
        if !policy.waitable() {
            return None;
        }
        Some(Self {
            target: Target {
                id: ctx.instance_key(),
                // The host can still grow an elastic provider. Only prove
                // saturation at its ceiling, not from transient occupancy.
                capacity: policy
                    .max_in_flight
                    .min(policy.per_replica.saturating_mul(policy.max)),
            },
            graph: graph.get_or_init(Default::default).clone(),
        })
    }

    // Called under the service lock only when a probe changes its window.
    // A contraction must not turn an existing set of nested waits into a
    // closed cycle. Retain one slot beyond the distinct blocked callers.
    pub(super) fn adjust_window(&self, requested: usize) -> usize {
        let mut edges = self.graph.0.lock().expect("channel waits");
        let row = edges.entry(self.target.id).or_default();
        let previous = row.capacity(self.target);
        let next = if requested < previous && row.count >= requested {
            requested.max(row.blocked(previous - 1, |_| true) + 1)
        } else {
            requested
        };
        if next == self.target.capacity {
            row.window = None;
            if row.count == 0 {
                edges.remove(&self.target.id);
            }
        } else {
            row.window = std::num::NonZeroUsize::new(next);
        }
        next
    }

    pub(super) fn register(&self, caller: &Caller<'_>) -> Result<Option<Wait>, ScheduleError> {
        // A channel that never waits cannot be the destination of a wait.
        // Skip only those ancestors, not any queueable grandparents.
        let mut sources = std::iter::successors(Some(caller), |c| c.previous)
            .filter_map(|c| c.token.map(|token| (c.current.instance_key(), token.get())));
        let Some(first) = sources.next() else {
            return Ok(None);
        };
        let target = self.target;
        let mut edges = self.graph.0.lock().expect("channel waits");
        let mut add = |(id, token)| (id, edges.entry(id).or_default().add(target, token));
        let first = add(first);
        let wait = if let Some(second) = sources.next() {
            let mut path = vec![first, add(second)];
            path.extend(sources.map(add));
            Wait::Chain(path.into_boxed_slice())
        } else {
            Wait::One(first)
        };
        if would_cycle(&edges, wait.tickets(), target) {
            unregister(&mut edges, wait.tickets(), target);
            return Err(ScheduleError::WouldDeadlock);
        }
        Ok(Some(wait))
    }

    pub(super) fn remove(&self, wait: Wait) {
        unregister(
            &mut self.graph.0.lock().expect("channel waits"),
            wait.tickets(),
            self.target,
        );
    }
}

fn unregister(edges: &mut Edges, tickets: &[Ticket], target: Target) {
    for &(id, index) in tickets {
        let out = edges.get_mut(&id).expect("waiting provider");
        let row = out.peers.get_mut(&target).expect("waiting channel");
        row.remove(index);
        if row.len == 0 {
            out.peers.remove(&target);
        }
        out.count -= 1;
        if out.count == 0 && out.window.is_none() {
            edges.remove(&id);
        }
    }
}

// A path back to the caller is insufficient: one independent slot can
// finish and unblock the cycle. Iteratively remove every channel with
// too few distinct permits blocked inside the remaining reachable set.
fn would_cycle(edges: &Edges, sources: &[Ticket], target: Target) -> bool {
    if edges
        .get(&target.id)
        .is_none_or(|out| out.count < out.capacity(target))
    {
        return false;
    }
    let mut candidates = BTreeMap::new();
    let mut work = vec![target];
    while let Some(v) = work.pop() {
        if candidates.contains_key(&v.id) {
            continue;
        }
        let Some(out) = edges.get(&v.id) else {
            continue;
        };
        let capacity = out.capacity(v);
        if out.count >= capacity {
            candidates.insert(v.id, capacity);
            work.extend(out.peers.keys().copied());
        }
    }
    let mut remove = Vec::new();
    loop {
        if !candidates.contains_key(&target.id)
            || !sources.iter().any(|s| candidates.contains_key(&s.0))
        {
            return false;
        }
        for (&id, &capacity) in &candidates {
            if edges[&id].blocked(capacity, |next| candidates.contains_key(&next)) < capacity {
                remove.push(id);
            }
        }
        if remove.is_empty() {
            return true;
        }
        for id in remove.drain(..) {
            candidates.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanded_window_tracks_live_waits_and_preserves_a_way_to_finish() {
        let a = Context::new("app".into(), "a", 1);
        let b = Context::new("app".into(), "b", 1);
        let graph = OnceLock::new();
        let schedule = ServiceSchedule {
            backpressure: true,
            ..ServiceSchedule::default()
        };
        let left = Destination::for_owner(schedule, &a, &graph).unwrap();
        let right = Destination::for_owner(schedule, &b, &graph).unwrap();
        let from_a = Caller {
            current: &a,
            token: std::num::NonZeroUsize::new(1),
            previous: None,
        };
        let from_b = Caller {
            current: &b,
            token: std::num::NonZeroUsize::new(2),
            previous: None,
        };

        let first = right.register(&from_a).unwrap().unwrap();
        // A grew after the first ticket. B can now wait for a spare in A.
        assert_eq!(left.adjust_window(3), 3);
        let back = left.register(&from_b).unwrap().unwrap();
        let sibling = right.register(&from_a).unwrap().unwrap();
        // Two downstream awaits share one blocked slot. Keep one further
        // slot for progress when asked to shrink all the way back to one.
        assert_eq!(left.adjust_window(1), 2);
        let last = Caller {
            token: std::num::NonZeroUsize::new(3),
            ..from_a
        };
        assert!(matches!(
            right.register(&last),
            Err(ScheduleError::WouldDeadlock)
        ));
        right.remove(sibling);
        right.remove(first);
        // An empty row at a boosted owner still carries its current width.
        let again = right.register(&from_a).unwrap().unwrap();
        left.remove(back);
        right.remove(again);
        assert_eq!(left.adjust_window(1), 1);
        assert!(graph.get().unwrap().0.lock().unwrap().is_empty());
    }

    #[test]
    fn cycle_check_agrees_with_transitive_closure_on_four_serial_owners() {
        let target = |id| Target { id, capacity: 1 };
        for mask in 0..4096 {
            let mut graph = Edges::new();
            let mut reach = [[false; 4]; 4];
            let mut bit = 1;
            for (a, row) in reach.iter_mut().enumerate() {
                for (b, reachable) in row.iter_mut().enumerate() {
                    if a == b {
                        continue;
                    }
                    if mask & bit != 0 {
                        graph.entry(a).or_default().add(target(b), 1);
                        *reachable = true;
                    }
                    bit <<= 1;
                }
            }
            for k in 0..4 {
                for a in 0..4 {
                    for b in 0..4 {
                        reach[a][b] |= reach[a][k] && reach[k][b];
                    }
                }
            }
            for (b, row) in reach.iter().enumerate() {
                for (a, &expected) in row.iter().enumerate() {
                    if a == b {
                        continue;
                    }
                    let ix = graph.entry(a).or_default().add(target(b), 1);
                    assert_eq!(
                        would_cycle(&graph, &[(a, ix)], target(b)),
                        expected,
                        "mask {mask} from {a} to {b}"
                    );
                    unregister(&mut graph, &[(a, ix)], target(b));
                }
            }
        }
    }

    #[test]
    fn capacity_check_agrees_with_enumerating_all_closed_subsets() {
        // Each slot either progresses or waits on one of the *other* two
        // owners. The independent oracle enumerates all seven nonempty sets.
        for mask in 0..8 {
            let widths: [usize; 3] = std::array::from_fn(|i| 1 + ((mask >> i) & 1));
            let target = |id| Target {
                id,
                capacity: widths[id],
            };
            for choices in 0..3_usize.pow(widths.iter().sum::<usize>() as u32) {
                let mut digits = choices;
                let mut graph = Edges::new();
                let mut waits = [[None; 2]; 3];
                for (id, row) in waits.iter_mut().enumerate() {
                    for (token, dest) in row.iter_mut().take(widths[id]).enumerate() {
                        let jump = digits % 3;
                        digits /= 3;
                        if jump != 0 {
                            let dst = (id + jump) % 3;
                            *dest = Some(dst);
                            graph.entry(id).or_default().add(target(dst), token);
                        }
                    }
                }
                for id in 0..3 {
                    let expected = (1..8).any(|subset| {
                        let inside = |v: usize| subset & (1 << v) != 0;
                        inside(id)
                            && (0..3).all(|v| {
                                !inside(v)
                                    || waits[v][..widths[v]].iter().all(|d| d.is_some_and(inside))
                            })
                    });
                    assert_eq!(
                        would_cycle(&graph, &[(id, 0)], target(id)),
                        expected,
                        "{waits:?} owner {id}"
                    );
                }
            }
        }
    }
}
