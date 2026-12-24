//! An indexed queue for transports that can report readiness changes.
//! The worker owns the lock and running counters. Nothing here executes a
//! handler or calls out to the worker to discover whether a target is ready.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicU64, Ordering};

mod balance;
mod fifo;
use balance::Pace;
use fifo::{Arena, List};
type Turn = u128;

// Allocate an identity once per queue, never per message. Recreating a
// worker must not make a stale cancellation valid on its new connection.
static NEXT_QUEUE: AtomicU64 = AtomicU64::new(1);

/// Issued only on successful enqueue. Valid only on the issuing queue.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct QueueTicket {
    queue: NonZeroU64,
    id: NonZeroU64,
    index: usize,
}

struct Lane {
    turn: Turn,
    width: NonZeroUsize,
    ready: bool,
    items: List,
}

impl Lane {
    fn rounds(&self) -> usize {
        self.items.len.div_ceil(self.width.get())
    }
}

type Rank<K> = (Reverse<usize>, Turn, K);

/// Readiness controls eligibility. Backlog controls the plan even for a
/// currently occupied target. Each ranked lane is in exactly one set.
struct Ready<K> {
    fair: BTreeSet<(Turn, K)>,
    pressure: BTreeSet<Rank<K>>,
    blocked: Option<BTreeSet<Rank<K>>>,
    width: NonZeroUsize,
}

impl<K: Clone + Ord> Ready<K> {
    fn insert(&mut self, key: &K, lane: &Lane) {
        if lane.ready {
            self.fair.insert((lane.turn, key.clone()));
        }
        self.add_rank(key, lane);
    }

    fn remove(&mut self, key: &K, lane: &Lane) {
        if lane.ready {
            self.fair.remove(&(lane.turn, key.clone()));
        }
        self.remove_rank(key, lane, lane.rounds());
    }

    fn ranks(&mut self, ready: bool) -> Option<&mut BTreeSet<Rank<K>>> {
        if ready {
            Some(&mut self.pressure)
        } else {
            self.blocked.as_mut()
        }
    }

    fn add_rank(&mut self, key: &K, lane: &Lane) {
        if self.width.get() > 1
            && lane.rounds() > 1
            && let Some(ranks) = self.ranks(lane.ready)
        {
            ranks.insert((Reverse(lane.rounds()), lane.turn, key.clone()));
        }
    }

    fn remove_rank(&mut self, key: &K, lane: &Lane, rounds: usize) {
        if self.width.get() > 1
            && rounds > 1
            && let Some(ranks) = self.ranks(lane.ready)
        {
            let existed = ranks.remove(&(Reverse(rounds), lane.turn, key.clone()));
            debug_assert!(existed);
        }
    }

    fn changed(&mut self, key: &K, lane: &Lane, old: usize) {
        if self.width.get() > 1 && lane.rounds() != old {
            self.remove_rank(key, lane, old);
            self.add_rank(key, lane);
        }
    }

    fn rounds(&self, remaining: usize) -> usize {
        let mut result = remaining.div_ceil(self.width.get());
        for ranks in [Some(&self.pressure), self.blocked.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some((Reverse(n), _, _)) = ranks.first() {
                result = result.max(*n);
            }
        }
        result
    }

    fn next(&self, remaining: usize, phase: usize) -> Option<&K> {
        let (_, oldest) = self.fair.first()?;
        if self.fair.len() > 1
            && let Some((Reverse(rank), _, hot)) = self.pressure.first()
            && crate::rules::prefer_pressure(phase, *rank, remaining.div_ceil(self.width.get()))
        {
            Some(hot)
        } else {
            Some(oldest)
        }
    }
}

struct Contended<K> {
    lanes: BTreeMap<K, Lane>,
    ready: Ready<K>,
    pace: Option<Pace<K>>,
}

impl<K: Ord + Clone> Contended<K> {
    fn insert(&mut self, key: K, lane: Lane) {
        self.ready.insert(&key, &lane);
        self.lanes.insert(key, lane);
    }

    // Return a prospective new plan with the selected key. Peeking must not
    // consume a turn, advance a deadline or leave stale state on cancellation.
    fn select(
        &self,
        remaining: usize,
        phase: usize,
        low: Option<usize>,
        restore_turn: bool,
    ) -> Option<(&K, Option<Pace<K>>)> {
        let Some(low) = low else {
            return Some((self.ready.next(remaining, phase)?, None));
        };
        let (_, oldest) = self.ready.fair.first()?;
        let active = self.pace.as_ref().filter(|p| phase != 0 || !p.refresh());
        let draft = if phase == 0 && active.is_none() && !restore_turn {
            Pace::start(self, remaining, low)
        } else {
            None
        };
        let key = match active.or(draft.as_ref()) {
            None => self.ready.next(remaining, phase)?,
            Some(plan) => plan.choose(self, phase, oldest),
        };
        Some((key, draft))
    }

    fn account(&mut self, draft: Option<Pace<K>>, phase: usize, key: &K) {
        if phase == 0 {
            if self.pace.as_ref().is_none_or(Pace::refresh) {
                self.pace = draft;
            }
            if let Some(plan) = &mut self.pace {
                plan.begin_wave();
            }
        }
        if let Some(plan) = &mut self.pace {
            plan.record(key);
        }
    }
}

// Keep an ordinary single-destination FIFO inline. Build the ordered
// indexes only on the first collision. Promotion moves queue descriptors,
// never their contents. Demotion drops both indexes as soon as contention ends.
enum Destinations<K> {
    Empty,
    One(K, Lane),
    Many(Box<Contended<K>>),
}

/// Shared host capacity and bounded per-target FIFO waiting. One fair grant
/// among eligible requests per host-width window. A balanced plan temporarily
/// delays only the excess tail of one destination. If the workload changes,
/// a deferred turn takes precedence over making a new plan.
///
/// The owner updates readiness under the same lock as its running counters,
/// including callbacks, returns and grants. The width of a target is fixed
/// while it has a queue. Neither capacity nor readiness comes from a caller.
pub struct DispatchQueue<K, T> {
    identity: Option<NonZeroU64>,
    destinations: Destinations<K>,
    items: Arena<T>,
    width: NonZeroUsize,
    capacity: usize,
    budget: usize,
    count: usize,
    bytes: usize,
    phase: usize,
    balance: bool,
    restore_turn: bool,
    issued: u64,
    // Protect a low-water mark across lane promotion/demotion. More
    // arrivals than a full window of grants indicates a new burst.
    last_window: u64,
    low: usize,
    // At most one fresh turn and one rotation per issued ticket.
    turn: Turn,
}

impl<K: Clone + Ord, T> DispatchQueue<K, T> {
    pub fn new(width: NonZeroUsize, capacity: usize, budget: usize) -> Self {
        Self {
            identity: NEXT_QUEUE
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .ok()
                .and_then(NonZeroU64::new),
            destinations: Destinations::Empty,
            items: Arena::new(),
            width,
            capacity,
            budget,
            count: 0,
            bytes: 0,
            phase: 0,
            balance: false,
            restore_turn: false,
            issued: 0,
            last_window: 0,
            low: usize::MAX,
            turn: 0,
        }
    }

    /// Pace a single dominant destination using minimax deadlines from an
    /// equal-duration model. Replan changes to the backlog on the next
    /// window of grants, but check readiness and cancellations immediately.
    /// Uses the same budgets and ticket semantics as new().
    pub fn balanced(width: NonZeroUsize, capacity: usize, budget: usize) -> Self {
        Self {
            balance: true,
            ..Self::new(width, capacity, budget)
        }
    }

    /// Reject atomically if either queue bound or the ticket space is exhausted,
    /// or the target was already registered under an incompatible limit.
    pub fn try_push(
        &mut self,
        target: K,
        width: NonZeroUsize,
        ready: bool,
        bytes: usize,
        item: T,
    ) -> Result<QueueTicket, T> {
        let Some((n, charged)) =
            crate::rules::enqueue(self.count, self.capacity, self.bytes, bytes, self.budget)
        else {
            return Err(item);
        };
        let (Some(queue), Some(id)) = (
            self.identity,
            self.issued.checked_add(1).and_then(NonZeroU64::new),
        ) else {
            return Err(item);
        };
        let existing = match &mut self.destinations {
            Destinations::One(k, lane) if *k == target => Some((lane, None)),
            Destinations::Many(index) => index
                .lanes
                .get_mut(&target)
                .map(|lane| (lane, Some(&mut index.ready))),
            _ => None,
        };
        let ticket = if let Some((lane, index)) = existing {
            if lane.width != width || lane.ready != ready {
                return Err(item);
            }
            let old = index.as_ref().map(|_| lane.rounds());
            let ticket = self.items.push(&mut lane.items, queue, id, bytes, item);
            if let Some((index, old)) = index.zip(old) {
                index.changed(&target, lane, old);
            }
            ticket
        } else {
            self.turn += 1;
            let mut lane = Lane {
                turn: self.turn,
                width,
                ready,
                items: List::empty(),
            };
            let ticket = self.items.push(&mut lane.items, queue, id, bytes, item);
            self.add_lane(target, lane);
            ticket
        };
        self.issued = id.get();
        if let Destinations::Many(index) = &mut self.destinations
            && let Some(plan) = &mut index.pace
        {
            plan.invalidate();
        }
        self.count = n;
        self.bytes = charged;
        Ok(ticket)
    }

    fn add_lane(&mut self, target: K, lane: Lane) {
        match &mut self.destinations {
            Destinations::Empty => self.destinations = Destinations::One(target, lane),
            Destinations::Many(index) => index.insert(target, lane),
            Destinations::One(..) => {
                let Destinations::One(k, first) =
                    std::mem::replace(&mut self.destinations, Destinations::Empty)
                else {
                    unreachable!()
                };
                let mut index = Box::new(Contended {
                    pace: None,
                    lanes: BTreeMap::new(),
                    ready: Ready {
                        fair: BTreeSet::new(),
                        pressure: BTreeSet::new(),
                        blocked: self.balance.then(BTreeSet::new),
                        width: self.width,
                    },
                });
                index.insert(k, first);
                index.insert(target, lane);
                self.destinations = Destinations::Many(index);
            }
        }
    }

    /// A blocked target retains its turn. It cannot consume an execution slot.
    pub fn set_ready(&mut self, target: &K, ready: bool) {
        match &mut self.destinations {
            Destinations::One(k, lane) if k == target => lane.ready = ready,
            Destinations::Many(index) => {
                if let Some(lane) = index.lanes.get_mut(target)
                    && lane.ready != ready
                {
                    index.ready.remove(target, lane);
                    lane.ready = ready;
                    index.ready.insert(target, lane);
                }
            }
            _ => {}
        }
    }

    fn pace_limit(&self) -> Option<usize> {
        self.balance.then(|| {
            crate::rules::pacing_limit(
                self.last_window,
                self.issued,
                self.width.get() as u64,
                self.low,
            )
        })
    }

    pub fn next_ready(&self) -> Option<&T> {
        let lane = match &self.destinations {
            Destinations::One(_, lane) if lane.ready => lane,
            Destinations::Many(index) => {
                &index.lanes[index
                    .select(self.count, self.phase, self.pace_limit(), self.restore_turn)?
                    .0]
            }
            _ => return None,
        };
        Some(self.items.front(&lane.items))
    }

    /// One reservation and one rotation. Looking at the next ticket never
    /// consumes a turn. Data-plane callers must still check the global budget.
    pub fn take_ready(&mut self) -> Option<T> {
        let limit = self.pace_limit();
        let (bytes, item) = match &mut self.destinations {
            Destinations::One(_, lane) if lane.ready => {
                if self.phase == 0
                    && let Some(low) = limit
                {
                    self.low = low.min(self.count.div_ceil(lane.width.min(self.width).get()));
                    self.last_window = self.issued;
                }
                let data = self.items.pop(&mut lane.items);
                if lane.items.len == 0 {
                    self.destinations = Destinations::Empty;
                }
                data
            }
            Destinations::Many(index) => {
                let (key, draft) =
                    index.select(self.count, self.phase, limit, self.restore_turn)?;
                let key = key.clone();
                if let Some(low) = limit {
                    if self.phase == 0 {
                        self.low = low.min(index.ready.rounds(self.count));
                        self.last_window = self.issued;
                        self.restore_turn =
                            index.ready.fair.first().is_some_and(|(_, k)| *k != key);
                    }
                    index.account(draft, self.phase, &key);
                }
                let lane = index.lanes.get_mut(&key).unwrap();
                index.ready.remove(&key, lane);
                let data = self.items.pop(&mut lane.items);
                if lane.items.len == 0 {
                    self.erase(&key);
                } else {
                    self.turn += 1;
                    lane.turn = self.turn;
                    index.ready.insert(&key, lane);
                }
                data
            }
            _ => return None,
        };
        self.phase = crate::rules::advance_phase(self.phase, self.width.get());
        self.release(bytes);
        Some(item)
    }

    fn erase(&mut self, key: &K) {
        let Destinations::Many(index) = &mut self.destinations else {
            unreachable!()
        };
        index.lanes.remove(key);
        if index.pace.as_ref().is_some_and(|p| &p.hot == key) {
            index.pace = None;
        }
        if index.lanes.len() == 1 {
            let (key, lane) = index.lanes.pop_first().unwrap();
            self.destinations = Destinations::One(key, lane);
        }
    }

    /// Exact cancellation without consuming a turn or moving a FIFO tail.
    pub fn withdraw(&mut self, target: &K, ticket: QueueTicket) -> Option<T> {
        if self.identity != Some(ticket.queue) {
            return None;
        }
        let (bytes, item) = match &mut self.destinations {
            Destinations::One(k, lane) if k == target => {
                let data = self.items.remove(&mut lane.items, ticket)?;
                if lane.items.len == 0 {
                    self.destinations = Destinations::Empty;
                }
                data
            }
            Destinations::Many(index) => {
                let lane = index.lanes.get_mut(target)?;
                let previous = lane.rounds();
                let data = self.items.remove(&mut lane.items, ticket)?;
                if let Some(plan) = &mut index.pace {
                    plan.invalidate();
                }
                if lane.items.len == 0 {
                    if lane.ready {
                        index.ready.fair.remove(&(lane.turn, target.clone()));
                    }
                    index.ready.remove_rank(target, lane, previous);
                    self.erase(target);
                } else {
                    index.ready.changed(target, lane, previous);
                }
                data
            }
            _ => return None,
        };
        self.release(bytes);
        Some(item)
    }

    fn release(&mut self, bytes: usize) {
        self.count -= 1;
        self.bytes -= bytes;
        if self.count == 0 {
            self.phase = 0;
            self.low = usize::MAX;
            self.restore_turn = false;
            self.items.reclaim_idle();
        }
    }

    pub fn waiting(&self) -> usize {
        self.count
    }
    pub fn queued_bytes(&self) -> usize {
        self.bytes
    }
    /// For shutdown notifications only. Does not imply scheduling order.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }
}
