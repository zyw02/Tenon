use super::levels::Selector;
use super::routing::Router;
use super::waits::{Destination, Wait, WaitGraph};
use super::{CallOptions, Flow, Load, Replication, RouteGrant, ScheduleError, ServiceSchedule};
use crate::CallError;
use crate::message::WakeBatch;
use std::future::poll_fn;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, Waker};
mod capacity;
mod fair;
#[cfg(feature = "contract-metadata")]
mod local;
mod memory;
mod nodes;
mod ready;
mod shards;
mod window;
pub(super) use nodes::{Line, Links, Nodes};

pub(crate) struct ServicePool {
    pub(crate) policy: ServiceSchedule,
    state: Mutex<State>,
    // Hint only. The controller rechecks eligibility under the queue lock.
    ramping: std::sync::atomic::AtomicU8,
    ready: ready::Ready,
    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
    this: Weak<Self>,
}

/// Which consumer was authorized, including the lifetime of a parent import.
pub(crate) struct ChannelScope<'a> {
    pub(crate) name: &'a str,
    pub(crate) grant: Option<Weak<()>>,
}

struct State {
    destination: Option<Destination>,
    #[cfg(feature = "contract-metadata")]
    local: Option<Box<local::Owner>>,
    #[cfg(feature = "joint-scheduling")]
    joint: Option<Box<super::joint::Joint>>,
    load: Load,
    #[cfg(feature = "queue-metrics")]
    queue_wait: super::QueueWait,
    window: usize,
    feedback: Option<Box<window::Feedback>>,
    slots: Vec<usize>,
    levels: Option<Box<Selector>>,
    router: Option<Box<Router>>,
    resize: Option<usize>,
    drain_waiter: Option<Waker>,
    next_id: u64,
    pending: fair::Fair,
    shared: capacity::Watches,
    nodes: Nodes,
}

struct Node {
    #[cfg(feature = "queue-metrics")]
    enqueued: std::time::Instant,
    links: Links,
    bytes: usize,
    waker: Option<Waker>,
    admission: Admission,
}

enum Admission {
    Queued(Option<Wait>),
    // A caller waiting to send has no buffer credit. It competes in the
    // same FIFO/round-robin and route order as buffered callers.
    Sender(Option<Wait>),
    Reserved(usize),
}

/// A callback cannot outlive this reservation. One reservation per service
/// edge, independent of the top-level kernel and scope admission.
pub(crate) struct Permit<'a> {
    // The binding (or the pending top-level future) already pins this pool.
    // Borrow it until dispatch returns instead of touching a shared Arc count.
    pool: &'a ServicePool,
    pub(super) inline: super::DispatchSlot,
    pub(crate) slot: usize,
    pub(super) key: Option<NonZeroU64>,
    #[cfg(feature = "joint-scheduling")]
    started: Option<std::time::Instant>,
    #[cfg(feature = "joint-scheduling")]
    finished: bool,
}

#[cfg(feature = "joint-scheduling")]
impl Permit<'_> {
    pub(crate) fn joint(&self) -> bool {
        self.started.is_some()
    }

    pub(crate) fn complete(permit: Option<Self>) {
        if let Some(mut p) = permit {
            p.finished = true;
        }
    }
}

// The receiving executor may still be inside a synchronous poll when
// cancellation drops the caller. Keep the exact credit, not a fresh grant.
// Plain local calls never allocate. A continuation has the same physical
// credit as its parent, but the loan alone cannot keep it alive.
#[cfg(all(feature = "ctx", feature = "contract-metadata"))]
#[derive(Default)]
pub(crate) struct External(std::sync::OnceLock<Exit>);

#[cfg(all(feature = "ctx", feature = "contract-metadata"))]
enum Exit {
    Owner(Arc<std::sync::OnceLock<Deferred>>),
    Loan(Weak<std::sync::OnceLock<Deferred>>),
}

#[cfg(all(feature = "ctx", feature = "contract-metadata"))]
impl External {
    fn exit(&self) -> &Exit {
        self.0.get_or_init(|| Exit::Owner(Arc::default()))
    }

    pub(super) fn loan(&self) -> Self {
        let parent = match self.exit() {
            Exit::Owner(exit) => Arc::downgrade(exit),
            Exit::Loan(exit) => exit.clone(),
        };
        Self(Exit::Loan(parent).into())
    }

    pub(crate) fn hold(&self) -> Option<Arc<dyn Send + Sync>> {
        match self.exit() {
            Exit::Owner(exit) => Some(exit.clone()),
            Exit::Loan(exit) => Some(exit.upgrade()?),
        }
    }
}

#[cfg(all(feature = "ctx", feature = "contract-metadata"))]
struct Deferred {
    pool: Arc<ServicePool>,
    release: Release,
}

#[cfg(all(feature = "ctx", feature = "contract-metadata"))]
impl Drop for Deferred {
    fn drop(&mut self) {
        self.release.finish(&self.pool);
    }
}

struct Release {
    slot: usize,
    key: Option<NonZeroU64>,
    stripe: Option<u8>,
    #[cfg(feature = "joint-scheduling")]
    sample: Option<std::time::Duration>,
}

impl Release {
    fn finish(&self, pool: &ServicePool) {
        if let Some(stripe) = self.stripe
            && pool.ready.give_back(stripe)
        {
            return;
        }
        let mut wakes = WakeBatch::default();
        let mut state = pool.state.lock().expect("service queue");
        #[cfg(feature = "joint-scheduling")]
        if let (Some(elapsed), Some(joint)) = (self.sample, &mut state.joint) {
            joint.observe(self.slot, elapsed);
        }
        pool.release(&mut state, self.slot, self.key, &mut wakes);
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let release = Release {
            slot: self.slot,
            key: self.key,
            stripe: match self.inline.credit {
                super::Credit::Local(stripe) => Some(stripe),
                _ => None,
            },
            #[cfg(feature = "joint-scheduling")]
            sample: self.started.filter(|_| self.finished).map(|s| s.elapsed()),
        };
        #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
        if let Some(Exit::Owner(mut exit)) = self.inline.external.0.take()
            && Arc::get_mut(&mut exit).is_none()
        {
            // The permit is the sole writer. Our reference prevents a
            // concurrent last exit from missing the deferred release.
            let pool = self.pool.this.upgrade().expect("borrowed service pool");
            assert!(exit.set(Deferred { pool, release }).is_ok());
            return;
        }
        release.finish(self.pool);
    }
}

impl Admission {
    fn stop_waiting(&mut self, destination: &Option<Destination>) {
        if let Self::Queued(wait) | Self::Sender(wait) = self
            && let Some(ticket) = wait.take()
        {
            destination.as_ref().expect("nested channel").remove(ticket);
        }
    }
}

impl State {
    #[inline]
    fn delegated(&self) -> bool {
        #[cfg(feature = "contract-metadata")]
        return self.local.is_some();
        #[cfg(not(feature = "contract-metadata"))]
        false
    }

    #[inline]
    fn require_native(&mut self) -> Result<(), ScheduleError> {
        if self.delegated() {
            self.load.rejected = self.load.rejected.saturating_add(1);
            return Err(ScheduleError::Busy);
        }
        Ok(())
    }

    fn ready(&self) -> usize {
        self.resize
            .unwrap_or(self.slots.len())
            .min(self.slots.len())
    }

    fn reindex(&mut self, policy: &ServiceSchedule) {
        let slots = &self.slots[..self.ready()];
        if let Some(routes) = &mut self.router {
            routes.resize(slots);
        } else {
            self.levels =
                (slots.len() > 1).then(|| Box::new(Selector::new(slots, policy.per_replica)));
        }
    }

    fn validate(
        &self,
        scope: &ChannelScope<'_>,
        options: CallOptions,
    ) -> Result<Option<NonZeroU64>, ScheduleError> {
        self.router
            .as_ref()
            .map(|router| router.validate(scope.name, scope.grant.as_ref(), options))
            .transpose()
    }

    fn occupy(&mut self, slot: usize, key: Option<NonZeroU64>) {
        self.slots[slot] += 1;
        self.load.acquire();
        if let Some(routes) = &mut self.router {
            routes.start(key, slot, self.slots[slot], self.load.pending() != 0);
        } else if let Some(levels) = &mut self.levels {
            levels.changed(&self.slots, slot, true);
        }
    }

    fn take(&mut self, policy: &ServiceSchedule, key: Option<NonZeroU64>) -> Option<usize> {
        if self.load.running >= self.window {
            return None;
        }
        #[cfg(feature = "joint-scheduling")]
        if let Some(joint) = &mut self.joint {
            // An immediate arrival cannot steal a cross-provider handoff.
            if self.load.pending() != 0 {
                return None;
            }
            let slot = joint.reserve(&self.slots, policy.per_replica, None)?;
            self.occupy(slot, None);
            return Some(slot);
        }
        let ready = self.ready();
        let index = if let Some(routes) = &mut self.router {
            routes.immediate(key, self.window - self.load.running)?
        } else if let Some(index) = &self.levels {
            index.least(&self.slots)?
        } else {
            0
        };
        if !crate::rules::slot_available(
            index,
            ready,
            self.slots[index],
            policy.per_replica,
            self.load.running,
            self.window,
        ) {
            return None;
        }
        self.occupy(index, key);
        Some(index)
    }

    fn release(
        &mut self,
        policy: &ServiceSchedule,
        slot: usize,
        key: Option<NonZeroU64>,
        wakes: &mut WakeBatch,
    ) {
        // For a singleton or a fully occupied set of serial replicas the
        // released slot is the only choice. Keep it reserved, changing only
        // the owner. No transient free list entry or redundant selection.
        #[cfg(feature = "joint-scheduling")]
        let joint = self.joint.is_some();
        #[cfg(not(feature = "joint-scheduling"))]
        let joint = false;
        if self.load.pending() != 0
            && self.load.running <= self.window
            && crate::rules::direct_handoff(
                self.slots.len(),
                policy.per_replica,
                self.load.running,
                self.resize.is_some(),
                self.router.is_some(),
                joint,
            )
        {
            let id = self.pending.take(&mut self.nodes);
            self.load.admitted = self.load.admitted.saturating_add(1);
            self.grant(id, slot, wakes);
            return;
        }
        self.slots[slot] -= 1;
        self.load.running -= 1;
        #[cfg(feature = "joint-scheduling")]
        if let Some(joint) = &mut self.joint {
            joint.release(slot, wakes);
        }
        if let Some(routes) = &mut self.router {
            routes.finish(key, slot, self.slots[slot]);
            if self.load.pending() != 0
                && crate::rules::local_route(
                    self.resize.is_some(),
                    routes.has_fresh(),
                    self.load.running + 1,
                    self.window,
                    self.slots.len(),
                    policy.per_replica,
                )
            {
                if let Some((id, next)) = routes.local(slot) {
                    self.give_route(id, next, slot);
                    self.grant(id, slot, wakes);
                }
                return;
            }
        } else if let Some(levels) = &mut self.levels {
            levels.changed(&self.slots, slot, false);
        }
        if slot >= self.ready()
            && let Some(waiter) = self.drain_waiter.take()
        {
            wakes.push(waiter);
        }
        if self.load.pending() != 0 {
            self.distribute(policy, wakes);
        }
    }

    fn distribute(&mut self, policy: &ServiceSchedule, wakes: &mut WakeBatch) {
        #[cfg(feature = "joint-scheduling")]
        if self.load.pending() == 0
            && let Some(joint) = &mut self.joint
        {
            joint.withdraw(wakes);
        }
        // Reserve for the selected waiter under the lock. A new arrival must
        // not steal the slot between unlock and the next poll of that waiter.
        while self.load.pending() != 0 && self.load.running < self.window {
            let ready = self.ready();
            let (id, slot) = if let Some(routes) = &mut self.router {
                let Some((id, key, slot)) = routes.next(self.window - self.load.running) else {
                    break;
                };
                // The summary tree is an index. The actual counters and
                // grant remain authoritative at the reservation boundary.
                if !crate::rules::slot_available(
                    slot,
                    ready,
                    self.slots[slot],
                    policy.per_replica,
                    self.load.running,
                    self.window,
                ) {
                    debug_assert!(false, "inconsistent route index");
                    break;
                }
                self.give_route(id, key, slot);
                (id, slot)
            } else {
                #[cfg(feature = "joint-scheduling")]
                let grant = if let Some(joint) = &mut self.joint {
                    joint
                        .reserve(&self.slots, policy.per_replica, Some(wakes))
                        .inspect(|&slot| self.occupy(slot, None))
                } else {
                    self.take(policy, None)
                };
                #[cfg(not(feature = "joint-scheduling"))]
                let grant = self.take(policy, None);
                let Some(slot) = grant else {
                    break;
                };
                (self.pending.take(&mut self.nodes), slot)
            };
            self.grant(id, slot, wakes);
        }
    }

    fn reclaim_routes(&mut self) {
        if self.nodes.is_empty()
            && let Some(routes) = &mut self.router
        {
            routes.drained();
        }
    }

    fn give_route(&mut self, id: u64, key: NonZeroU64, slot: usize) {
        let links = self.nodes.get_mut(&id).expect("ready head").links;
        self.router
            .as_mut()
            .unwrap()
            .dequeue(key, id, true, links, &mut self.nodes);
        self.occupy(slot, Some(key));
    }

    fn grant(&mut self, id: u64, slot: usize, wakes: &mut WakeBatch) {
        let node = self.nodes.get_mut(&id).expect("queued request");
        if matches!(node.admission, Admission::Sender(_)) {
            self.load.backpressured -= 1;
        } else {
            self.load.dequeue(node.bytes);
        }
        node.admission.stop_waiting(&self.destination);
        node.admission = Admission::Reserved(slot);
        #[cfg(feature = "queue-metrics")]
        self.queue_wait.observe(node.enqueued.elapsed());
        if let Some(waker) = node.waker.take() {
            wakes.push(waker);
        }
    }
}

impl ServicePool {
    pub(crate) fn new(policy: ServiceSchedule) -> Arc<Self> {
        Self::build(policy, None)
    }

    pub(crate) fn for_owner(
        policy: ServiceSchedule,
        context: &crate::Context,
        waits: &std::sync::OnceLock<WaitGraph>,
    ) -> Arc<Self> {
        Self::build(policy, Destination::for_owner(policy, context, waits))
    }

    fn build(policy: ServiceSchedule, destination: Option<Destination>) -> Arc<Self> {
        let slots = vec![0; policy.replicas];
        let keyed = policy.replication == Replication::Keyed;
        Arc::new_cyclic(|_this| Self {
            policy,
            #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
            this: _this.clone(),
            ramping: policy.initial_stage(),
            ready: ready::Ready::new(policy),
            state: Mutex::new(State {
                destination,
                #[cfg(feature = "contract-metadata")]
                local: None,
                #[cfg(feature = "joint-scheduling")]
                joint: None,
                load: Load::default(),
                #[cfg(feature = "queue-metrics")]
                queue_wait: super::QueueWait::default(),
                window: policy.max_in_flight,
                feedback: policy.feedback(),
                levels: (!keyed && policy.replicas > 1)
                    .then(|| Box::new(Selector::new(&slots, policy.per_replica))),
                router: keyed.then(|| Box::new(Router::new(&slots, policy.per_replica))),
                slots,
                resize: None,
                drain_waiter: None,
                next_id: 0,
                pending: fair::Fair::default(),
                shared: capacity::Watches::default(),
                nodes: Nodes::default(),
            }),
        })
    }

    pub(super) fn record_expiry(&self) {
        let mut state = self.state.lock().expect("service queue");
        state.load.expired = state.load.expired.saturating_add(1);
    }

    pub(super) fn record_wait_cancellation(&self) {
        let mut state = self.state.lock().expect("service queue");
        state.load.cancelled = state.load.cancelled.saturating_add(1);
    }

    pub(crate) fn load(&self) -> Load {
        self.load_locked(&self.state.lock().expect("service queue"))
    }

    #[cfg(feature = "queue-metrics")]
    pub(crate) fn load_with_queue_wait(&self) -> (Load, super::QueueWait) {
        let state = self.state.lock().expect("service queue");
        (self.load_locked(&state), state.queue_wait)
    }

    fn load_locked(&self, state: &State) -> Load {
        let mut load = Load {
            ready_replicas: state.ready() - usize::from(state.delegated()),
            draining_replicas: state.slots.len() - state.ready(),
            waiting_for_quota: state.shared.len(),
            concurrency_limit: state
                .window
                .min(self.policy.per_replica.saturating_mul(state.ready())),
            ..state.load
        };
        self.ready.snapshot(&mut load);
        load
    }

    #[cfg(feature = "joint-scheduling")]
    pub(super) fn attach(&self, joint: super::joint::Joint) {
        let mut s = self.state.lock().expect("service queue");
        debug_assert!(s.router.is_none() && s.joint.is_none());
        self.centralize(&mut s);
        s.levels = None;
        s.feedback = None;
        s.joint = Some(Box::new(joint));
    }

    pub(crate) fn resize(&self, count: usize) -> Result<Resize<'_>, ScheduleError> {
        if !self.policy.elastic() {
            return Err(ScheduleError::Unsupported);
        }
        if !(self.policy.min..=self.policy.max).contains(&count) {
            return Err(ScheduleError::InvalidConfiguration);
        }
        let mut state = self.state.lock().expect("service queue");
        if state.resize.is_some()
            || state
                .router
                .as_ref()
                .is_some_and(|router| !router.can_shrink(count))
        {
            return Err(ScheduleError::Busy);
        }
        // A new arrival must not claim a freshly added slot between publish
        // and the queued handoffs in Resize::drop.
        state.resize = Some(count.min(state.slots.len()));
        if count < state.slots.len() {
            state.reindex(&self.policy);
        }
        Ok(Resize {
            pool: self,
            old: state.slots.len(),
            count,
        })
    }

    pub(crate) fn open_route(
        self: &Arc<Self>,
        scope: ChannelScope<'_>,
    ) -> Result<RouteGrant, ScheduleError> {
        let mut state = self.state.lock().expect("service queue");
        state
            .router
            .as_mut()
            .ok_or(ScheduleError::Unsupported)?
            .open(self, scope.name, scope.grant)
    }

    pub(super) fn close_route(&self, id: NonZeroU64) {
        self.state
            .lock()
            .expect("service queue")
            .router
            .as_mut()
            .expect("keyed provider")
            .close(id);
    }

    /// Inline listeners charge the provider, but do not access a routed handler.
    pub(crate) fn try_enter(&self) -> Result<Permit<'_>, ScheduleError> {
        self.try_reserve(None)
    }

    #[inline]
    pub(crate) fn try_call<'a>(
        &self,
        scope: impl FnOnce() -> ChannelScope<'a>,
        options: &CallOptions,
    ) -> Result<Permit<'_>, ScheduleError> {
        if self.policy.replication == Replication::Keyed {
            self.try_reserve(Some((&scope(), options)))
        } else {
            self.try_reserve(None)
        }
    }

    #[inline]
    fn local_permit(&self) -> Option<Permit<'_>> {
        let (index, slot) = self.ready.take(&self.policy)?;
        let mut inline = super::DispatchSlot::new(&self.policy);
        inline.credit = super::Credit::Local(index);
        Some(Permit {
            pool: self,
            inline,
            slot,
            key: None,
            #[cfg(feature = "joint-scheduling")]
            started: None,
            #[cfg(feature = "joint-scheduling")]
            finished: false,
        })
    }

    fn centralize(&self, state: &mut State) {
        self.ready.collect(&self.policy, state);
    }

    fn release(
        &self,
        state: &mut State,
        slot: usize,
        key: Option<NonZeroU64>,
        wakes: &mut WakeBatch,
    ) {
        // A cancelled reservation supplies no sample to observe().
        self.stop_cold();
        state.release(&self.policy, slot, key, wakes);
        // A handoff is still busy. Only a full drain resets admission.
        if state.load.running == 0
            && state.load.pending() == 0
            && let Some(control) = &mut state.feedback
        {
            self.reset_feedback(control);
            state.adjust_window(self.policy.max_in_flight);
        }
        self.ready.reopen(state);
    }

    fn try_reserve(
        &self,
        call: Option<(&ChannelScope<'_>, &CallOptions)>,
    ) -> Result<Permit<'_>, ScheduleError> {
        if let Some(permit) = self.local_permit() {
            return Ok(permit);
        }
        let mut state = self.state.lock().expect("service queue");
        state.require_native()?;
        self.centralize(&mut state);
        let key = match call {
            Some((scope, options)) => state.validate(scope, *options)?,
            None => None,
        };
        let Some(slot) = state.take(&self.policy, key) else {
            state.load.rejected = state.load.rejected.saturating_add(1);
            return Err(ScheduleError::Busy);
        };
        Ok(Permit {
            pool: self,
            inline: super::DispatchSlot::new(&self.policy),
            slot,
            key,
            #[cfg(feature = "joint-scheduling")]
            started: state.joint.as_ref().map(|_| std::time::Instant::now()),
            #[cfg(feature = "joint-scheduling")]
            finished: false,
        })
    }

    /// Only wake here. Each waiter rechecks its own authorization, which may
    /// differ for an old admitted chain and a new top-level call.
    pub(crate) fn recheck(&self, wakes: &mut WakeBatch) {
        let mut state = self.state.lock().expect("service queue");
        #[cfg(feature = "contract-metadata")]
        if let Some(waker) = state.local.as_mut().and_then(|owner| owner.waker.take()) {
            wakes.push(waker);
        }
        if let Some(waker) = state.drain_waiter.take() {
            wakes.push(waker);
        }
        state.shared.recheck(wakes);
        state.nodes.recheck(wakes);
    }

    pub(crate) fn enter<'a>(
        &'a self,
        scope: ChannelScope<'_>,
        source: &'static str,
        options: CallOptions,
        callers: Option<&super::Caller<'_>>,
        charge: &WaitCharge,
        check: impl Fn() -> Result<(), CallError>,
    ) -> impl Future<Output = Result<Permit<'a>, CallError>> {
        let mut queued: Option<Waiting<'_>> = None;
        poll_fn(move |cx| {
            if queued.is_none() {
                if let Some(permit) = self.local_permit() {
                    return Poll::Ready(Ok(permit));
                }
                if self.policy.replication == Replication::Keyed {
                    check()?;
                }
            }
            // Never run a host waker (including its clone and drop) or take
            // the kernel state lock from within the scheduler lock.
            let mut next = (queued.is_none() && self.policy.waitable()).then(|| cx.waker().clone());
            #[cfg(feature = "joint-scheduling")]
            let mut wakes = WakeBatch::default();
            let mut state = self.state.lock().expect("service queue");
            state.require_native()?;
            self.centralize(&mut state);
            let key = match queued.as_ref() {
                Some(waiter) => waiter.key,
                None => state.validate(&scope, options)?,
            };
            let slot = if let Some(waiter) = queued.as_ref() {
                let node = state.nodes.get_mut(&waiter.id).expect("queued request");
                let slot = if let Admission::Reserved(slot) = node.admission {
                    slot
                } else {
                    if node
                        .waker
                        .as_ref()
                        .is_some_and(|old| old.will_wake(cx.waker()))
                    {
                        drop(state);
                        check()?;
                        return Poll::Pending;
                    }
                    drop(state);
                    next = Some(cx.waker().clone());
                    state = self.state.lock().expect("service queue");
                    let node = state.nodes.get_mut(&waiter.id).expect("queued request");
                    if let Admission::Reserved(slot) = node.admission {
                        // A handoff won the race. The extra waker lives until
                        // after we have released the lock.
                        slot
                    } else {
                        let old = std::mem::replace(&mut node.waker, next);
                        drop(state);
                        drop(old);
                        check()?;
                        return Poll::Pending;
                    }
                };
                state.nodes.remove(&waiter.id);
                state.reclaim_routes();
                if options.deadline.is_some() {
                    charge.set(false);
                }
                queued.take().expect("queued request").claimed = true;
                slot
            } else if let Some(slot) = state.take(&self.policy, key) {
                slot
            } else {
                #[cfg(feature = "joint-scheduling")]
                if options.inside_joint && state.joint.is_some() {
                    return Poll::Ready(Err(ScheduleError::WouldDeadlock.into()));
                }
                let serial = state.next_id.checked_add(1).ok_or(ScheduleError::Busy)?;
                // Account for an actual waiter only after both checks pass.
                // Never register before acquiring the same lock as handoff.
                let State {
                    load, destination, ..
                } = &mut *state;
                let (wait, sender) = load.enqueue_with(
                    self.policy.queue,
                    options.bytes,
                    self.policy.backpressure,
                    || match (destination, callers) {
                        (Some(dst), Some(caller)) => dst.register(caller),
                        _ => Ok(None),
                    },
                )?;
                state.next_id = serial;
                let id = state.nodes.next();
                let group = options.group;
                let (line, links) = if let Some(key) = key {
                    let State { router, nodes, .. } = &mut *state;
                    let links = router
                        .as_mut()
                        .unwrap()
                        .enqueue(key, id, serial, source, group, nodes);
                    (0, links)
                } else {
                    let State { pending, nodes, .. } = &mut *state;
                    pending.append(scope.name, source, group, id, nodes)
                };
                state.nodes.insert(
                    id,
                    Node {
                        #[cfg(feature = "queue-metrics")]
                        enqueued: std::time::Instant::now(),
                        links,
                        bytes: options.bytes,
                        waker: next,
                        admission: if sender {
                            Admission::Sender(wait)
                        } else {
                            Admission::Queued(wait)
                        },
                    },
                );
                if options.deadline.is_some() {
                    charge.set(true);
                }
                queued = Some(Waiting {
                    pool: self,
                    id,
                    key,
                    line,
                    claimed: false,
                    timed: options.deadline.is_some(),
                });
                // Register under the same domain lock that observes availability.
                // Retrying here closes the gap between a failed try and enqueue.
                #[cfg(feature = "joint-scheduling")]
                if state.joint.is_some() && state.load.pending() == 1 {
                    state.distribute(&self.policy, &mut wakes);
                }
                drop(state);
                // A concurrent revocation may have happened just before insert.
                check()?;
                return Poll::Pending;
            };
            #[cfg(feature = "joint-scheduling")]
            let started = state.joint.as_ref().map(|_| std::time::Instant::now());
            drop(state);
            Poll::Ready(Ok(Permit {
                pool: self,
                inline: super::DispatchSlot::new(&self.policy),
                slot,
                key,
                #[cfg(feature = "joint-scheduling")]
                started,
                #[cfg(feature = "joint-scheduling")]
                finished: false,
            }))
        })
    }
}

// The deadline wrapper borrows the same queue state as the pinned
// operation. They can be dropped at different instants. Only the wrapper
// decides whether a timed wait ended in cancellation or expiry. Ordinary
// calls that never queue do not write the flag.
#[derive(Default)]
pub(crate) struct WaitCharge(std::sync::atomic::AtomicBool);

impl WaitCharge {
    fn set(&self, value: bool) {
        self.0.store(value, std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn pending(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

struct Waiting<'a> {
    pool: &'a ServicePool,
    id: u64,
    key: Option<NonZeroU64>,
    line: usize,
    claimed: bool,
    timed: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.claimed {
            return;
        }
        let mut wakes = WakeBatch::default();
        let mut state = self.pool.state.lock().expect("service queue");
        let mut node = state.nodes.remove(&self.id).expect("dropped waiter");
        // Withdraw graph edges before admitting another caller. Waker drop
        // still occurs outside the provider lock.
        node.admission.stop_waiting(&state.destination);
        if let Admission::Reserved(slot) = node.admission {
            self.pool.release(&mut state, slot, self.key, &mut wakes);
        } else {
            if let Some(key) = self.key {
                let State { router, nodes, .. } = &mut *state;
                router
                    .as_mut()
                    .unwrap()
                    .dequeue(key, self.id, false, node.links, nodes);
            } else {
                let State { pending, nodes, .. } = &mut *state;
                pending.unlink(self.line, node.links, false, nodes);
            }
            if matches!(node.admission, Admission::Sender(_)) {
                state.load.backpressured -= 1;
            } else {
                state.load.dequeue(node.bytes);
            }
            #[cfg(feature = "joint-scheduling")]
            if state.joint.is_some() && state.load.pending() == 0 {
                state.distribute(&self.pool.policy, &mut wakes);
            }
            // Removing an unreserved ordered waiter frees no permit.
            // Its next head has exactly the same eligible destination(s).
            // A reserved cancellation goes through release() above.
        }
        state.reclaim_routes();
        // Timed waits were accounted at the operation's terminal poll or
        // cancellation. Unlinking their nodes can happen much later.
        if !self.timed {
            state.load.cancelled = state.load.cancelled.saturating_add(1);
        }
        drop(state);
        drop(node);
    }
}

#[cfg(feature = "joint-scheduling")]
impl std::task::Wake for ServicePool {
    fn wake(self: Arc<Self>) {
        let mut wakes = WakeBatch::default();
        self.state
            .lock()
            .expect("service queue")
            .distribute(&self.policy, &mut wakes);
    }
}

/// While shrinking, stop assigning the upper slots but count their calls and
/// unclaimed handoffs until they drain. Dropping this operation rolls back.
pub(crate) struct Resize<'a> {
    pool: &'a ServicePool,
    pub(crate) old: usize,
    count: usize,
}

impl Resize<'_> {
    pub(crate) async fn drain(
        &self,
        check: impl Fn() -> Result<(), CallError>,
    ) -> Result<(), CallError> {
        if self.old <= self.count {
            return Ok(());
        }
        poll_fn(|cx| {
            let next = cx.waker().clone();
            let mut state = self.pool.state.lock().expect("service queue");
            if state.slots[self.count..].iter().all(|used| *used == 0) {
                return Poll::Ready(Ok(()));
            }
            let old = state.drain_waiter.replace(next);
            drop(state);
            drop(old);
            check()?;
            Poll::Pending
        })
        .await
    }

    /// Caller has installed every handler for every alias before publishing.
    pub(crate) fn publish(&self) {
        self.pool
            .state
            .lock()
            .expect("service queue")
            .slots
            .resize(self.count, 0);
    }
}

impl Drop for Resize<'_> {
    fn drop(&mut self) {
        let mut wakes = WakeBatch::default();
        let mut state = self.pool.state.lock().expect("service queue");
        let previous = state.ready();
        state.resize = None;
        if state.ready() != previous {
            state.reindex(&self.pool.policy);
        }
        let old = state.drain_waiter.take();
        state.distribute(&self.pool.policy, &mut wakes);
        drop(state);
        drop(old);
    }
}
