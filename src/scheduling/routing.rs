//! Routing for one provider activation. A route has a single ordered FIFO.
//! Only its first *runnable* request contributes to the matching problem.
//! All changes, including ownership and reservation, use ServicePool's lock.

use super::service::{Line, Links, Nodes};
use super::{CallOptions, Flow, ScheduleError, ServicePool};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

type Key = NonZeroU64;
type Ticket = u64;
type Turn = u128;

// IDs are never reused, including across kernels or replacement activations.
// They convey no capability on their own. The registry validates the scope
// and, for inherited access, the uninterrupted grant as well.
static NEXT: AtomicU64 = AtomicU64::new(1);

/// Host-owned lifetime of an ordered routing key. Clones refer to the same
/// key. Drop the last one after closing the associated state. Already queued
/// and running calls drain, but no copied CallOptions can reopen this key.
#[derive(Clone)]
pub struct RouteGrant(Arc<Lease>);

struct Lease {
    pool: Weak<ServicePool>,
    id: Key,
}

impl RouteGrant {
    /// Opaque identifier for the host's state. This is not a replica index.
    pub fn id(&self) -> NonZeroU64 {
        self.0.id
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.close_route(self.id);
        }
    }
}

struct Route {
    scope: Arc<str>,
    grant: Option<Weak<()>>,
    slot: Option<usize>,
    open: bool,
    active: bool,
    waiting: Line,
    backlog: usize,
}

// Indexed by the same private cell as the waiter. No per-key allocation,
// per-tail Arc clone or ordered map. Only runnable heads enter the trees.
#[derive(Clone, Copy)]
struct Origin {
    serial: Ticket,
    source: &'static str,
    group: u64,
}

impl Route {
    fn flow(&self, origin: Origin) -> Flow {
        Flow {
            scope: self.scope.clone(),
            source: origin.source,
            group: origin.group,
        }
    }
}

// Each eligible (destination, flow) has one place in the rotation, no
// matter how many keys it contributed. Blocked keys do not block siblings.
#[derive(Default)]
struct Heads {
    // A single runnable key needs no flow tree, turn tree or set. Its
    // original flow remains in the route FIFO if a competitor arrives.
    first: Option<(Turn, Ticket, Key)>,
    count: usize,
    groups: BTreeMap<Flow, Group>,
    order: BTreeMap<Turn, Flow>,
}

struct Group {
    turn: Turn,
    keys: BTreeSet<(Ticket, Key)>,
}

impl Heads {
    fn insert(&mut self, id: Ticket, key: Key, turn: Turn, flow: impl Fn(Key) -> Flow) {
        self.count += 1;
        if self.count == 1 {
            self.first = Some((turn, id, key));
            return;
        }
        if self.groups.is_empty() {
            let (when, first, old_key) = self.first.expect("first head");
            self.add_group(&flow(old_key), first, old_key, when);
        }
        self.add_group(&flow(key), id, key, turn);
        self.first = self.front();
    }

    fn add_group(&mut self, flow: &Flow, id: Ticket, key: Key, turn: Turn) {
        let group = self.groups.entry(flow.clone()).or_insert_with(|| {
            self.order.insert(turn, flow.clone());
            Group {
                turn,
                keys: BTreeSet::new(),
            }
        });
        let inserted = group.keys.insert((id, key));
        debug_assert!(inserted);
    }

    fn remove(&mut self, flow: &Flow, id: Ticket, key: Key, next: Option<Turn>) {
        self.count -= 1;
        if self.groups.is_empty() {
            let (_, first, k) = self.first.take().expect("single head");
            debug_assert_eq!((first, k), (id, key));
            return;
        }
        let group = self.groups.get_mut(flow).expect("eligible flow");
        let removed = group.keys.remove(&(id, key));
        debug_assert!(removed);
        if group.keys.is_empty() {
            self.order.remove(&group.turn);
            self.groups.remove(flow);
        } else if let Some(turn) = next {
            // Cancellation must not consume a source's turn.
            self.order.remove(&group.turn);
            group.turn = turn;
            self.order.insert(turn, flow.clone());
        }
        self.first = self.front();
    }

    fn front(&self) -> Option<(Turn, Ticket, Key)> {
        let (&turn, flow) = self.order.first_key_value()?;
        let &(id, key) = self.groups[flow].keys.first().expect("nonempty flow");
        Some((turn, id, key))
    }
}

#[derive(Default)]
struct Lane {
    owners: usize,
    waiting: usize, // includes non-runnable tails of already owned keys
    heads: Heads,
    load: usize,
}

impl Lane {
    fn work(&self) -> u128 {
        self.waiting as u128 + self.load as u128
    }
}

const NONE: usize = usize::MAX;

/// Tournament of replica indices. No heap entries pointing at old scores.
/// Every transition only changes the leaf for its slot and the path to root.
#[derive(Clone, Copy)]
struct Summary {
    free: usize,
    protected: usize,
    any: usize,
    spare: usize,
    pinned: usize,
    lightest: usize,
}

impl Summary {
    const EMPTY: Self = Self {
        free: 0,
        protected: 0,
        any: NONE,
        spare: NONE,
        pinned: NONE,
        lightest: NONE,
    };

    fn merge(self, other: Self, lanes: &[Lane]) -> Self {
        fn best<T: Ord>(x: usize, y: usize, rank: impl Fn(usize) -> T) -> usize {
            if y == NONE || (x != NONE && rank(x) <= rank(y)) {
                x
            } else {
                y
            }
        }
        let cost = |i: usize| {
            let lane = &lanes[i];
            (lane.work(), lane.load, lane.owners, i)
        };
        Self {
            // Free slots are only compared with a usize-bounded provider budget.
            free: self.free.saturating_add(other.free),
            protected: self.protected + other.protected,
            any: best(self.any, other.any, cost),
            spare: best(self.spare, other.spare, cost),
            pinned: best(self.pinned, other.pinned, |i| {
                lanes[i].heads.first.unwrap().0
            }),
            lightest: best(self.lightest, other.lightest, cost),
        }
    }
}

pub(super) struct Router {
    // Lookup only. Dispatch order is defined by the per-key FIFO and
    // turn indices, never by the iteration order of this table.
    routes: HashMap<Key, Route>,
    fresh: Heads,
    origins: Vec<Origin>,
    lanes: Vec<Lane>,
    tree: Vec<Summary>,
    // Fixed-key traffic touches a lane, not the global tournament. For
    // up to 64 replicas coalesce updates until the next global decision.
    dirty: u64,
    // Larger pools keep the original single deferred load change. No
    // bitmap proportional to the replica count or scan on a global read.
    wide_load: Option<usize>,
    limit: usize,
    // At most two turns per queued request plus promotion on release.
    // Ticket IDs are u64 and never wrap, so u128 covers the whole lifetime.
    turn: Turn,
    deferred: Option<Ticket>,
}

impl Router {
    pub(super) fn new(slots: &[usize], limit: usize) -> Self {
        let mut router = Self {
            routes: HashMap::new(),
            fresh: Heads::default(),
            origins: Vec::new(),
            lanes: Vec::new(),
            tree: Vec::new(),
            dirty: 0,
            wide_load: None,
            limit,
            turn: 0,
            deferred: None,
        };
        router.resize(slots);
        router
    }

    pub(super) fn open(
        &mut self,
        pool: &Arc<ServicePool>,
        scope: &str,
        grant: Option<Weak<()>>,
    ) -> Result<RouteGrant, ScheduleError> {
        let id = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |x| x.checked_add(1))
            .map_err(|_| ScheduleError::Busy)?;
        let id = Key::new(id).unwrap();
        self.routes.insert(
            id,
            Route {
                scope: Arc::from(scope),
                grant,
                slot: None,
                open: true,
                active: false,
                waiting: Line::default(),
                backlog: 0,
            },
        );
        Ok(RouteGrant(Arc::new(Lease {
            pool: Arc::downgrade(pool),
            id,
        })))
    }

    pub(super) fn close(&mut self, key: Key) {
        self.routes.get_mut(&key).expect("live grant").open = false;
        self.forget_if_idle(key);
    }

    fn forget_if_idle(&mut self, key: Key) {
        let route = &self.routes[&key];
        if route.open || route.active || route.backlog != 0 {
            return;
        }
        if let Some(slot) = self.routes.remove(&key).unwrap().slot {
            self.lanes[slot].owners -= 1;
            self.refresh(slot);
        }
        // Don't retain a one-off high-water allocation indefinitely.
        if self.routes.capacity() > 256 && self.routes.len() < self.routes.capacity() / 4 {
            self.routes.shrink_to(self.routes.len() * 2);
        }
    }

    pub(super) fn validate(
        &self,
        scope: &str,
        grant: Option<&Weak<()>>,
        options: CallOptions,
    ) -> Result<Key, ScheduleError> {
        let key = options.route.ok_or(ScheduleError::RouteRequired)?;
        let route = self
            .routes
            .get(&key)
            .ok_or(ScheduleError::PermissionDenied)?;
        let same_grant = match (&route.grant, grant) {
            (None, None) => true,
            (Some(issued), Some(current)) => issued.ptr_eq(current),
            _ => false,
        };
        if !route.open || route.scope.as_ref() != scope || !same_grant {
            return Err(ScheduleError::PermissionDenied);
        }
        if options.inside_route {
            return Err(ScheduleError::WouldDeadlock);
        }
        Ok(key)
    }

    pub(super) fn can_shrink(&self, count: usize) -> bool {
        self.lanes.iter().skip(count).all(|lane| lane.owners == 0)
    }

    pub(super) fn resize(&mut self, slots: &[usize]) {
        debug_assert!(self.can_shrink(slots.len()));
        self.dirty = 0;
        self.wide_load = None;
        self.lanes.resize_with(slots.len(), Lane::default);
        let n = slots.len();
        self.tree.resize(n * 2, Summary::EMPTY);
        for (slot, &load) in slots.iter().enumerate() {
            self.lanes[slot].load = load;
            self.tree[n + slot] = self.leaf(slot);
        }
        for index in (1..n).rev() {
            self.merge_at(index);
        }
    }

    fn leaf(&mut self, slot: usize) -> Summary {
        let lane = &mut self.lanes[slot];
        let free = self.limit - lane.load;
        Summary {
            free,
            protected: free.min(lane.heads.count),
            any: if free > 0 { slot } else { NONE },
            spare: if free > lane.heads.count { slot } else { NONE },
            pinned: if free > 0 && lane.heads.first.is_some() {
                slot
            } else {
                NONE
            },
            lightest: slot,
        }
    }

    fn merge_at(&mut self, i: usize) {
        self.tree[i] = self.tree[i * 2].merge(self.tree[i * 2 + 1], &self.lanes);
    }

    fn refresh(&mut self, slot: usize) {
        if self.lanes.len() <= u64::BITS as usize {
            self.dirty |= 1 << slot;
        } else {
            self.flush();
            self.rebuild(slot);
        }
    }

    fn load_changed(&mut self, slot: usize, load: usize) {
        if self.lanes.len() <= u64::BITS as usize {
            self.lanes[slot].load = load;
            self.dirty |= 1 << slot;
            return;
        }
        if self.wide_load.is_some_and(|old| old != slot) {
            self.flush();
        }
        self.lanes[slot].load = load;
        let cached = self.tree[self.lanes.len() + slot].free;
        self.wide_load = (self.limit - load != cached).then_some(slot);
    }

    fn flush(&mut self) {
        if let Some(slot) = self.wide_load.take() {
            self.rebuild(slot);
        }
        let mut changes = std::mem::take(&mut self.dirty);
        if changes == 0 {
            return;
        }
        if changes.is_power_of_two() {
            self.rebuild(changes.trailing_zeros() as usize);
            return;
        }
        // A stale child can refer to a head that has just disappeared.
        // Publish ALL dirty leaves first, then repair ancestors bottom-up.
        // Internal indices are in 1..n even for non-power-of-two n.
        let mut parents = 0u64;
        while changes != 0 {
            let slot = changes.trailing_zeros() as usize;
            changes &= changes - 1;
            let i = self.lanes.len() + slot;
            self.tree[i] = self.leaf(slot);
            parents |= 1 << (i / 2);
        }
        while parents > 1 {
            let i = parents.ilog2() as usize;
            parents ^= 1 << i;
            self.merge_at(i);
            parents |= 1 << (i / 2);
        }
    }

    fn rebuild(&mut self, slot: usize) {
        let mut i = self.lanes.len() + slot;
        self.tree[i] = self.leaf(slot);
        while i > 1 {
            i /= 2;
            self.merge_at(i);
        }
    }

    /// Return the minimum-backlog replica among every choice that preserves
    /// M = min(provider room, total free, protected + unbound). A covered
    /// slot is legal exactly when the last bound is not tight.
    fn choose(&mut self, room: usize, flexible: usize) -> Option<usize> {
        self.flush();
        let total = self.tree[1];
        if room == 0 || total.free == 0 {
            return None;
        }
        let slot = if crate::rules::covered_slot_allowed(
            room.min(total.free),
            total.protected,
            flexible,
        ) {
            total.any
        } else {
            total.spare
        };
        debug_assert_ne!(slot, NONE);
        Some(slot)
    }

    pub(super) fn immediate(&mut self, key: Option<Key>, room: usize) -> Option<usize> {
        if let Some(key) = key {
            let route = &self.routes[&key];
            if route.active || route.backlog != 0 {
                return None;
            }
            if let Some(slot) = route.slot {
                return (self.lanes[slot].load < self.limit).then_some(slot);
            }
        }
        // An immediate arrival contributes one extra flexible head. Inline
        // notifications charge the provider, but never acquire a key.
        self.choose(room, self.fresh.count.saturating_add(1))
    }

    /// Select an eligible key and a physical replica as one decision.
    pub(super) fn next(&mut self, room: usize) -> Option<(u64, Key, usize)> {
        self.flush();
        let total = self.tree[1];
        if room == 0 || total.free == 0 {
            return None;
        }
        let pinned = self
            .lanes
            .get(total.pinned)
            .and_then(|lane| lane.heads.first);
        if let Some((turn, id, key)) = self.fresh.first
            && pinned.is_none_or(|(first, _, _)| turn < first)
        {
            let dst = self.choose(room, self.fresh.count)?;
            // Completion notifications need not be simultaneous. When the
            // first free lane is heavily committed, spend *one* turn on an
            // eligible pinned head before committing a whole new FIFO to it.
            // No timer, no idle slot and no unbounded postponement.
            if pinned.is_some()
                && self.deferred != Some(id)
                && self.lanes[dst].work() > self.lanes[total.lightest].work()
            {
                self.deferred = Some(id);
            } else {
                return Some((self.routes[&key].waiting.first, key, dst));
            }
        }
        pinned.map(|(_, _, key)| (self.routes[&key].waiting.first, key, total.pinned))
    }

    fn heads(&mut self, owner: Option<usize>) -> &mut Heads {
        match owner {
            Some(i) => &mut self.lanes[i].heads,
            None => &mut self.fresh,
        }
    }

    fn promote(&mut self, key: Key) {
        let route = &self.routes[&key];
        if route.active || route.backlog == 0 {
            return;
        }
        let heads = match route.slot {
            Some(slot) => &mut self.lanes[slot].heads,
            None => &mut self.fresh,
        };
        self.turn += 1;
        let serial = self.origins[route.waiting.first as usize - 1].serial;
        heads.insert(serial, key, self.turn, |k| {
            let r = &self.routes[&k];
            r.flow(self.origins[r.waiting.first as usize - 1])
        });
    }

    pub(super) fn enqueue(
        &mut self,
        key: Key,
        id: u64,
        serial: Ticket,
        source: &'static str,
        group: u64,
        nodes: &mut Nodes,
    ) -> Links {
        let origin = Origin {
            serial,
            source,
            group,
        };
        if self.origins.len() < id as usize {
            self.origins.resize(id as usize, origin);
        } else {
            self.origins[id as usize - 1] = origin;
        }
        let route = self.routes.get_mut(&key).unwrap();
        let owner = route.slot;
        let links = route.waiting.append(id, nodes);
        route.backlog += 1;
        if route.backlog == 1 {
            self.promote(key);
        }
        if let Some(slot) = owner {
            self.lanes[slot].waiting += 1;
            self.refresh(slot);
        }
        links
    }

    pub(super) fn dequeue(
        &mut self,
        key: Key,
        id: u64,
        granted: bool,
        links: Links,
        nodes: &mut Nodes,
    ) {
        // A pending load-only repair can still refer to this head.
        if self.wide_load.is_some() {
            self.flush();
        }
        let route = self.routes.get_mut(&key).unwrap();
        let owner = route.slot;
        let head = !route.active && route.waiting.first == id;
        debug_assert!(!granted || head);
        let origin = self.origins[id as usize - 1];
        route.waiting.unlink(links, nodes);
        route.backlog -= 1;
        if self.deferred == Some(origin.serial) {
            self.deferred = None;
        }
        if head {
            let flow = route.flow(origin);
            self.turn += 1;
            let turn = self.turn;
            self.heads(owner)
                .remove(&flow, origin.serial, key, granted.then_some(turn));
            if !granted {
                self.promote(key);
            }
        }
        if let Some(slot) = owner {
            self.lanes[slot].waiting -= 1;
            if !granted {
                self.refresh(slot);
            }
        }
        if !granted {
            self.forget_if_idle(key);
        }
    }

    // Release together with the waiter arena, not when the final reservation
    // has been published but not yet claimed by its owner.
    pub(super) fn drained(&mut self) {
        self.origins = Vec::new();
    }

    pub(super) fn has_fresh(&self) -> bool {
        self.fresh.count != 0
    }

    /// Only a return on this replica can have created an opportunity.
    /// Go through exactly the same per-flow rotation as a global match.
    pub(super) fn local(&self, slot: usize) -> Option<(u64, Key)> {
        debug_assert!(!self.has_fresh());
        let (_, _, key) = self.lanes[slot].heads.first?;
        Some((self.routes[&key].waiting.first, key))
    }

    /// Called before the lock is released, also for unpolled reservations.
    pub(super) fn start(&mut self, key: Option<Key>, slot: usize, load: usize, queued: bool) {
        let mut structural = queued;
        if let Some(key) = key {
            let route = self.routes.get_mut(&key).unwrap();
            debug_assert!(!route.active);
            if route.slot.is_none() {
                structural = true;
                route.slot = Some(slot);
                self.lanes[slot].owners += 1;
                self.lanes[slot].waiting += route.backlog;
            }
            debug_assert_eq!(route.slot, Some(slot));
            route.active = true;
        }
        if structural {
            self.lanes[slot].load = load;
            self.refresh(slot);
        } else {
            self.load_changed(slot, load);
        }
    }

    pub(super) fn finish(&mut self, key: Option<Key>, slot: usize, load: usize) {
        if slot >= self.lanes.len() {
            // Only a keyless listener can still hold a draining slot.
            debug_assert!(key.is_none());
            return;
        }
        if let Some(key) = key {
            let route = self.routes.get_mut(&key).unwrap();
            debug_assert!(route.active && route.slot == Some(slot));
            route.active = false;
            if route.backlog != 0 {
                self.promote(key);
                self.lanes[slot].load = load;
                self.refresh(slot);
                return;
            }
            if !route.open {
                self.lanes[slot].load = load;
                self.forget_if_idle(key);
                return;
            }
        }
        self.load_changed(slot, load);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Independent oracle: enumerate *numbers* of fixed and flexible
    // assignments on each lane. No pressure inequality or greedy rule.
    fn maximize(free: &[usize], pinned: &[usize], room: usize, fresh: usize) -> usize {
        if free.is_empty() || room == 0 {
            return 0;
        }
        let mut best = 0;
        for i in 0..=free[0].min(pinned[0]).min(room) {
            for j in 0..=(free[0] - i).min(fresh).min(room - i) {
                let rest = maximize(&free[1..], &pinned[1..], room - i - j, fresh - j);
                best = best.max(i + j + rest);
            }
        }
        best
    }

    #[test]
    fn every_selected_lane_attains_the_enumerated_maximum_then_minimizes_backlog() {
        let mut cases = 0;
        for n in 1..=3 {
            for mut encoded in 0..9_usize.pow(n as u32) {
                let mut free = vec![0; n];
                let mut pinned = vec![0; n];
                let mut router = Router::new(&vec![0; n], 2);
                for i in 0..n {
                    free[i] = encoded % 3;
                    pinned[i] = encoded / 3 % 3;
                    encoded /= 9;
                    let lane = &mut router.lanes[i];
                    lane.load = 2 - free[i];
                    lane.heads.count = pinned[i];
                    // The tail of a committed key can be much longer than
                    // its single ready head.
                    lane.waiting = pinned[i] * (1 + (n - i) * 4);
                    lane.owners = pinned[i];
                    router.refresh(i);
                }
                router.flush();
                for room in 1..=2 * n + 1 {
                    for b in 1..=3 {
                        cases += 1;
                        let best = maximize(&free, &pinned, room, b);
                        let mut legal = Vec::new();
                        for slot in 0..n {
                            if free[slot] == 0 {
                                continue;
                            }
                            free[slot] -= 1;
                            let here = 1 + maximize(&free, &pinned, room - 1, b - 1);
                            free[slot] += 1;
                            let permitted = free[slot] > pinned[slot]
                                || crate::rules::covered_slot_allowed(
                                    room.min(router.tree[1].free),
                                    router.tree[1].protected,
                                    b,
                                );
                            assert_eq!(permitted, here == best);
                            if here == best {
                                legal.push(slot);
                            }
                        }
                        let expected = legal.into_iter().min_by_key(|&i| {
                            let lane = &router.lanes[i];
                            (lane.work(), lane.load, lane.owners, i)
                        });
                        assert_eq!(router.choose(room, b), expected);
                    }
                }
            }
        }
        assert_eq!(cases, 16605);
    }

    #[test]
    fn strict_demand_surplus_unlocks_a_lighter_covered_lane() {
        let mut r = Router::new(&[0, 0], 2);
        r.lanes[0].waiting = 80;
        r.lanes[0].heads.count = 1;
        r.lanes[1].waiting = 2;
        r.lanes[1].heads.count = 2;
        r.refresh(0);
        r.refresh(1);
        // All four slots can be used only by placing the new key on 0.
        assert_eq!(r.choose(4, 1), Some(0));
        // With room for three, either choice reaches three. Prefer 1.
        assert_eq!(r.choose(3, 1), Some(1));
        // Adding another flexible head also releases that restriction.
        assert_eq!(r.choose(4, 2), Some(1));
    }

    #[test]
    fn reentry_with_a_propagated_route_rejects_the_wait_on_its_own_turn() {
        use super::super::{ChannelScope, Replication, Request, ServiceSchedule};
        let pool = ServicePool::new(ServiceSchedule {
            replication: Replication::Keyed,
            ..ServiceSchedule::default()
        });
        let scope = || ChannelScope {
            name: "a",
            grant: None,
        };
        let key = pool.open_route(scope()).unwrap();
        let options = CallOptions::default().with_route(&key);
        let permit = pool.try_call(scope, &options).unwrap();
        let inner = Request {
            options,
            ..Default::default()
        }
        .enter(Some(&permit));
        assert!(matches!(
            pool.try_call(scope, &inner.options),
            Err(ScheduleError::WouldDeadlock)
        ));
        drop(permit);
        assert!(pool.try_call(scope, &options).is_ok());
    }

    #[test]
    fn unlimited_capacity_does_not_wrap_at_the_machine_word_boundary() {
        let mut r = Router::new(&[1, 0, 0], usize::MAX);
        assert_eq!(r.tree[1].free, usize::MAX);
        assert_eq!(r.choose(usize::MAX, 1), Some(1));
        assert!(crate::rules::covered_slot_allowed(
            usize::MAX,
            usize::MAX,
            1
        ));
        assert!(!crate::rules::covered_slot_allowed(
            usize::MAX,
            usize::MAX - 1,
            1
        ));
    }
}
