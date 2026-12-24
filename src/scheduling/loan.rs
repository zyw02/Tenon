//! Lend an admitted service call to its owner thread. Only the active caller
//! holds the strong root. Neither the owner nor a worker can mint a permit.
use super::scope::{BranchTasks, Loan, TaskScope, TaskSignal};
use super::{CallOptions, DispatchSlot, Request, ScheduleError};
use crate::runtime::Generation;
use crate::{CallError, StartResult, TaskContext};
use std::{
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub(crate) struct Lending {
    options: CallOptions,
    // No task tree allocation until a worker actually requests one.
    root: OnceLock<Mutex<Option<Box<TaskScope<'static>>>>>,
    revoked: AtomicBool,
    slot: Option<DispatchSlot>,
}

pub(crate) fn lend(request: Request<'_>) -> (Lender<'_>, Weak<Lending>) {
    let loan = request
        .inline
        .and_then(|slot| (!slot.swap(true, Ordering::AcqRel)).then(|| Loan(slot)));
    let root = Arc::new(Lending {
        options: request.options,
        root: OnceLock::new(),
        revoked: AtomicBool::new(false),
        slot: loan
            .as_ref()
            .map(|_| DispatchSlot::continuation(request.inline)),
    });
    let key = Arc::downgrade(&root);
    (Lender(root, loan), key)
}

// A concurrent Weak::upgrade must never extend the actual admission. Revoke
// first, then unlink the tree and run cancellation wakers outside the lock.
pub(crate) struct Lender<'a>(Arc<Lending>, Option<Loan<'a>>);
impl Lender<'_> {
    pub(crate) fn slot(&self) -> Option<&DispatchSlot> {
        debug_assert_eq!(self.1.is_some(), self.0.slot.is_some());
        self.0.slot.as_ref()
    }
}
impl Drop for Lender<'_> {
    fn drop(&mut self) {
        self.0.revoked.store(true, Ordering::Release);
        if let Some(root) = self.0.root.get() {
            let closed = root.lock().expect("owner task tree").take();
            drop(closed);
        }
    }
}

/// The owner can only run work in its own admitted invocation. The lender
/// closes the tree before returning the borrowed slot to the caller.
#[doc(hidden)]
pub struct InvocationScope {
    tasks: TaskScope<'static>,
    validity: Weak<Lending>,
    generation: Weak<Generation>,
}
impl Lending {
    pub(crate) fn active(key: &Weak<Self>) -> Result<Arc<Self>, CallError> {
        key.upgrade()
            .filter(|v| !v.revoked.load(Ordering::Acquire))
            .ok_or(CallError::Retired)
    }
    pub(crate) fn create(
        self: &Arc<Self>,
        generation: &Arc<Generation>,
        component: &'static str,
        branch: Option<&Arc<BranchTasks>>,
        deadline: Option<Instant>,
    ) -> Result<InvocationScope, CallError> {
        let mut root = self
            .root
            .get_or_init(Mutex::default)
            .lock()
            .expect("owner task tree");
        if self.revoked.load(Ordering::Acquire) {
            return Err(CallError::Retired);
        }
        if root.is_none() {
            let (owner, pool) = generation.task_origin(component);
            let request = Request {
                options: self.options,
                ..Request::default()
            };
            *root = Some(Box::new(match branch {
                Some(tasks) => tasks.child(owner, pool, None, request)?,
                None => TaskScope::new(owner, pool, None, request, None)?,
            }));
        }
        let mut tasks = root.as_ref().expect("initialized").child()?;
        if let Some(at) = deadline {
            tasks.request.options = tasks.request.options.with_deadline(at);
        }
        Ok(InvocationScope {
            tasks,
            validity: Arc::downgrade(self),
            generation: Arc::downgrade(generation),
        })
    }
}
impl InvocationScope {
    pub fn child(&self) -> Result<Self, CallError> {
        let _active = Lending::active(&self.validity)?;
        Ok(Self {
            tasks: self.tasks.child()?,
            validity: self.validity.clone(),
            generation: self.generation.clone(),
        })
    }
    pub fn status(&self) -> crate::TaskScopeStatus {
        self.tasks.status()
    }
    pub fn load(&self) -> crate::Load {
        self.tasks.load()
    }
    pub fn cancel(&self) {
        self.tasks.cancel()
    }
    pub async fn join(&self) {
        self.tasks.join().await
    }
    pub async fn wait_until(&self, at: Option<Instant>) -> Result<(), CallError> {
        self.tasks.wait_until(at).await
    }
    pub async fn run<F: Future<Output = R>, R>(
        &self,
        task: impl FnOnce(TaskSignal) -> F,
    ) -> Result<R, CallError> {
        let view = self.generation.upgrade().ok_or(CallError::Retired)?;
        let guard = Lending::active(&self.validity)?;
        let slot = guard.slot.as_ref().ok_or(ScheduleError::WouldDeadlock)?;
        let mut active = self.tasks.child()?;
        active.view = Some(&view);
        active.request.inline = Some(slot);
        active.run(task).await
    }
    pub fn spawn_blocking(
        &self,
        name: &str,
        bytes: usize,
        task: impl for<'job> FnOnce(TaskContext<'job>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        let _active = Lending::active(&self.validity)?;
        let view = self.generation.upgrade().ok_or(CallError::Retired)?;
        self.tasks.submit(name, bytes, task, Some(&view))
    }
}
