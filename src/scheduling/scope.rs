//! A task scope is a cancellation and completion boundary, never a scheduler.
//! The provider owns its ServicePool. This tree does not store job payloads,
//! select replicas, create executors, or hand out additional service capacity.
use super::{ChannelScope, Load, Replication, Request, ScheduleError, ServicePool, Signal};
use crate::message::WakeBatch;
use crate::runtime::{Admission, Generation};
use crate::service::ServiceAccess;
use crate::task::{TaskOwner, TaskPool};
use crate::{CallContext, CallError, StartContext, StartResult, TaskContext};
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, Waker};
use std::time::Instant;

type Id = u64;

// Count live waits, including sibling futures. A timer dropped by a losing
// select branch must not classify a later opaque suspension as clock work.
#[cfg(feature = "ctx")]
struct ClockWait<'a>(&'a super::DispatchSlot);

#[cfg(feature = "ctx")]
impl Drop for ClockWait<'_> {
    fn drop(&mut self) {
        self.0.clock_micros.store(u32::MAX, Ordering::Relaxed);
        self.0.clock_waits.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A group of related operations belonging to one particular plugin activation.
/// Drop requests cancellation. Use join to observe actual completion, or
/// cancel_and_wait to withdraw first. Children share the existing channel.
#[must_use = "dropping a task scope cancels its members"]
pub struct TaskScope<'a> {
    #[cfg(feature = "ctx")]
    activation: Option<Weak<BranchTasks>>,
    tree: Arc<Tree>,
    id: Id,
    pub(super) request: Request<'a>,
    pub(super) view: Option<&'a Arc<Generation>>,
}

/// Counts include work in all descendants, even after a child handle is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskScopeStatus {
    pub closed: bool,
    pub cancelled: bool,
    pub outstanding: usize,
    pub peak_outstanding: usize,
}

/// Read-only cancellation and timeout information for a scoped future.
#[derive(Clone)]
pub struct TaskSignal {
    signal: Arc<Signal>,
    deadline: Option<Instant>,
}

impl TaskSignal {
    pub fn is_cancelled(&self) -> bool {
        self.signal.cancelled() || self.deadline.is_some_and(|t| Instant::now() >= t)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
}

pub(crate) struct Tree {
    owner: Weak<TaskOwner>,
    pool: Weak<TaskPool>,
    channel: Arc<ServicePool>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next: Id,
    groups: BTreeMap<Id, Group>,
}

// A call-scoped timer normally has exactly one member. Avoid allocating
// a tree node per request. On overlap keep the original ticket ordering.
#[derive(Default)]
enum Registrations {
    #[default]
    Empty,
    One(Id, Waker),
    Many(BTreeMap<Id, Waker>),
}

impl Registrations {
    fn insert(&mut self, id: Id, waker: Waker) -> Option<Waker> {
        match self {
            Self::Many(map) => return map.insert(id, waker),
            Self::One(ticket, old) if *ticket == id => return Some(std::mem::replace(old, waker)),
            _ => {}
        }
        *self = match std::mem::take(self) {
            Self::One(ticket, old) => Self::Many(BTreeMap::from([(ticket, old), (id, waker)])),
            _ => Self::One(id, waker),
        };
        None
    }

    fn remove(&mut self, id: Id) -> Option<Waker> {
        match self {
            Self::Many(map) => map.remove(&id),
            Self::One(ticket, _) if *ticket == id => {
                let Self::One(_, waker) = std::mem::take(self) else {
                    unreachable!()
                };
                Some(waker)
            }
            _ => None,
        }
    }

    fn drain_into(&mut self, wakes: &mut WakeBatch) {
        match std::mem::take(self) {
            Self::Empty => {}
            Self::One(_, waker) => wakes.push(waker),
            Self::Many(map) => {
                for waker in map.into_values() {
                    wakes.push(waker);
                }
            }
        }
    }
}

struct Group {
    parent: Option<Id>,
    children: BTreeSet<Id>,
    signal: Arc<Signal>,
    closed: bool,
    // Only a registered effect needs to expose closure without taking the
    // tree lock or keeping the scope alive.
    #[cfg(feature = "ctx")]
    effect: Option<Arc<AtomicBool>>,
    detached: bool,
    outstanding: usize,
    peak: usize,
    // A blocking task already has a TaskTicket. Only suspended async
    // operations and joiners need an additional notification target.
    polls: Registrations,
    joins: BTreeMap<Id, Waker>,
    blocking: usize,
}

impl Group {
    fn mark_closed(&mut self) {
        self.closed = true;
        #[cfg(feature = "ctx")]
        if let Some(disposed) = self.effect.take() {
            disposed.store(true, Ordering::Release);
        }
    }
}

impl State {
    fn next(&mut self) -> Result<Id, CallError> {
        self.next = self.next.checked_add(1).ok_or(ScheduleError::Busy)?;
        Ok(self.next)
    }

    // Traverse explicitly so a deep tree cannot overflow the caller's stack.
    // An ancestor joins on outstanding work, never on live handle count.
    fn seal(&mut self, id: Id, cancel: bool, wakes: &mut WakeBatch) -> bool {
        let mut stack = Vec::new();
        let mut root = Some(id);
        let mut notify = false;
        while let Some(next) = root.take().or_else(|| stack.pop()) {
            let g = self.groups.get_mut(&next).expect("live task scope");
            if g.signal.cancelled() || (!cancel && g.closed) {
                continue;
            }
            g.mark_closed();
            if cancel {
                g.signal.stop_group();
                notify |= g.blocking != 0;
                g.polls.drain_into(wakes);
            }
            stack.extend(g.children.iter().copied());
        }
        notify
    }

    fn reclaim(&mut self, mut id: Id) {
        loop {
            let g = &self.groups[&id];
            if !g.detached || g.outstanding != 0 || !g.children.is_empty() {
                break;
            }
            let Some(p) = self.groups.remove(&id).unwrap().parent else {
                break;
            };
            self.groups.get_mut(&p).unwrap().children.remove(&id);
            id = p;
        }
    }
}

impl Tree {
    // Called with the task pool lock held. Only transfer wake ownership.
    // The existing owner-withdrawal path wakes the blocking pool once.
    pub(crate) fn withdraw(&self, wakes: &mut WakeBatch) {
        let mut state = self.state.lock().expect("task scopes");
        for group in state.groups.values_mut() {
            group.mark_closed();
            group.signal.stop_group();
            group.polls.drain_into(wakes);
        }
    }

    fn create(&self, parent: Option<Id>) -> Result<Id, CallError> {
        let owner = self.owner.upgrade().ok_or(CallError::Retired)?;
        let mut state = self.state.lock().expect("task scopes");
        if owner.is_cancelled() {
            return Err(ScheduleError::Cancelled.into());
        }
        let id = state.next()?;
        if let Some(p) = parent {
            let g = state.groups.get_mut(&p).ok_or(ScheduleError::Cancelled)?;
            if g.closed {
                return Err(ScheduleError::Cancelled.into());
            }
            g.children.insert(id);
        }
        state.groups.insert(
            id,
            Group {
                parent,
                children: BTreeSet::new(),
                closed: false,
                #[cfg(feature = "ctx")]
                effect: None,
                detached: false,
                outstanding: 0,
                peak: 0,
                signal: Signal::for_group(id),
                polls: Registrations::default(),
                joins: BTreeMap::new(),
                blocking: 0,
            },
        );
        Ok(id)
    }

    fn enter(self: &Arc<Self>, id: Id, blocking: bool) -> Result<Member, CallError> {
        let mut state = self.state.lock().expect("task scopes");
        let ticket = if blocking { None } else { Some(state.next()?) };
        let g = state.groups.get_mut(&id).expect("live scope");
        if g.closed {
            return Err(ScheduleError::Cancelled.into());
        }
        let signal = g.signal.clone();
        if blocking {
            g.blocking += 1;
        }
        let mut current = Some(id);
        while let Some(i) = current {
            let g = state.groups.get_mut(&i).unwrap();
            g.outstanding += 1;
            g.peak = g.peak.max(g.outstanding);
            current = g.parent;
        }
        Ok(Member {
            tree: self.clone(),
            id,
            ticket,
            signal,
        })
    }
}

// A membership is never an execution permit. Its last drop occurs after the
// future, or the blocking job's captures, pins, ticket and worker reservation.
pub(crate) struct Member {
    tree: Arc<Tree>,
    id: Id,
    ticket: Option<Id>,
    signal: Arc<Signal>,
}

impl Member {
    pub(super) fn signal(&self) -> Arc<Signal> {
        self.signal.clone()
    }

    fn watch(&self, waker: &Waker) -> Result<(), CallError> {
        let next = waker.clone();
        let mut state = self.tree.state.lock().expect("task scopes");
        if self.signal.cancelled() {
            return Err(ScheduleError::Cancelled.into());
        }
        let g = state.groups.get_mut(&self.id).unwrap();
        let prev = g.polls.insert(self.ticket.expect("async member"), next);
        drop(state);
        drop(prev);
        Ok(())
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        let mut wakes = WakeBatch::default();
        let mut state = self.tree.state.lock().expect("task scopes");
        let g = state.groups.get_mut(&self.id).unwrap();
        let old = if let Some(k) = self.ticket {
            g.polls.remove(k)
        } else {
            g.blocking -= 1;
            None
        };
        let mut current = Some(self.id);
        while let Some(i) = current {
            let g = state.groups.get_mut(&i).unwrap();
            g.outstanding -= 1;
            if g.outstanding == 0 {
                for (_, w) in std::mem::take(&mut g.joins) {
                    wakes.push(w);
                }
            }
            current = g.parent;
        }
        state.reclaim(self.id);
        drop(state);
        drop(old);
    }
}

struct Joiner<'a> {
    tree: &'a Tree,
    id: Id,
    key: Option<Id>,
}
impl Drop for Joiner<'_> {
    fn drop(&mut self) {
        if let Some(k) = self.key {
            let old = self
                .tree
                .state
                .lock()
                .expect("task scopes")
                .groups
                .get_mut(&self.id)
                .unwrap()
                .joins
                .remove(&k);
            drop(old);
        }
    }
}

pub(super) struct Loan<'a>(pub(super) &'a AtomicBool);
impl Drop for Loan<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// A local activation does not own a second pool. The first scope creates
/// one ordinary child subtree of the parent's channel. Retaining the same
/// activation moves its publication marker to the new revision before the
/// runtime retires the previous one.
#[cfg(feature = "ctx")]
#[derive(Default)]
pub(crate) struct BranchTasks {
    published: std::sync::atomic::AtomicU64,
    closed: AtomicBool,
    root: Mutex<Option<Box<TaskScope<'static>>>>,
}
#[cfg(feature = "ctx")]
impl BranchTasks {
    pub(crate) fn publish(&self, revision: u64) {
        self.published.store(revision, Ordering::Release);
    }
    pub(crate) fn retire(&self, revision: u64, wakes: &mut WakeBatch) {
        if !crate::rules::retire_branch(self.published.load(Ordering::Acquire), revision) {
            return;
        }
        self.closed.store(true, Ordering::Release);
        let slot = self.root.lock().expect("local task owner");
        if let Some(root) = slot.as_ref() {
            // TaskPool::cancel, called during the same commit, notifies parked
            // blocking jobs. User wakers are run after the state lock is gone.
            root.tree
                .state
                .lock()
                .expect("task scopes")
                .seal(root.id, true, wakes);
        }
    }
    pub(crate) fn busy(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            && self
                .root
                .lock()
                .expect("local task owner")
                .as_ref()
                .is_some_and(|root| root.status().outstanding != 0)
    }
    fn active(&self) -> bool {
        self.published.load(Ordering::Acquire) != 0 && !self.closed.load(Ordering::Acquire)
    }
    pub(super) fn child<'a>(
        self: &Arc<Self>,
        owner: &Arc<TaskOwner>,
        pool: &Arc<TaskPool>,
        view: Option<&'a Arc<Generation>>,
        request: Request<'a>,
    ) -> Result<TaskScope<'a>, CallError> {
        let mut slot = self.root.lock().expect("local task owner");
        if self.closed.load(Ordering::Acquire) {
            return Err(ScheduleError::Cancelled.into());
        }
        if slot.is_none() {
            *slot = Some(Box::new(TaskScope::new(
                owner,
                pool,
                None,
                Request::default(),
                None,
            )?));
        }
        let root = slot.as_ref().expect("local task root");
        let mut scope = TaskScope::new(owner, pool, view, request, Some(root.id))?;
        scope.activation = Some(Arc::downgrade(self));
        Ok(scope)
    }
}

impl StartContext<'_> {
    /// Capture a group for this activation. Calls require a committed owner.
    /// Do not await this independent entry from inside its own service.
    /// Use CallContext::task_scope there to borrow the current reservation.
    pub fn task_scope(&self) -> Result<TaskScope<'static>, CallError> {
        #[cfg(feature = "ctx")]
        if let Some(branch) = self.branch_tasks() {
            return branch.child(&self.events.owner, self.task_pool, None, Request::default());
        }
        TaskScope::new(
            &self.events.owner,
            self.task_pool,
            None,
            Request::default(),
            None,
        )
    }
}

impl CallContext<'_> {
    /// An optional child group. Calls through ctx already have a channel,
    /// even if the plugin never requests a task scope.
    pub fn task_scope(&self) -> Result<TaskScope<'_>, CallError> {
        let ServiceAccess::Committed(view) = self.access else {
            return Err(CallError::TaskOutsideCall);
        };
        let (owner, pool) = view.task_origin(self.component());
        if self.cancelled() {
            return Err(if self.request.options.expired() {
                ScheduleError::DeadlineExceeded
            } else {
                ScheduleError::Cancelled
            }
            .into());
        }
        #[cfg(feature = "ctx")]
        if let Some(branch) = self.branch_tasks() {
            return branch.child(owner, pool, Some(view), self.request);
        }
        // Only a task's own service view can inherit that task's private id.
        // A dependency in the same request may have an unrelated tree.
        let parent = if self.invocation.is_none() {
            self.request.signal.and_then(Signal::group)
        } else {
            None
        };
        TaskScope::new(owner, pool, Some(view), self.request, parent)
    }
}

impl TaskContext<'_> {
    /// A group created by a scoped blocking job stays in the same tree.
    pub fn task_scope(&self) -> Result<TaskScope<'_>, CallError> {
        if self.is_cancelled() {
            return Err(ScheduleError::Cancelled.into());
        }
        let req = Request {
            scope: self.flow_scope,
            options: self.options,
            signal: self.signal,
            ..Default::default()
        };
        TaskScope::new(
            self.owner,
            self.pool,
            None,
            req,
            self.signal.and_then(Signal::group),
        )
    }
}

impl<'a> TaskScope<'a> {
    pub(super) fn new(
        owner: &Arc<TaskOwner>,
        pool: &Arc<TaskPool>,
        view: Option<&'a Arc<Generation>>,
        request: Request<'a>,
        parent: Option<Id>,
    ) -> Result<Self, CallError> {
        let tree = owner
            .scopes
            .get_or_init(|| {
                Arc::new(Tree {
                    owner: Arc::downgrade(owner),
                    pool: Arc::downgrade(pool),
                    // A plugin with only background work can opt in without exporting
                    // a service. Never make another channel for an existing provider.
                    channel: owner
                        .services
                        .clone()
                        .unwrap_or_else(|| ServicePool::new(Default::default())),
                    state: Mutex::default(),
                })
            })
            .clone();
        let id = tree.create(parent)?;
        Ok(Self {
            #[cfg(feature = "ctx")]
            activation: None,
            tree,
            id,
            request,
            view,
        })
    }

    pub fn child(&self) -> Result<Self, CallError> {
        Ok(Self {
            #[cfg(feature = "ctx")]
            activation: self.activation.clone(),
            tree: self.tree.clone(),
            id: self.tree.create(Some(self.id))?,
            request: self.request,
            view: self.view,
        })
    }

    pub fn status(&self) -> TaskScopeStatus {
        let state = self.tree.state.lock().expect("task scopes");
        let g = &state.groups[&self.id];
        TaskScopeStatus {
            closed: g.closed,
            cancelled: g.signal.cancelled(),
            outstanding: g.outstanding,
            peak_outstanding: g.peak,
        }
    }

    /// The provider's existing channel counters, including other groups.
    pub fn load(&self) -> Load {
        self.tree.channel.load()
    }

    fn close(&self, cancel: bool, detach: bool) {
        self.close_if(cancel, detach, |_| true);
    }

    fn close_if(&self, cancel: bool, detach: bool, claim: impl FnOnce(&Group) -> bool) -> bool {
        let mut wakes = WakeBatch::default();
        let notify = {
            let mut state = self.tree.state.lock().expect("task scopes");
            let g = state.groups.get_mut(&self.id).expect("live scope");
            if !claim(g) {
                return false;
            }
            let cancel = cancel && (!detach || g.outstanding != 0 || !g.children.is_empty());
            g.detached |= detach;
            let notify = state.seal(self.id, cancel, &mut wakes);
            if detach {
                state.reclaim(self.id);
            }
            notify
        };
        if notify && let Some(pool) = self.tree.pool.upgrade() {
            pool.notify_cancellation(None);
        }
        true
    }

    /// Stop accepting new work in this subtree. Running blocking code must
    /// observe its cancellation signal. No capacity is returned prematurely.
    pub fn cancel(&self) {
        self.close(true, false);
    }

    /// Seal the subtree and wait for every member to actually leave.
    pub async fn join(&self) {
        self.close(false, false);
        let mut join = Joiner {
            tree: &self.tree,
            id: self.id,
            key: None,
        };
        poll_fn(|cx| {
            let waker = cx.waker().clone();
            let mut state = self.tree.state.lock().expect("task scopes");
            if state.groups[&self.id].outstanding == 0 {
                return Poll::Ready(());
            }
            let key = *join
                .key
                .get_or_insert_with(|| state.next().expect("join registration limit"));
            let old = state
                .groups
                .get_mut(&self.id)
                .unwrap()
                .joins
                .insert(key, waker);
            drop(state);
            drop(old);
            Poll::Pending
        })
        .await
    }

    pub async fn cancel_and_wait(&self) {
        self.cancel();
        self.join().await
    }

    fn owner(&self) -> Result<Arc<TaskOwner>, CallError> {
        #[cfg(feature = "ctx")]
        if self
            .activation
            .as_ref()
            .is_some_and(|weak| weak.upgrade().is_none_or(|branch| !branch.active()))
        {
            return Err(ScheduleError::Cancelled.into());
        }
        let owner = self.tree.owner.upgrade().ok_or(CallError::Retired)?;
        if owner.is_cancelled() || self.request.signal.is_some_and(|s| s.cancelled()) {
            return Err(ScheduleError::Cancelled.into());
        }
        Ok(owner)
    }

    fn admit(&self, owner: &TaskOwner) -> Result<Option<Admission>, CallError> {
        if self.view.is_some() {
            return Ok(None);
        }
        let state = owner.state.upgrade().ok_or(CallError::Retired)?;
        state
            .lock()
            .expect("kernel state")
            .admit_task(owner)
            .map(Some)
    }

    /// Run a future on the caller's executor. The callback is constructed
    /// only after admission. Cancellation drops the future on its next poll.
    pub async fn run<F, R>(&self, task: impl FnOnce(TaskSignal) -> F) -> Result<R, CallError>
    where
        F: Future<Output = R>,
    {
        let member = self.tree.enter(self.id, false)?;
        let owner = self.owner()?;
        let channel = &self.tree.channel;
        let options = self.request.options.bounded(channel.policy.timeout);
        let signal = TaskSignal {
            signal: member.signal(),
            deadline: options.deadline,
        };
        let operation = async {
            let mut loan = None;
            let (permit, _admission) = loop {
                let permit = if let Some(used) = self.request.inline {
                    if !used.swap(true, Ordering::AcqRel) {
                        loan = Some(Loan(used));
                        None
                    } else {
                        // A second future must never wait for the calling service
                        // to return its own slot. It may take an independent slot.
                        if channel.policy.replication != Replication::Singleton {
                            return Err(ScheduleError::WouldDeadlock.into());
                        }
                        Some(channel.try_enter().map_err(|e| {
                            if e == ScheduleError::Busy {
                                ScheduleError::WouldDeadlock
                            } else {
                                e
                            }
                        })?)
                    }
                } else {
                    let scope = ChannelScope {
                        name: self.request.scope.unwrap_or(&owner.scope),
                        grant: None,
                    };
                    Some(
                        channel
                            .enter(scope, owner.id.component, options, None, || {
                                if member.signal.cancelled() {
                                    Err(ScheduleError::Cancelled.into())
                                } else {
                                    Ok(())
                                }
                            })
                            .await?,
                    )
                };
                // Like ServiceHandle::call_async_with, queue before charging
                // global and scope call quotas. Revalidate this activation on
                // handoff. A waiting future must not pin the old generation.
                match self.admit(&owner) {
                    Ok(admission) => break (permit, admission),
                    Err(error @ (CallError::ScopeCallLimit(_) | CallError::KernelCallLimit(_)))
                        if loan.is_none() =>
                    {
                        drop(permit);
                        Box::pin(channel.wait_shared(&owner.state, &owner.scope, error, || {
                            self.owner().map(|_| ())
                        }))
                        .await?;
                    }
                    Err(error) => return Err(error),
                }
            };
            if member.signal.cancelled() || self.request.signal.is_some_and(|s| s.cancelled()) {
                return Err(ScheduleError::Cancelled.into());
            }
            if options.expired() {
                return Err(ScheduleError::DeadlineExceeded.into());
            }
            let value = task(signal).await;
            drop(loan);
            #[cfg(feature = "joint-scheduling")]
            super::Permit::complete(permit);
            #[cfg(not(feature = "joint-scheduling"))]
            drop(permit);
            Ok(value)
        };
        let mut operation = std::pin::pin!(operation);
        owner
            .clock
            .until(
                options.deadline,
                poll_fn(|cx| {
                    if member.signal.cancelled() {
                        return Poll::Ready(Err(ScheduleError::Cancelled.into()));
                    }
                    let ready = operation.as_mut().poll(cx);
                    // Register only futures that actually suspend. watch()
                    // checks cancellation again under the same tree lock
                    // used to collect wake targets, closing the poll race.
                    if ready.is_pending() {
                        member.watch(cx.waker())?;
                    }
                    if member.signal.cancelled() {
                        Poll::Ready(Err(ScheduleError::Cancelled.into()))
                    } else {
                        ready
                    }
                }),
            )
            .await
    }

    /// Submit to the existing bounded blocking pool. One cancellation signal
    /// per group replaces per-job handles. No receipt allocation per member.
    pub fn spawn_blocking(
        &self,
        name: &str,
        bytes: usize,
        task: impl for<'job> FnOnce(TaskContext<'job>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        self.submit(name, bytes, task, self.view)
    }
    pub(super) fn submit(
        &self,
        name: &str,
        bytes: usize,
        task: impl for<'job> FnOnce(TaskContext<'job>) -> StartResult + Send + 'static,
        view: Option<&Arc<Generation>>,
    ) -> Result<(), CallError> {
        let member = self.tree.enter(self.id, true)?;
        let owner = self.owner()?;
        let admission = if view.is_some() {
            None
        } else {
            self.admit(&owner)?
        };
        let view = view
            .or_else(|| admission.as_ref().map(Admission::generation))
            .expect("checked task owner");
        let mut req = self.request;
        req.options = req.options.with_payload_bytes(bytes);
        view.spawn_blocking(
            owner.id.component,
            name,
            req,
            Box::new(task),
            super::Tracking::Group(member),
        )?;
        Ok(())
    }
}

impl Drop for TaskScope<'_> {
    fn drop(&mut self) {
        self.close(true, true);
    }
}

#[cfg(feature = "ctx")]
impl TaskScope<'_> {
    pub(crate) fn effect_flag(&self) -> Arc<AtomicBool> {
        let mut state = self.tree.state.lock().expect("task scopes");
        let g = state.groups.get_mut(&self.id).expect("live scope");
        if g.closed {
            return Arc::new(AtomicBool::new(true));
        }
        g.effect
            .get_or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone()
    }

    // Exclude Tree::enter from the claim through sealing. If an admitted
    // one-shot already claimed the effect, leave its callback undisturbed.
    pub(crate) fn cancel_effect(&self) -> bool {
        self.close_if(true, false, |g| {
            g.effect
                .as_ref()
                .is_some_and(|flag| !flag.swap(true, Ordering::AcqRel))
        })
    }

    /// Wait on the kernel's shared clock or on cancellation. Sleeping is a
    /// pending group member, never a service call or an executor reservation.
    /// A missing deadline waits until the group is cancelled.
    pub async fn wait_until(&self, due: Option<Instant>) -> Result<(), CallError> {
        let member = self.tree.enter(self.id, false)?;
        let owner = self.owner()?;
        let deadline = match (due, self.request.options.deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // A sibling's wake can repoll every pending wait in a fan-out.
        // Only cancellation or member drop removes the registered waker.
        let mut registered: Option<Waker> = None;
        let waiting = poll_fn(|cx| -> Poll<Result<(), CallError>> {
            if member.signal.cancelled() {
                return Poll::Ready(Err(ScheduleError::Cancelled.into()));
            }
            if registered.as_ref().is_none_or(|w| !w.will_wake(cx.waker())) {
                member.watch(cx.waker())?;
                registered = Some(cx.waker().clone());
            }
            Poll::Pending
        });
        // This guard is visible to the enclosing service poll only while
        // a finite wait is pending. A caller deadline alone does not count.
        let _clock = self.request.inline.zip(due).map(|(slot, due)| {
            slot.clock_waits.fetch_add(1, Ordering::Relaxed);
            // Never restore a hint after overlap or a losing select branch.
            // The count remains available for the ordinary completed-wave policy.
            let micros = due.saturating_duration_since(Instant::now()).as_micros();
            if deadline != Some(due)
                || micros == 0
                || slot
                    .clock_micros
                    .compare_exchange(
                        0,
                        u32::try_from(micros).unwrap_or(u32::MAX),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_err()
            {
                slot.clock_micros.store(u32::MAX, Ordering::Relaxed);
            }
            ClockWait(slot)
        });
        let result = owner.clock.until(deadline, waiting).await;
        if member.signal.cancelled() {
            return Err(ScheduleError::Cancelled.into());
        }
        match result {
            Err(CallError::Scheduling(ScheduleError::DeadlineExceeded))
                if due.is_some() && !self.request.options.expired() =>
            {
                Ok(())
            }
            other => other,
        }
    }
}

#[cfg(test)]
#[test]
fn overlapping_waits_keep_separate_tickets_and_wake_in_order() {
    use std::task::Wake;

    struct Note(Id, Arc<Mutex<Vec<Id>>>);
    impl Wake for Note {
        fn wake(self: Arc<Self>) {
            self.1.lock().unwrap().push(self.0);
        }
    }

    let called = Arc::new(Mutex::new(Vec::new()));
    let note = |i| Waker::from(Arc::new(Note(i, called.clone())));
    let mut polls = Registrations::default();
    let mut wakes = WakeBatch::default();
    assert!(polls.insert(3, note(30)).is_none());
    assert!(polls.remove(1).is_none());
    assert!(polls.insert(1, note(1)).is_none());
    assert!(polls.insert(2, note(2)).is_none());
    assert!(polls.insert(3, note(3)).is_some());
    assert!(polls.remove(2).is_some());
    polls.drain_into(&mut wakes);
    polls.drain_into(&mut wakes);
    assert!(called.lock().unwrap().is_empty());
    drop(wakes);
    assert_eq!(*called.lock().unwrap(), [1, 3]);
}

#[cfg(all(test, feature = "ctx"))]
#[test]
fn a_repolled_wait_moves_cancellation_to_the_latest_waker() {
    use crate::{KernelBuilder, Manifest};
    use std::task::{Context, Wake};
    use std::time::Duration;

    #[derive(Default)]
    struct Notify(AtomicBool);
    impl Wake for Notify {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let mut builder = KernelBuilder::with_service_channels();
    builder
        .register(Manifest::new("p"), move |ctx| {
            let scope = ctx.task_scope().expect("create test scope");
            tx.send(scope).expect("test receiver is still live");
            Ok(())
        })
        .unwrap();
    let kernel = builder.build();
    kernel
        .commit(kernel.prepare("app", &["p"]).unwrap())
        .unwrap();
    let root = rx.try_recv().unwrap();
    for due in [None, Some(Instant::now() + Duration::from_secs(60))] {
        let scope = root.child().unwrap();
        let old = Arc::<Notify>::default();
        let new = Arc::<Notify>::default();
        let first = Waker::from(old.clone());
        let last = Waker::from(new.clone());
        let mut wait = std::pin::pin!(scope.wait_until(due));
        for waker in [&first, &first, &last, &last] {
            assert!(
                wait.as_mut()
                    .poll(&mut Context::from_waker(waker))
                    .is_pending()
            );
        }
        scope.cancel();
        assert!(!old.0.load(Ordering::Relaxed));
        assert!(new.0.load(Ordering::Relaxed));
        assert_eq!(
            wait.as_mut().poll(&mut Context::from_waker(&last)),
            Poll::Ready(Err(CallError::Scheduling(ScheduleError::Cancelled)))
        );
        assert_eq!(scope.status().outstanding, 0);
    }
}

#[cfg(all(test, feature = "ctx"))]
#[test]
fn only_live_finite_waits_count_toward_the_current_call() {
    use crate::{KernelBuilder, Manifest, Service, ServiceId};
    use std::task::{Context, Waker};
    use std::time::Duration;

    struct Port;
    impl Service for Port {
        const ID: ServiceId = ServiceId {
            name: "test.clock",
            major: 1,
        };
        type Api = ();
    }
    let mut builder = KernelBuilder::with_service_channels();
    builder
        .register(Manifest::new("p").provides::<Port>(0), |ctx| {
            ctx.publish::<Port>(Box::new(()))
        })
        .unwrap();
    let kernel = builder.build();
    kernel
        .commit(kernel.prepare("app", &["p"]).unwrap())
        .unwrap();
    kernel
        .service::<Port>("app")
        .unwrap()
        .call(|_, ctx| {
            let ctx = ctx.with_timeout(Duration::from_secs(60));
            let scope = ctx.task_scope().unwrap();
            let count = || {
                scope
                    .request
                    .inline
                    .unwrap()
                    .clock_waits
                    .load(Ordering::Relaxed)
            };
            let hint = || {
                scope
                    .request
                    .inline
                    .unwrap()
                    .clock_micros
                    .load(Ordering::Relaxed)
            };
            let mut cx = Context::from_waker(Waker::noop());
            let mut watch = Box::pin(scope.wait_until(None));
            assert!(watch.as_mut().poll(&mut cx).is_pending());
            assert_eq!(count(), 0);
            assert_eq!(hint(), 0);
            let due = Some(Instant::now() + Duration::from_secs(30));
            let mut a = Box::pin(scope.wait_until(due));
            let mut b = Box::pin(scope.wait_until(due));
            assert!(a.as_mut().poll(&mut cx).is_pending());
            assert!(a.as_mut().poll(&mut cx).is_pending());
            assert!((1..u32::MAX).contains(&hint()));
            assert!(b.as_mut().poll(&mut cx).is_pending());
            assert_eq!(hint(), u32::MAX);
            assert_eq!(count(), 2);
            drop(a);
            assert_eq!(count(), 1);
            drop(b);
            assert_eq!(count(), 0);
            assert_eq!(hint(), u32::MAX);
        })
        .unwrap();
}
