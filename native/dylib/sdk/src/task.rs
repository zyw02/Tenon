//! A lifetime-bound view of the kernel's existing task tree. No executor,
//! counter, semaphore, quota or job queue is created inside a plugin.
use crate::{Call, Ctx, Result, ServiceFuture, Setup, StartResult, scope::Action, services::View};
use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TaskScopeStatus {
    pub closed: bool,
    pub cancelled: bool,
    pub outstanding: usize,
    pub peak_outstanding: usize,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Load {
    pub ready_replicas: usize,
    pub draining_replicas: usize,
    pub running: usize,
    pub queued: usize,
    pub queued_bytes: usize,
    pub backpressured: usize,
    pub peak_backpressured: usize,
    /// Top-level calls parked on a scope or host quota, without a service permit.
    pub waiting_for_quota: usize,
    pub concurrency_limit: usize,
    pub peak_running: usize,
    pub peak_queued: usize,
    pub peak_queued_bytes: usize,
    pub admitted: u64,
    pub rejected: u64,
    pub cancelled: u64,
    pub expired: u64,
}
#[doc(hidden)]
pub trait Signal: Send + Sync {
    fn cancelled(&self) -> bool;
    fn deadline(&self) -> Option<Instant>;
}
#[derive(Clone)]
pub struct TaskSignal(#[doc(hidden)] pub Arc<dyn Signal>);
impl TaskSignal {
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled()
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.0.deadline()
    }
}
#[doc(hidden)]
pub trait Blocking: Sync {
    fn cancelled(&self) -> bool;
    fn wait(&self, budget: Duration) -> bool;
}
pub struct TaskContext<'a>(#[doc(hidden)] pub &'a dyn Blocking);
impl TaskContext<'_> {
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled()
    }
    pub fn wait(&self, budget: Duration) -> bool {
        self.0.wait(budget)
    }
}
pub type Job<'a> = Box<dyn FnOnce(TaskSignal) -> ServiceFuture<'a, ()> + Send + 'a>;
pub type BlockingJob = Box<dyn for<'a> FnOnce(TaskContext<'a>) -> StartResult + Send>;
pub trait Group: Send + Sync {
    fn child(&self) -> Result<Box<dyn Group + '_>>;
    fn load(&self) -> Load;
    fn status(&self) -> TaskScopeStatus;
    fn cancel(&self);
    fn join(&self) -> ServiceFuture<'_, ()>;
    fn run<'a>(&'a self, job: Job<'a>) -> ServiceFuture<'a, StartResult>;
    fn wait(&self, due: Option<Instant>) -> ServiceFuture<'_, StartResult>;
    fn blocking(&self, name: &str, bytes: usize, job: BlockingJob) -> StartResult;
}
#[derive(Default)]
pub struct Binding {
    group: OnceLock<Box<dyn Group>>,
    cancelled: AtomicBool,
}
impl Binding {
    pub fn attach(&self, group: impl Group + 'static) -> StartResult {
        self.group
            .set(Box::new(group))
            .map_err(|_| "duplicate task scope")?;
        if self.cancelled.load(Ordering::Acquire) {
            self.group.get().expect("bound").cancel();
        }
        Ok(())
    }
}
enum Backing<'a> {
    Setup(Arc<Binding>),
    Call(Box<dyn Group + 'a>),
}
#[must_use = "dropping a task scope cancels its members"]
pub struct TaskScope<'a>(Backing<'a>);
impl TaskScope<'_> {
    fn group(&self) -> Result<&dyn Group> {
        match &self.0 {
            Backing::Setup(slot) => slot
                .group
                .get()
                .map(Box::as_ref)
                .ok_or_else(|| "task scope awaits activation".into()),
            Backing::Call(group) => Ok(group.as_ref()),
        }
    }
    pub fn status(&self) -> TaskScopeStatus {
        if let Ok(task) = self.group() {
            return task.status();
        }
        let cancelled =
            matches!(&self.0,Backing::Setup(slot) if slot.cancelled.load(Ordering::Acquire));
        TaskScopeStatus {
            cancelled,
            closed: cancelled,
            ..Default::default()
        }
    }
    pub fn load(&self) -> Load {
        self.group().map_or_else(|_| Load::default(), Group::load)
    }
    pub fn child(&self) -> Result<TaskScope<'_>> {
        Ok(TaskScope(Backing::Call(self.group()?.child()?)))
    }
    pub fn cancel(&self) {
        if let Backing::Setup(slot) = &self.0 {
            slot.cancelled.store(true, Ordering::Release);
        }
        if let Ok(g) = self.group() {
            g.cancel();
        }
    }
    pub async fn join(&self) {
        match self.group() {
            Ok(g) => g.join().await,
            Err(_) => self.cancel(),
        }
    }
    pub async fn cancel_and_wait(&self) {
        self.cancel();
        self.join().await;
    }
    pub async fn run<F, R>(&self, task: impl FnOnce(TaskSignal) -> F + Send) -> Result<R>
    where
        F: Future<Output = R> + Send,
        R: Send,
    {
        // Leave the typed output in the caller. The host only drives polling.
        let mut value = None;
        let dest = &mut value;
        self.group()?
            .run(Box::new(move |signal| {
                Box::pin(async move { *dest = Some(task(signal).await) })
            }))
            .await?;
        value.ok_or_else(|| "task returned without an output".into())
    }
    pub async fn wait_until(&self, due: Option<Instant>) -> StartResult {
        self.group()?.wait(due).await
    }
    pub fn spawn_blocking(
        &self,
        name: &str,
        bytes: usize,
        task: impl for<'a> FnOnce(TaskContext<'a>) -> StartResult + Send + 'static,
    ) -> StartResult {
        self.group()?.blocking(name, bytes, Box::new(task))
    }
}
impl Ctx<'_, Setup> {
    pub fn task_scope(&self) -> Result<TaskScope<'static>> {
        let View::Setup(state, _) = &self.0 else {
            unreachable!()
        };
        let slot = Arc::new(Binding::default());
        state
            .tasks
            .lock()
            .expect("deferred task scopes")
            .push(Arc::downgrade(&slot));
        Ok(TaskScope(Backing::Setup(slot)))
    }
}
impl Setup {
    pub(crate) fn bind_tasks(&mut self) {
        for weak in self
            .tasks
            .get_mut()
            .expect("deferred task scopes")
            .drain(..)
        {
            if let Some(slot) = weak.upgrade() {
                self.batch.0.push_back((Vec::new(), Action::Tasks(slot)));
            }
        }
    }
}
impl Ctx<'_, Call> {
    pub fn task_scope(&self) -> Result<TaskScope<'_>> {
        if self.cancelled() {
            return Err("call cancelled or deadline exceeded".into());
        }
        Ok(TaskScope(Backing::Call(
            self.control()?.tasks(self.deadline())?,
        )))
    }
}
