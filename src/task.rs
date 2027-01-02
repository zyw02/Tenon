use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::task::{Poll, Waker};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::message::WakeBatch;
use crate::quota::{Permit, Quota};
use crate::resource::Resources;
use crate::runtime::{Admission, State, run_component, wake_retirement_waiters};
use crate::service::ServiceAccess;
use crate::{
    CallContext, CallError, Manifest, Plan, ServiceFuture, StartResult, TaskFailure, TaskInfo,
};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct InstanceId {
    pub(crate) component: &'static str,
    pub(crate) revision: u64,
    preparation: u64,
}

pub(crate) struct TaskOwner {
    #[cfg(feature = "scheduling")]
    pub(crate) scopes: OnceLock<Arc<crate::scheduling::scope::Tree>>,
    #[cfg(feature = "scheduling")]
    pub(crate) clock: crate::scheduling::Clock,
    #[cfg(feature = "scheduling")]
    pub(crate) services: Option<Arc<crate::scheduling::ServicePool>>,
    pub(crate) context: crate::Context,
    pub(crate) id: InstanceId,
    pub(crate) manifest: Arc<Manifest>,
    cancelled: AtomicBool,
    pub(crate) state: Weak<Mutex<State>>,
    pub(crate) scope: Arc<str>,
}

impl TaskOwner {
    pub(crate) fn new(
        manifest: Arc<Manifest>,
        revision: u64,
        preparation: u64,
        state: Weak<Mutex<State>>,
        scope: Arc<str>,
        #[cfg(feature = "scheduling")] clock: crate::scheduling::Clock,
        #[cfg(feature = "scheduling")] waits: &OnceLock<crate::scheduling::WaitGraph>,
    ) -> Self {
        let context = crate::Context::new(scope.clone(), manifest.id, revision);
        Self {
            #[cfg(feature = "scheduling")]
            scopes: OnceLock::new(),
            #[cfg(feature = "scheduling")]
            services: manifest
                .schedule
                .map(|policy| crate::scheduling::ServicePool::for_owner(policy, &context, waits)),
            #[cfg(feature = "scheduling")]
            clock,
            context,
            id: InstanceId {
                component: manifest.id,
                revision,
                preparation,
            },
            manifest,
            cancelled: AtomicBool::new(false),
            state,
            scope,
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

pub(crate) struct TaskPool {
    #[cfg(feature = "scheduling")]
    pub(crate) blocking: Option<Weak<crate::scheduling::BlockingPool>>,
    state: Mutex<TaskState>,
    changed: Condvar,
    limit: usize,
    kernel_quota: Option<Arc<Quota>>,
    async_executor: Option<Arc<AsyncTaskExecutor>>,
}

pub(crate) type AsyncTaskExecutor = dyn Fn(ServiceFuture<'static, ()>) + Send + Sync;
pub(crate) type AsyncTask =
    Box<dyn for<'scope> FnOnce(TaskContext<'scope>) -> ServiceFuture<'scope, StartResult> + Send>;

// Leave one byte each for length and discriminant. The name lives only
// as long as its task. Never truncate UTF-8 or retain a global name table.
const INLINE_NAME_BYTES: usize = std::mem::size_of::<String>() - 2;

#[derive(Clone)]
enum TaskName {
    Short {
        used: u8,
        bytes: [u8; INLINE_NAME_BYTES],
    },
    Long(Box<str>),
}

impl From<&str> for TaskName {
    fn from(name: &str) -> Self {
        if name.len() > INLINE_NAME_BYTES {
            return Self::Long(name.into());
        }
        let mut bytes = [0; INLINE_NAME_BYTES];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        Self::Short {
            used: name.len() as u8,
            bytes,
        }
    }
}

impl TaskName {
    fn into_info(self, id: u64, component: &'static str) -> TaskInfo {
        let name = match self {
            Self::Short { used, bytes } => {
                String::from_utf8(bytes[..used as usize].to_vec()).expect("complete UTF-8 name")
            }
            Self::Long(name) => name.into_string(),
        };
        TaskInfo {
            id,
            component,
            name,
        }
    }
}

// The task id is the map key and the component belongs to the owner.
// Only materialize the public TaskInfo for inspection or a failure.
struct TaskEntry {
    owner: Arc<TaskOwner>,
    name: TaskName,
    waker: Option<Waker>,
}

impl TaskEntry {
    fn info(&self, id: u64) -> TaskInfo {
        self.name.clone().into_info(id, self.owner.id.component)
    }
}

#[test]
fn short_and_long_task_names_round_trip_without_splitting_unicode() {
    assert!(size_of::<TaskName>() <= size_of::<String>());
    let edge = "x".repeat(INLINE_NAME_BYTES - "名".len()) + "名";
    for input in [
        "",
        "a\0b",
        "读取",
        &edge,
        &format!("{edge}a"),
        &"🔧".repeat(80),
    ] {
        let name = TaskName::from(input);
        assert_eq!(
            matches!(name, TaskName::Short { .. }),
            input.len() <= INLINE_NAME_BYTES
        );
        let copy = name.clone().into_info(41, "reader");
        assert_eq!(copy, name.into_info(41, "reader"));
        assert_eq!(
            (copy.id, copy.component, copy.name.as_str()),
            (41, "reader", input)
        );
    }
}

#[derive(Default)]
struct TaskState {
    #[cfg(feature = "scheduling")]
    waiting: usize,
    next: u64,
    tasks: BTreeMap<u64, TaskEntry>,
    failures: VecDeque<(InstanceId, TaskFailure)>,
    omitted: BTreeMap<InstanceId, usize>,
}

impl TaskState {
    fn reserved(&self) -> usize {
        #[cfg(feature = "scheduling")]
        return self.tasks.len() - self.waiting;
        #[cfg(not(feature = "scheduling"))]
        self.tasks.len()
    }

    fn has_tasks(&self, owners: &BTreeSet<InstanceId>) -> bool {
        self.tasks
            .values()
            .any(|entry| owners.contains(&entry.owner.id))
    }
}

impl TaskPool {
    pub(crate) fn new(
        limit: usize,
        kernel_quota: Option<Arc<Quota>>,
        async_executor: Option<Arc<AsyncTaskExecutor>>,
        #[cfg(feature = "scheduling")] blocking: Option<Weak<crate::scheduling::BlockingPool>>,
    ) -> Self {
        Self {
            #[cfg(feature = "scheduling")]
            blocking,
            state: Mutex::new(TaskState::default()),
            changed: Condvar::new(),
            limit,
            kernel_quota,
            async_executor,
        }
    }

    pub(crate) fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().expect("task pool");
        (state.reserved(), state.tasks.len() - state.reserved())
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn notify_cancellation(&self, single: Option<&crate::scheduling::Signal>) {
        let mut wakes = WakeBatch::default();
        {
            let mut state = self.state.lock().expect("task pool");
            if let Some(id) = single.and_then(crate::scheduling::Signal::task_id)
                && let Some(waker) = state.tasks.get_mut(&id).and_then(|t| t.waker.take())
            {
                wakes.push(waker);
            }
            self.changed.notify_all();
        }
        if let Some(pool) = self.blocking.as_ref().and_then(Weak::upgrade) {
            if let Some(signal) = single {
                pool.cancel_one(signal);
            } else {
                Waker::from(pool).wake();
            }
        }
    }

    pub(crate) fn add(
        self: &Arc<Self>,
        owner: &Arc<TaskOwner>,
        name: &str,
        critical: bool,
    ) -> Result<TaskTicket, CallError> {
        self.record(owner, name, critical, false)
    }

    /// Waiting jobs participate in retirement but do not consume execution permits.
    pub(crate) fn record(
        self: &Arc<Self>,
        owner: &Arc<TaskOwner>,
        name: &str,
        critical: bool,
        waiting: bool,
    ) -> Result<TaskTicket, CallError> {
        let mut state = self.state.lock().expect("task pool");
        if owner.cancelled.load(Ordering::Relaxed) {
            return Err(CallError::Withdrawn(owner.id.component));
        }
        if !waiting && state.reserved() == self.limit {
            return Err(CallError::TaskLimit(self.limit));
        }
        let id = state
            .next
            .checked_add(1)
            .ok_or_else(|| CallError::TaskStart("task identifiers exhausted".into()))?;
        let kernel_permit = self
            .kernel_quota
            .as_ref()
            .filter(|_| !waiting)
            .map(|quota| quota.acquire(CallError::KernelTaskLimit))
            .transpose()?;
        #[cfg(feature = "scheduling")]
        if waiting {
            state.waiting += 1;
        }
        state.next = id;
        state.tasks.insert(
            id,
            TaskEntry {
                owner: owner.clone(),
                name: name.into(),
                waker: None,
            },
        );
        Ok(TaskTicket {
            #[cfg(feature = "scheduling")]
            flow_scope: None,
            #[cfg(feature = "scheduling")]
            pooled: waiting,
            #[cfg(feature = "scheduling")]
            signal: None,
            #[cfg(feature = "scheduling")]
            waiting,
            #[cfg(feature = "scheduling")]
            options: Default::default(),
            id,
            pool: self.clone(),
            owner: owner.clone(),
            critical,
            failure: None,
            kernel_permit,
        })
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn has_async_queue(&self) -> bool {
        self.async_executor.is_some()
            && self
                .blocking
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|p| p.async_enabled())
    }

    pub(crate) fn require_async_executor(&self) -> Result<(), CallError> {
        self.async_executor
            .as_ref()
            .map(|_| ())
            .ok_or(CallError::AsyncTaskExecutorUnavailable)
    }

    pub(crate) fn cancel<'a>(
        &self,
        owners: impl IntoIterator<Item = &'a TaskOwner>,
        wakes: &mut WakeBatch,
    ) {
        let mut state = self.state.lock().expect("task pool");
        #[cfg(feature = "scheduling")]
        if state.waiting != 0
            && let Some(queue) = self.blocking.as_ref().and_then(Weak::upgrade)
        {
            // Run capture destructors only after the kernel lock has been released.
            wakes.push(Waker::from(queue));
        }
        for owner in owners {
            owner.cancelled.store(true, Ordering::Release);
            #[cfg(feature = "scheduling")]
            if let Some(tree) = owner.scopes.get() {
                tree.withdraw(wakes);
            }
            #[cfg(feature = "scheduling")]
            if let Some(pool) = &owner.services {
                pool.recheck(wakes);
            }
        }
        for entry in state
            .tasks
            .values_mut()
            .filter(|entry| entry.owner.is_cancelled())
        {
            if let Some(waker) = entry.waker.take() {
                wakes.push(waker);
            }
        }
        self.changed.notify_all();
    }

    pub(crate) fn wait_for_idle(&self, owners: &BTreeSet<InstanceId>, budget: Duration) -> bool {
        let state = self.state.lock().expect("task pool");
        let (state, _) = self
            .changed
            .wait_timeout_while(state, budget, |state| state.has_tasks(owners))
            .expect("task pool");
        !state.has_tasks(owners)
    }

    pub(crate) fn is_idle(&self, owners: &BTreeSet<InstanceId>) -> bool {
        !self.state.lock().expect("task pool").has_tasks(owners)
    }

    pub(crate) fn pending(&self, owners: &BTreeSet<InstanceId>) -> Vec<TaskInfo> {
        self.state
            .lock()
            .expect("task pool")
            .tasks
            .iter()
            .filter(|(_, entry)| owners.contains(&entry.owner.id))
            .map(|(&id, entry)| entry.info(id))
            .collect()
    }

    pub(crate) fn take_failures(&self, owners: &BTreeSet<InstanceId>) -> (Vec<TaskFailure>, usize) {
        let mut state = self.state.lock().expect("task pool");
        let mut failures = Vec::new();
        for _ in 0..state.failures.len() {
            let (owner, failure) = state.failures.pop_front().expect("recorded task failure");
            if owners.contains(&owner) {
                failures.push(failure);
            } else {
                state.failures.push_back((owner, failure));
            }
        }
        let omitted = owners
            .iter()
            .filter_map(|owner| state.omitted.remove(owner))
            .fold(0usize, usize::saturating_add);
        (failures, omitted)
    }
}

pub(crate) type Task = Box<dyn for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send>;

/// Private tasks reserve capacity during startup and wait for publication.
#[derive(Default)]
pub(crate) struct PendingTasks {
    queued: Vec<(Task, TaskTicket)>,
    async_queued: Vec<(AsyncTask, TaskTicket)>,
    async_ready: Vec<TaskLease<AsyncTask>>,
    published: Arc<OnceLock<bool>>,
    workers: Vec<JoinHandle<()>>,
}

impl PendingTasks {
    pub(crate) fn add(
        &mut self,
        pool: &Arc<TaskPool>,
        owner: &Arc<TaskOwner>,
        name: &str,
        critical: bool,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        let ticket = pool.add(owner, name, critical)?;
        self.queued.push((Box::new(task), ticket));
        Ok(())
    }

    pub(crate) fn add_async(
        &mut self,
        pool: &Arc<TaskPool>,
        owner: &Arc<TaskOwner>,
        name: &str,
        critical: bool,
        task: AsyncTask,
    ) -> Result<(), CallError> {
        pool.require_async_executor()?;
        let ticket = pool.add(owner, name, critical)?;
        self.async_queued.push((task, ticket));
        Ok(())
    }

    pub(crate) fn park(
        &mut self,
        resources: &Resources,
        plan: &Plan,
    ) -> Result<(), (&'static str, CallError)> {
        for (task, ticket) in std::mem::take(&mut self.async_queued) {
            self.async_ready.push(TaskLease {
                task,
                resources: resources.pin(plan, ticket.owner.id.component),
                ticket,
            });
        }
        for (task, ticket) in std::mem::take(&mut self.queued) {
            let id = ticket.owner.id.component;
            let lease = TaskLease {
                task,
                resources: resources.pin(plan, id),
                ticket,
            };
            let published = self.published.clone();
            let worker = std::thread::Builder::new()
                .spawn(move || {
                    if *published.wait() && !lease.ticket.owner.is_cancelled() {
                        lease.run();
                    }
                })
                .map_err(|error| (id, CallError::TaskStart(error.to_string())))?;
            self.workers.push(worker);
        }
        Ok(())
    }

    pub(crate) fn activate(&mut self) {
        self.published.set(true).expect("private task decision");
        self.workers.clear();
        for lease in self.async_ready.drain(..) {
            lease.ticket.dispatch_async(lease.resources, lease.task);
        }
    }
}

impl Drop for PendingTasks {
    fn drop(&mut self) {
        if !self.workers.is_empty() {
            self.published.set(false).expect("private task decision");
            for worker in self.workers.drain(..) {
                let _ = worker.join();
            }
        }
    }
}

pub(crate) struct TaskTicket {
    #[cfg(feature = "scheduling")]
    pub(crate) flow_scope: Option<Arc<str>>,
    #[cfg(feature = "scheduling")]
    pooled: bool,
    #[cfg(feature = "scheduling")]
    pub(crate) signal: Option<Arc<crate::scheduling::Signal>>,
    #[cfg(feature = "scheduling")]
    waiting: bool,
    #[cfg(feature = "scheduling")]
    pub(crate) options: crate::CallOptions,
    id: u64,
    pool: Arc<TaskPool>,
    owner: Arc<TaskOwner>,
    critical: bool,
    failure: Option<String>,
    kernel_permit: Option<Permit>,
}

impl TaskTicket {
    /// The provider owns execution even when fairness follows a caller.
    #[cfg(feature = "scheduling")]
    pub(crate) fn provider(&self) -> (Arc<str>, &'static str) {
        (self.owner.scope.clone(), self.owner.id.component)
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn track(&mut self) -> crate::TaskReceipt {
        let (receipt, signal) = crate::TaskReceipt::new(&self.pool, self.options.deadline, self.id);
        self.signal = Some(signal);
        receipt
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn try_activate(&mut self) -> bool {
        let mut state = self.pool.state.lock().expect("task pool");
        debug_assert!(self.waiting);
        if self.cancelled() || state.reserved() >= self.pool.limit || self.options.expired() {
            return false;
        }
        if let Some(quota) = &self.pool.kernel_quota {
            let Ok(permit) = quota.acquire(CallError::KernelTaskLimit) else {
                return false;
            };
            self.kernel_permit = Some(permit);
        }
        state.waiting -= 1;
        self.waiting = false;
        true
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn cancelled(&self) -> bool {
        self.owner.is_cancelled() || self.signal.as_ref().is_some_and(|s| s.cancelled())
    }

    fn context(&self) -> TaskContext<'_> {
        TaskContext {
            #[cfg(feature = "scheduling")]
            flow_scope: self.flow_scope.as_deref(),
            #[cfg(feature = "scheduling")]
            signal: self.signal.as_deref(),
            #[cfg(feature = "scheduling")]
            options: self.options,
            pool: &self.pool,
            owner: &self.owner,
        }
    }

    fn report_critical_failure(&self, wakes: &mut WakeBatch) -> Option<crate::runtime::Recovery> {
        if self.critical
            && let Some(reason) = &self.failure
            && let Some(state) = self.owner.state.upgrade()
        {
            let task = self.pool.state.lock().expect("task pool").tasks[&self.id].info(self.id);
            return state
                .lock()
                .expect("kernel state")
                .report_critical_task_failure(
                    &self.owner.scope,
                    &self.owner,
                    TaskFailure {
                        task,
                        reason: reason.clone(),
                    },
                    wakes,
                );
        }
        None
    }

    fn register_poll(&self, waker: &Waker) -> bool {
        let waker = waker.clone();
        let mut state = self.pool.state.lock().expect("task pool");
        if self.owner.is_cancelled() {
            return false;
        }
        #[cfg(feature = "scheduling")]
        if self
            .signal
            .as_ref()
            .is_some_and(|signal| signal.cancelled())
        {
            return false;
        }
        let previous = state
            .tasks
            .get_mut(&self.id)
            .expect("registered task")
            .waker
            .replace(waker);
        drop(state);
        drop(previous);
        true
    }

    pub(crate) fn spawn(
        self,
        resources: Resources,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        let lease = TaskLease {
            task,
            resources,
            ticket: self,
        };
        std::thread::Builder::new()
            .spawn(move || lease.run())
            .map_err(|error| CallError::TaskStart(error.to_string()))?;
        Ok(())
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn run_blocking(self, resources: Arc<Resources>, task: Task) {
        TaskLease {
            task,
            resources,
            ticket: self,
        }
        .run()
    }

    pub(crate) fn dispatch_async(self, resources: Resources, task: AsyncTask) {
        self.dispatch_pinned(resources, task, ());
    }

    pub(crate) fn dispatch_pinned<P: Send + 'static, G: Send + 'static>(
        self,
        resources: P,
        task: AsyncTask,
        guard: G,
    ) {
        let executor = self
            .pool
            .async_executor
            .clone()
            .expect("async task executor");
        let lease = AsyncTaskLease {
            task: Some(task),
            _resources: resources,
            completion: AsyncTaskCompletion {
                ticket: Some(self),
                finished: false,
            },
            _guard: guard,
        };
        let _ = run_component(|| {
            executor(Box::pin(lease.run()));
            Ok(())
        });
    }
}

struct TaskLease<F, P = Resources> {
    // Keep the task reservation and its dependencies through callback disposal,
    // including when thread creation fails or a private assembly is discarded.
    task: F,
    resources: P,
    ticket: TaskTicket,
}

impl<F: for<'scope> FnOnce(TaskContext<'scope>) -> StartResult, P> TaskLease<F, P> {
    fn run(self) {
        let Self {
            task,
            resources,
            mut ticket,
        } = self;
        let mut wakes = WakeBatch::default();
        ticket.failure = run_component(|| task(ticket.context())).err();
        let recovery = ticket.report_critical_failure(&mut wakes);
        drop(resources);
        drop(ticket);
        drop(wakes);
        if let Some(recovery) = recovery {
            recovery.run();
        }
    }
}

struct AsyncTaskLease<P, G> {
    task: Option<AsyncTask>,
    _resources: P,
    completion: AsyncTaskCompletion,
    // A receipt may wake a replacement. Signal it after captures, pins and
    // the execution ticket have all been disposed, even before first poll.
    _guard: G,
}

impl<P, G> AsyncTaskLease<P, G> {
    async fn run(mut self) {
        let ticket = self.completion.ticket.as_ref().expect("dispatched task");
        let mut callback = None;
        let work = poll_fn(|cx| {
            let step = run_component(|| {
                if !ticket.register_poll(cx.waker()) {
                    return Ok(Poll::Ready(()));
                }
                let future = callback.get_or_insert_with(|| {
                    self.task.take().expect("unstarted task")(ticket.context())
                });
                match future.as_mut().poll(cx) {
                    Poll::Pending => Ok(Poll::Pending),
                    Poll::Ready(result) => result.map(Poll::Ready),
                }
            });
            match step {
                Ok(Poll::Pending) => Poll::Pending,
                Ok(Poll::Ready(())) => Poll::Ready(Ok(())),
                Err(reason) => Poll::Ready(Err(reason)),
            }
        });
        #[cfg(feature = "scheduling")]
        let outcome = if ticket.options.deadline.is_some() {
            let mut result = Ok(());
            let timed: Result<(), crate::ScheduleError> = ticket
                .owner
                .clock
                .until(
                    ticket.options.deadline,
                    std::pin::pin!(async {
                        result = work.await;
                        Ok(())
                    }),
                )
                .await;
            timed.map_err(|e| e.to_string()).and(result)
        } else {
            work.await
        };
        #[cfg(not(feature = "scheduling"))]
        let outcome = work.await;
        let disposal = run_component(|| {
            drop(callback);
            drop(self.task.take());
            Ok(())
        });
        self.completion.finished = true;
        self.completion
            .ticket
            .as_mut()
            .expect("dispatched task")
            .failure = outcome.and(disposal).err();
    }
}

struct AsyncTaskCompletion {
    ticket: Option<TaskTicket>,
    finished: bool,
}

impl Drop for AsyncTaskCompletion {
    fn drop(&mut self) {
        let mut wakes = WakeBatch::default();
        let mut ticket = self.ticket.take().expect("dispatched task");
        if !self.finished && !ticket.owner.is_cancelled() {
            ticket.failure = Some("executor dropped the task before completion".into());
        }
        let recovery = ticket.report_critical_failure(&mut wakes);
        drop(ticket);
        drop(wakes);
        if let Some(recovery) = recovery {
            recovery.run();
        }
    }
}

impl Drop for TaskTicket {
    fn drop(&mut self) {
        let mut state = self.pool.state.lock().expect("task pool");
        let TaskEntry { owner, name, waker } =
            state.tasks.remove(&self.id).expect("registered task");
        #[cfg(feature = "scheduling")]
        if self.waiting {
            state.waiting -= 1;
        }
        if let Some(reason) = self.failure.take() {
            if state.failures.len() == self.pool.limit
                && let Some((discarded, _)) = state.failures.pop_front()
            {
                let omitted = state.omitted.entry(discarded).or_default();
                *omitted = omitted.saturating_add(1);
            }
            let task = name.into_info(self.id, owner.id.component);
            state
                .failures
                .push_back((owner.id, TaskFailure { task, reason }));
        }
        drop(self.kernel_permit.take());
        self.pool.changed.notify_all();
        drop(state);
        #[cfg(feature = "scheduling")]
        if !self.pooled
            && let Some(pool) = self.pool.blocking.as_ref().and_then(Weak::upgrade)
        {
            pool.capacity_available();
        }
        let _ = run_component(|| {
            drop(waker);
            Ok(())
        });
        if owner.is_cancelled() {
            wake_retirement_waiters(&owner.state, &owner.scope, &self.pool);
        }
    }
}

/// A managed task's cancellation signal and access to its component's declared services.
pub struct TaskContext<'a> {
    #[cfg(feature = "scheduling")]
    pub(crate) flow_scope: Option<&'a str>,
    #[cfg(feature = "scheduling")]
    pub(crate) signal: Option<&'a crate::scheduling::Signal>,
    #[cfg(feature = "scheduling")]
    pub(crate) options: crate::CallOptions,
    pub(crate) pool: &'a Arc<TaskPool>,
    pub(crate) owner: &'a Arc<TaskOwner>,
}

/// The original name for the cancellation interface of a managed task.
pub type TaskCancellation<'a> = TaskContext<'a>;

impl TaskContext<'_> {
    pub fn is_cancelled(&self) -> bool {
        #[cfg(feature = "scheduling")]
        if self.options.expired() || self.signal.is_some_and(|s| s.cancelled()) {
            return true;
        }
        self.owner.is_cancelled()
    }

    /// Return whether cancellation was requested before the waiting budget expired.
    pub fn wait(&self, budget: Duration) -> bool {
        #[cfg(feature = "scheduling")]
        let budget = self.options.deadline.map_or(budget, |d| {
            budget.min(d.saturating_duration_since(std::time::Instant::now()))
        });
        let state = self.pool.state.lock().expect("task pool");
        let (_state, _) = self
            .pool
            .changed
            .wait_timeout_while(state, budget, |_| !self.is_cancelled())
            .expect("task pool");
        self.is_cancelled()
    }

    /// Run work with the owner's declared dependencies in its current assembly.
    /// Each operation consumes one top-level call slot. Once admitted, its
    /// borrowed service view stays valid until the callback returns, with the
    /// same provider withdrawal checks as other calls.
    ///
    /// ```compile_fail
    /// use kernel::{CallContext, TaskContext};
    /// fn retain_context(task: &TaskContext<'_>) -> CallContext<'static> {
    ///     task.with_services(|services| services).unwrap()
    /// }
    /// ```
    pub fn with_services<R>(
        &self,
        run: impl for<'call> FnOnce(CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        let operation = self.admit()?;
        Ok(run(self.services(&operation)))
    }

    /// Await a task's declared service operation on its chosen executor.
    /// The first poll requests admission. The service view and call permits
    /// are held until the callback completes or its future finishes dropping.
    ///
    /// ```compile_fail
    /// use kernel::{CallContext, TaskContext};
    /// async fn retain_context(task: &TaskContext<'_>) -> CallContext<'static> {
    ///     task.with_services_async(|services| Box::pin(async move { services }))
    ///         .await
    ///         .unwrap()
    /// }
    /// ```
    pub async fn with_services_async<R>(
        &self,
        run: impl for<'call> FnOnce(CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<R, CallError> {
        let operation = self.admit()?;
        Ok(run(self.services(&operation)).await)
    }

    fn admit(&self) -> Result<Admission, CallError> {
        #[cfg(feature = "scheduling")]
        if self.signal.is_some_and(|s| s.cancelled()) {
            return Err(crate::ScheduleError::Cancelled.into());
        }
        #[cfg(feature = "scheduling")]
        if self.options.expired() {
            return Err(crate::ScheduleError::DeadlineExceeded.into());
        }
        let state = self.owner.state.upgrade().ok_or(CallError::Retired)?;
        state.lock().expect("kernel state").admit_task(self.owner)
    }

    fn services<'call>(&'call self, operation: &'call Admission) -> CallContext<'call> {
        let generation = operation.generation();
        CallContext {
            #[cfg(feature = "ctx")]
            local: Default::default(),
            #[cfg(feature = "scheduling")]
            request: crate::scheduling::Request {
                scope: Some(self.flow_scope.unwrap_or(&self.owner.scope)),
                options: self.options,
                slot: 0,
                inline: None,
                callers: None,
                #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
                envelope: None,
                signal: self.signal,
            },
            origin: &self.owner.context,
            owner: &self.owner.manifest,
            bindings: &generation.bindings,
            access: ServiceAccess::Committed(generation),
            invocation: None,
        }
    }
}
