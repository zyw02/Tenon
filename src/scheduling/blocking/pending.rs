//! One FIFO per source across BOTH classes. Three cursors describe the
//! same round-robin order: all heads, blocking heads, async heads. Removing
//! a receipt does not consume a turn. No application code runs under lock.
use super::Flow;
use std::collections::HashMap;
use std::ops::{Index, IndexMut};

const END: usize = usize::MAX;
const ALL: usize = 0;
const KIND: usize = 1;

enum Cell<T> {
    Live(T),
    Free(usize),
}

struct Arena<T> {
    cells: Vec<Cell<T>>,
    free: usize,
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Self {
            cells: Vec::new(),
            free: END,
        }
    }
}

impl<T> Arena<T> {
    fn get(&self, i: usize) -> Option<&T> {
        match self.cells.get(i)? {
            Cell::Live(v) => Some(v),
            Cell::Free(_) => None,
        }
    }

    fn put(&mut self, value: T) -> usize {
        if self.free == END {
            self.cells.push(Cell::Live(value));
            self.cells.len() - 1
        } else {
            let i = self.free;
            let Cell::Free(next) = self.cells[i] else {
                unreachable!()
            };
            self.free = next;
            self.cells[i] = Cell::Live(value);
            i
        }
    }

    fn take(&mut self, i: usize) -> T {
        let Cell::Live(value) = std::mem::replace(&mut self.cells[i], Cell::Free(self.free)) else {
            unreachable!()
        };
        self.free = i;
        value
    }
}

impl<T> Index<usize> for Arena<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        self.get(i).expect("live queue cell")
    }
}
impl<T> IndexMut<usize> for Arena<T> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        let Cell::Live(v) = &mut self.cells[i] else {
            unreachable!()
        };
        v
    }
}

// The job already carries its type. Do not store another class tag in
// every waiter or allow a caller to submit a job under the wrong class.
pub(super) trait Classified {
    fn asynchronous(&self) -> bool;
}

struct Item<T> {
    line: usize,
    prev: usize,
    next: usize,
    value: T,
}

#[derive(Default, Clone, Copy)]
struct Links {
    prev: usize,
    next: usize,
}

struct Line {
    flow: Flow,
    head: usize,
    tail: usize,
    links: [Links; 2],
}

#[derive(Default, Clone, Copy)]
struct Ring {
    first: usize,
    count: usize,
}

impl Ring {
    fn append(&mut self, lines: &mut Arena<Line>, i: usize, link: usize) {
        if self.count == 0 {
            self.first = i;
        }
        let next = self.first;
        let prev = if self.count == 0 {
            i
        } else {
            lines[next].links[link].prev
        };
        lines[i].links[link] = Links { prev, next };
        lines[prev].links[link].next = i;
        lines[next].links[link].prev = i;
        self.count += 1;
    }

    fn remove(&mut self, lines: &mut Arena<Line>, i: usize, link: usize) {
        let Links { prev, next } = lines[i].links[link];
        lines[prev].links[link].next = next;
        lines[next].links[link].prev = prev;
        if self.first == i {
            self.first = next;
        }
        self.count -= 1;
    }
}

#[derive(Default, Clone, Copy)]
struct Turns {
    all: Ring,
    class: [Ring; 2],
    dirty: bool,
}

pub(super) struct Pending<T> {
    by_flow: HashMap<Flow, usize>,
    lines: Arena<Line>,
    items: Arena<Item<T>>,
    turns: Turns,
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self {
            by_flow: HashMap::new(),
            lines: Arena::default(),
            items: Arena::default(),
            turns: Turns::default(),
        }
    }
}

impl<T: Classified> Pending<T> {
    // Even a one-source queue stays in the same rotation. Skip hashing
    // only after comparing the entire (scope, provider, group) identity.
    fn only_line(&self, flow: &Flow) -> Option<usize> {
        let ring = &self.turns.all;
        (ring.count == 1 && self.lines[ring.first].flow == *flow).then_some(ring.first)
    }

    pub(super) fn contains(&self, flow: &Flow) -> bool {
        if self.turns.all.count == 1 {
            self.only_line(flow).is_some()
        } else {
            self.by_flow.contains_key(flow)
        }
    }

    fn find_or_insert(&mut self, flow: Flow, kind: usize) -> usize {
        if let Some(index) = self.only_line(&flow) {
            return index;
        }
        *self.by_flow.entry(flow).or_insert_with_key(|flow| {
            let i = self.lines.put(Line {
                flow: flow.clone(),
                head: END,
                tail: END,
                links: [Links::default(); 2],
            });
            self.turns.all.append(&mut self.lines, i, ALL);
            if !self.turns.dirty {
                self.turns.class[kind].append(&mut self.lines, i, KIND);
            }
            i
        })
    }

    pub(super) fn push(&mut self, flow: Flow, value: T) -> usize {
        let line = self.find_or_insert(flow, usize::from(value.asynchronous()));
        let q = &mut self.lines[line];
        let prev = q.tail;
        let i = self.items.put(Item {
            line,
            prev,
            next: END,
            value,
        });
        if prev == END {
            q.head = i;
        } else {
            self.items[prev].next = i;
        }
        q.tail = i;
        i
    }

    // A mixed-flow head cancelled in the middle of the rotation can change
    // class without moving. Re-index once after a batch, not once per job.
    fn repair(&mut self) {
        if !self.turns.dirty {
            return;
        }
        self.turns.class = Default::default();
        let mut i = self.turns.all.first;
        for _ in 0..self.turns.all.count {
            let k = usize::from(self.items[self.lines[i].head].value.asynchronous());
            self.turns.class[k].append(&mut self.lines, i, KIND);
            i = self.lines[i].links[ALL].next;
        }
        self.turns.dirty = false;
    }

    pub(super) fn pop_if(
        &mut self,
        available: [bool; 2],
        mut accept: impl FnMut(&mut T) -> bool,
    ) -> Option<T> {
        self.repair();
        let only = match available {
            [true, true] => None,
            [true, false] => Some(0),
            [false, true] => Some(1),
            [false, false] => return None,
        };
        let original = self.turns;
        let count = only.map_or(self.turns.all.count, |k| self.turns.class[k].count);
        for _ in 0..count {
            let i = only.map_or(self.turns.all.first, |k| self.turns.class[k].first);
            let line = &self.lines[i];
            let head = line.head;
            let kind = usize::from(self.items[head].value.asynchronous());
            debug_assert!(available[kind]);
            if i != self.turns.all.first {
                // Skip a whole prefix of the other class. Its last member
                // knows its own class successor, so no prefix scan is needed.
                let last = line.links[ALL].prev;
                self.turns.class[1 - kind].first = self.lines[last].links[KIND].next;
            }
            self.turns.all.first = line.links[ALL].next;
            self.turns.class[kind].first = line.links[KIND].next;
            if accept(&mut self.items[head].value) {
                return Some(self.unlink(head, true));
            }
        }
        // Nothing was admissible. A failed pass spends no turn.
        self.turns = original;
        None
    }

    pub(super) fn remove_if(&mut self, i: usize, matches: impl FnOnce(&T) -> bool) -> Option<T> {
        matches(&self.items.get(i)?.value).then(|| self.unlink(i, false))
    }

    fn unlink(&mut self, i: usize, served: bool) -> T {
        let Item {
            line,
            prev,
            next,
            value,
        } = self.items.take(i);
        let kind = usize::from(value.asynchronous());
        if next == END {
            self.lines[line].tail = prev;
        } else {
            self.items[next].prev = prev;
        }
        if prev != END {
            self.items[prev].next = next;
            return value;
        }
        self.lines[line].head = next;
        if next == END {
            self.turns.all.remove(&mut self.lines, line, ALL);
            if !self.turns.dirty {
                self.turns.class[kind].remove(&mut self.lines, line, KIND);
            }
            self.by_flow.remove(&self.lines.take(line).flow);
            if self.by_flow.is_empty() && self.items.cells.capacity() > 8 {
                *self = Self::default();
            }
        } else if value.asynchronous() != self.items[next].value.asynchronous() {
            if served {
                // A granted flow is now at the end of both rotations.
                self.turns.class[kind].remove(&mut self.lines, line, KIND);
                self.turns.class[1 - kind].append(&mut self.lines, line, KIND);
            } else {
                self.turns.dirty = true;
            }
        }
        value
    }

    // Evaluate the predicate exactly once per live item. A complete
    // withdrawal can transfer the entire backing array without allocating
    // a second set of jobs. The caller drops all captures outside the lock.
    pub(super) fn extract(&mut self, mut discard: impl FnMut(&T) -> bool) -> Discarded<T> {
        let mut entire = Vec::new();
        let mut partial = Vec::new();
        let retained = self
            .items
            .cells
            .iter()
            .position(|c| matches!(c, Cell::Live(item) if !discard(&item.value)));
        if let Some(first) = retained {
            for i in 0..self.items.cells.len() {
                if i == first {
                    continue;
                }
                if self
                    .items
                    .get(i)
                    .is_some_and(|item| i < first || discard(&item.value))
                {
                    partial.push(self.unlink(i, false));
                }
            }
        } else if !self.by_flow.is_empty() {
            entire = std::mem::take(self).items.cells;
        }
        Discarded {
            entire: entire.into_iter(),
            partial: partial.into_iter(),
        }
    }
}

pub(super) struct Discarded<T> {
    entire: std::vec::IntoIter<Cell<Item<T>>>,
    partial: std::vec::IntoIter<T>,
}

impl<T> Iterator for Discarded<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.partial.next().or_else(|| {
            self.entire.find_map(|cell| match cell {
                Cell::Live(item) => Some(item.value),
                Cell::Free(_) => None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    impl Classified for (usize, bool) {
        fn asynchronous(&self) -> bool {
            self.1
        }
    }

    #[test]
    fn one_line_shortcut_preserves_the_full_flow_and_rotates_after_expansion() {
        let mut q = Pending::default();
        let make = |scope: &str, source: &'static str, group| Flow {
            scope: Arc::from(scope),
            source,
            group,
        };
        q.push(make("a", "p", 3), (1, true));
        assert!(q.contains(&make("a", "p", 3)));
        for other in [make("b", "p", 3), make("a", "q", 3), make("a", "p", 4)] {
            assert!(!q.contains(&other));
        }
        q.push(make("a", "p", 3), (2, false));
        q.push(make("b", "p", 3), (3, false));
        assert_eq!(q.pop_if([true, false], |_| true), Some((3, false)));
        assert!(q.contains(&make("a", "p", 3)));
        q.push(make("a", "q", 3), (4, true));
        q.push(make("a", "p", 4), (5, false));
        for expected in [1, 4, 5, 2] {
            assert_eq!(q.pop_if([true, true], |_| true).unwrap().0, expected);
        }
        assert!(q.by_flow.is_empty());
    }

    #[test]
    fn full_withdrawal_moves_the_cells_and_visits_each_live_job_once() {
        let mut q = Pending::default();
        let mut indices = Vec::new();
        for i in 0..1024 {
            indices.push(q.push(
                Flow {
                    scope: Arc::from("s"),
                    source: "test",
                    group: i as u64 % 17,
                },
                (i, i % 2 == 0),
            ));
        }
        for &i in indices.iter().step_by(3) {
            assert!(q.remove_if(i, |_| true).is_some());
        }
        let mut seen = vec![0; 1024];
        let batch = q.extract(|&(id, _)| {
            seen[id] += 1;
            true
        });
        assert!(q.items.cells.is_empty() && q.by_flow.is_empty());
        assert_eq!(batch.count(), 682);
        for (i, count) in seen.into_iter().enumerate() {
            assert_eq!(count, usize::from(i % 3 != 0));
        }
    }

    #[test]
    fn indexed_turns_match_a_scanning_rotation_including_mixed_head_cancellation() {
        type Row = (u64, VecDeque<(usize, usize, bool)>);
        let mut queue = Pending::default();
        let mut slow: VecDeque<Row> = VecDeque::new();
        let mut seed = 1937u64;
        let mut random = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as usize % n
        };
        let name = Arc::<str>::from("owner");
        for serial in 0..100_000 {
            let op = random(100);
            if slow.is_empty() || op < 43 {
                let group = random(53) as u64;
                let kind = random(2) == 0;
                let i = queue.push(
                    Flow {
                        scope: name.clone(),
                        source: "caller",
                        group,
                    },
                    (serial, kind),
                );
                if let Some((_, q)) = slow.iter_mut().find(|(g, _)| *g == group) {
                    q.push_back((i, serial, kind));
                } else {
                    slow.push_back((group, VecDeque::from([(i, serial, kind)])));
                }
            } else if op < 64 {
                let g = random(slow.len());
                let pos = random(slow[g].1.len());
                let (index, id, _) = slow[g].1.remove(pos).unwrap();
                if slow[g].1.is_empty() {
                    slow.remove(g);
                }
                assert_eq!(queue.remove_if(index, |v| v.0 != id), None);
                assert_eq!(queue.remove_if(index, |v| v.0 == id).map(|v| v.0), Some(id));
            } else if op == 64 {
                let mut discarded: Vec<_> = queue.extract(|v| v.0 % 7 == 0).map(|v| v.0).collect();
                let mut expected = vec![];
                for (_, line) in &mut slow {
                    line.retain(|&(_, id, _)| {
                        if id % 7 != 0 {
                            true
                        } else {
                            expected.push(id);
                            false
                        }
                    });
                }
                slow.retain(|(_, line)| !line.is_empty());
                discarded.sort_unstable();
                expected.sort_unstable();
                assert_eq!(discarded, expected);
            } else {
                let available = [random(3) != 0, random(3) != 0];
                let salt = random(5);
                let allowed = |id: usize| (id + salt) % 5 > 1;
                let mut next = None;
                for _ in 0..slow.len() {
                    let (g, mut q) = slow.pop_front().unwrap();
                    let (_, id, kind) = q[0];
                    if available[kind as usize] && allowed(id) {
                        next = Some(id);
                        q.pop_front();
                    }
                    if !q.is_empty() {
                        slow.push_back((g, q));
                    }
                    if next.is_some() {
                        break;
                    }
                }
                assert_eq!(
                    queue.pop_if(available, |v| allowed(v.0)).map(|v| v.0),
                    next,
                    "step {serial}"
                );
            }
            assert_eq!(slow.len(), queue.by_flow.len());
        }
    }
}
