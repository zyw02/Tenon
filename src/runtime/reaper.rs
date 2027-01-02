use std::sync::{Condvar, Mutex};
use std::thread::{self, ThreadId};
use std::time::Duration;

use super::Retirement;
use crate::{CleanupFailure, ServiceFuture, context::wait_cleanup};

type CleanupJob = ServiceFuture<'static, Vec<CleanupFailure>>;

/// Only one reaper owns the stack. Cancellation returns the same pinned future
/// to the retirement, including its current operation and accumulated errors.
#[derive(Default)]
pub(super) struct CleanupSlot {
    state: Mutex<CleanupState>,
    changed: Condvar,
}

#[derive(Default)]
struct CleanupState {
    owner: Option<ThreadId>,
    parked: Option<CleanupJob>,
}

struct Lease<'a> {
    slot: &'a CleanupSlot,
    job: Option<CleanupJob>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            let mut state = self.slot.state.lock().expect("pending cleanup");
            debug_assert!(state.parked.is_none());
            state.parked = Some(job);
            state.owner = None;
            self.slot.changed.notify_all();
        }
    }
}

impl Drop for CleanupSlot {
    fn drop(&mut self) {
        // Last resort if the host shuts down after cancelling its reaper.
        if let Some(job) = self.state.get_mut().expect("pending cleanup").parked.take() {
            wait_cleanup(job);
        }
    }
}

impl Retirement {
    // The final task may have started automatic cleanup just as an explicit
    // collector saw the task count reach zero. Share its remaining wait
    // budget with that owner. Neither zero-budget nor reentrant calls wait.
    fn claim_cleanup(&self, budget: Duration) -> Option<Lease<'_>> {
        let me = thread::current().id();
        let mut state = self.cleanup.state.lock().expect("pending cleanup");
        if state.owner.is_some() && !budget.is_zero() && state.owner != Some(me) {
            (state, _) = self
                .cleanup
                .changed
                .wait_timeout_while(state, budget, |s| s.owner.is_some())
                .expect("pending cleanup");
        }
        if state.owner.is_some() {
            return None;
        }
        let job: CleanupJob = match state.parked.take() {
            Some(job) => job,
            None => {
                let mut resources = self.generation.take_ready(&self.owners)?;
                Box::pin(async move { resources.finish_async().await })
            }
        };
        state.owner = Some(me);
        Some(Lease {
            slot: &self.cleanup,
            job: Some(job),
        })
    }

    pub(super) async fn finish(&self, budget: Duration) -> Option<Vec<CleanupFailure>> {
        let mut lease = self.claim_cleanup(budget)?;
        let mut owner = thread::current().id();
        let result = std::future::poll_fn(|cx| {
            // A suspended async collector may resume on a different thread.
            let current = thread::current().id();
            if current != owner {
                self.cleanup.state.lock().expect("pending cleanup").owner = Some(current);
                owner = current;
            }
            lease
                .job
                .as_mut()
                .expect("leased cleanup")
                .as_mut()
                .poll(cx)
        })
        .await;
        lease.job = None;
        Some(result)
    }
}

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Wake, Waker};

use super::{Kernel, Runtime, State};
use crate::RetiredAssembly;

/// Keep the current item in the batch until finish() returns. On cancellation,
/// its Lease is dropped first, so a replacement poll sees the parked future.
/// Unvisited scopes in the same batch must also get a chance to make progress.
pub(super) struct ReapBatch<'a> {
    pub(super) kernel: &'a Kernel,
    pub(super) remaining: Vec<Retirement>,
}

impl Drop for ReapBatch<'_> {
    fn drop(&mut self) {
        if self.remaining.is_empty() {
            return;
        }
        let drivers = {
            let state = self.kernel.core.state.lock().expect("kernel state");
            let mut drivers = BTreeMap::new();
            for item in &self.remaining {
                let generation = &item.generation;
                let name = &generation.scope;
                if !drivers.contains_key(name)
                    && state
                        .scopes
                        .get(name)
                        .is_some_and(|scope| Arc::ptr_eq(&scope.task_pool, &generation.task_pool))
                    && let Some(sweep) = state.auto_sweep(name)
                {
                    drivers.insert(name.clone(), sweep);
                }
            }
            drivers
        };
        // Release this collector's parent leases before retrying their cleanup.
        self.remaining.clear();
        for driver in drivers.into_values() {
            driver.start();
        }
    }
}

impl Kernel {
    pub(super) fn complete_retirement(
        &self,
        retired: &Retirement,
        failures: Vec<CleanupFailure>,
    ) -> RetiredAssembly {
        let generation = &retired.generation;
        let (task_failures, omitted_task_failures) =
            generation.task_pool.take_failures(&retired.owners);
        let outcome = RetiredAssembly {
            scope: generation.scope.clone(),
            revision: generation.revision,
            failures,
            task_failures,
            omitted_task_failures,
        };
        let mut wakes = super::WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get_mut(&generation.scope)
            .expect("retiring scope");
        if scope.manages_retirement()
            && (!outcome.failures.is_empty()
                || !outcome.task_failures.is_empty()
                || outcome.omitted_task_failures > 0)
        {
            let failure = Arc::new(outcome.clone());
            if let Some(observer) = &retired.observer {
                // The global last failure may change before this caller runs.
                let _ = observer.failure.set(failure.clone());
            }
            scope.last_reclamation_failure = Some(failure);
        }
        scope
            .retired
            .retain(|candidate| !Arc::ptr_eq(&candidate.generation, generation));
        scope.event_waits.wake_retirement(&mut wakes);
        let ready = state.capacity_recoveries();
        drop(state);
        // Signal only after the retired revision has disappeared from the
        // registry. Peer collectors must not observe an incomplete handoff.
        retired.cleanup.state.lock().expect("pending cleanup").owner = None;
        retired.cleanup.changed.notify_all();
        drop(wakes);
        for recovery in ready {
            recovery.run();
        }
        outcome
    }
}

impl State {
    // Preserve the identities of affected ancestors. A delayed task or async
    // wake must not collect work in a new scope that reused an old name.
    pub(super) fn auto_sweep(&self, name: &str) -> Option<Arc<Sweep>> {
        let scope = self.scopes.get(name)?;
        if !scope.manages_retirement() || scope.retired.is_empty() {
            return None;
        }
        let mut targets = BTreeMap::new();
        targets.insert(name.to_owned(), Arc::downgrade(&scope.identity));
        for retirement in &scope.retired {
            let mut parent = retirement.generation.bindings.parent.as_deref();
            while let Some(view) = parent {
                let ancestor = &view.generation;
                if let Some(scope) = self.scopes.get(&ancestor.scope)
                    && scope.manages_retirement()
                    && Arc::ptr_eq(&ancestor.task_pool, &scope.task_pool)
                {
                    targets.insert(ancestor.scope.clone(), Arc::downgrade(&scope.identity));
                }
                parent = ancestor.bindings.parent.as_deref();
            }
        }
        Some(Arc::new(Sweep {
            runtime: self.runtime.clone(),
            targets,
            polling: Mutex::default(),
            executor: self.reaper_executor.clone(),
        }))
    }
}

pub(super) type ReaperExecutor = dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync;

// A dropped submission must not strand the polling bit or a ready stack.
// The same handoff covers the initial poll and every later notification.
struct ScheduledSweep(Arc<Sweep>);

impl Drop for ScheduledSweep {
    fn drop(&mut self) {
        self.0.drive();
    }
}

/// Poll on the last release or its host executor. A pending cleanup keeps
/// its original future in CleanupSlot and may request a later poll via Wake.
/// One driver never waits for another or holds a lock during user code.
pub(super) struct Sweep {
    runtime: Weak<Runtime>,
    targets: BTreeMap<String, Weak<()>>,
    polling: Mutex<crate::rules::PollState>,
    executor: Option<Arc<ReaperExecutor>>,
}

// Bind a queue only for one synchronous poll. The next poll may run
// elsewhere. Each nested host restores its caller before any wake runs.
type ReturnWakes = (Weak<Runtime>, super::WakeBatch, Option<Arc<CallObserver>>);

pub(super) struct CallObserver {
    scope: String,
    incarnation: Weak<()>,
    failure: std::sync::OnceLock<Arc<RetiredAssembly>>,
}

/// A host call's own published child changes, independent of which task
/// finally releases the old generation. Never retain the generation itself.
#[doc(hidden)]
pub struct CallRetirements<'a> {
    kernel: &'a Kernel,
    wakes: super::WakeBatch,
    observer: Option<Arc<CallObserver>>,
}

impl CallRetirements<'_> {
    pub fn take_release(&mut self) -> Option<impl FnOnce() + Send + use<>> {
        if self.wakes.is_empty() {
            return None;
        }
        let batch = std::mem::take(&mut self.wakes);
        Some(move || drop(batch))
    }

    pub fn published(&self) -> bool {
        self.observer.is_some()
    }

    pub fn failure(&self) -> Option<&RetiredAssembly> {
        self.observer.as_ref()?.failure.get().map(AsRef::as_ref)
    }

    pub async fn wait(&self) -> Result<(), super::RetirementWaitError> {
        if let Some(observer) = &self.observer {
            self.kernel
                .wait_for_retired(&observer.scope, &observer.incarnation, |retired| {
                    retired
                        .observer
                        .as_ref()
                        .is_some_and(|owner| Arc::ptr_eq(owner, observer))
                })
                .await?;
        }
        Ok(())
    }
}

thread_local! {
    static ON_RETURN: std::cell::RefCell<Option<ReturnWakes>> = const { std::cell::RefCell::new(None) };
}

impl Kernel {
    /// The final admission can retire a generation inside the call's last
    /// poll. Let a trusted host settle its business deadline before driving
    /// automatic cleanup. A pending or unwinding poll drains its own wakes.
    /// Invoke or drop the returned function at the start of collection.
    /// Explicit collectors and existing cleanup owners remain independent.
    #[doc(hidden)]
    pub async fn defer_return_cleanup<F: Future>(
        &self,
        call: F,
    ) -> (F::Output, impl FnOnce() + Send + use<F>) {
        let (value, batch) = self.track_call_retirements(call).await;
        let wakes = batch.wakes;
        (value, move || drop(wakes))
    }

    // Called only inside the successful child publication, before any
    // other collector can claim or remove this retirement.
    pub(super) fn observe_child_retirement(&self, retired: &mut Retirement, identity: &Arc<()>) {
        let _ = ON_RETURN.try_with(|local| {
            let mut current = local.borrow_mut();
            let Some((kernel, _, observer)) = current.as_mut() else {
                return;
            };
            if !kernel.ptr_eq(&Arc::downgrade(&self.core)) {
                return;
            }
            let observer = observer.get_or_insert_with(|| {
                Arc::new(CallObserver {
                    scope: retired.generation.scope.clone(),
                    incarnation: Arc::downgrade(identity),
                    failure: Default::default(),
                })
            });
            if observer.incarnation.ptr_eq(&Arc::downgrade(identity)) {
                retired.observer = Some(observer.clone());
            }
        });
    }

    /// Track publications across polls of a trusted, single-scope host call.
    /// The caller releases automatic wakes before waiting. A call that
    /// merely drops the last admission for someone else owes no such wait.
    #[doc(hidden)]
    pub async fn track_call_retirements<F: Future>(
        &self,
        call: F,
    ) -> (F::Output, CallRetirements<'_>) {
        struct Restore(Option<ReturnWakes>);
        impl Drop for Restore {
            fn drop(&mut self) {
                drop(ON_RETURN.replace(self.0.take()));
            }
        }
        let mut call = std::pin::pin!(call);
        let mut observer = None;
        std::future::poll_fn(|cx| {
            let slot = (
                Arc::downgrade(&self.core),
                super::WakeBatch::default(),
                observer.take(),
            );
            let restore = Restore(ON_RETURN.replace(Some(slot)));
            let result = call.as_mut().poll(cx);
            let (_, wakes, current) = ON_RETURN.take().expect("current poll");
            drop(restore);
            observer = current;
            let value = std::task::ready!(result);
            Poll::Ready((
                value,
                CallRetirements {
                    kernel: self,
                    wakes,
                    observer: observer.take(),
                },
            ))
        })
        .await
    }
}

impl Sweep {
    pub(super) fn start(self: Arc<Self>) {
        // Only new automatic sweeps join the current poll. A foreign
        // kernel or a thread already running TLS destructors wakes inline.
        let deferred = ON_RETURN.try_with(|local| {
            if let Some((kernel, wakes, _)) = local.borrow_mut().as_mut()
                && Weak::ptr_eq(kernel, &self.runtime)
            {
                wakes.push(Waker::from(self.clone()));
                return true;
            }
            false
        });
        if !deferred.unwrap_or(false) {
            self.wake();
        }
    }

    fn drive(self: &Arc<Self>) {
        loop {
            self.poll_ready();
            let mut state = self.polling.lock().expect("cleanup notification");
            if !crate::rules::finish_poll(&mut state) {
                return;
            }
        }
    }

    fn poll_ready(self: &Arc<Self>) {
        let Some(core) = self.runtime.upgrade() else {
            return;
        };
        let kernel = Kernel { core };
        let mut work: Vec<_> = {
            let state = kernel.core.state.lock().expect("kernel state");
            self.targets
                .iter()
                .filter_map(|(name, identity)| {
                    state.scopes.get(name).filter(|scope| {
                        scope.matches_incarnation(identity) && scope.manages_retirement()
                    })
                })
                .flat_map(|scope| scope.retired.iter().cloned())
                .collect()
        };
        work.sort_by_key(|r| std::cmp::Reverse(r.generation.depth()));
        let waker = Waker::from(self.clone());
        let mut cx = Context::from_waker(&waker);
        for retired in work {
            if retired.work_is_idle()
                && let Poll::Ready(Some(failures)) = std::pin::pin!(retired.finish(Duration::ZERO))
                    .as_mut()
                    .poll(&mut cx)
            {
                kernel.complete_retirement(&retired, failures);
            }
        }
    }
}

impl Wake for Sweep {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let mut state = self.polling.lock().expect("cleanup notification");
        if !crate::rules::request_poll(&mut state) {
            return;
        }
        drop(state);
        if let Some(dispatch) = &self.executor {
            // Coalesce wakeups before dispatch, even if the job is queued.
            let job = ScheduledSweep(self.clone());
            dispatch(Box::new(move || drop(job)));
        } else {
            self.drive();
        }
    }
}
