//! Close scopes, wait for old work and collect generations in child-first order.

use std::collections::BTreeSet;
use std::future::poll_fn;
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

use super::{
    ClosedScope, Generation, Kernel, PendingRetirement, ReapReport, Retirement,
    RetirementWaitError, Runtime, Scope, ScopeClosure, State, reaper,
};

use crate::message::{EventInterest, WaitRegistration, WakeBatch};
use crate::resource::Resources;
use crate::task::{InstanceId, TaskPool};
use crate::{RegistrySnapshot, ScopePhase, StaleRegistry};

impl Kernel {
    /// Revoke the current scope and begin draining its work. Use
    /// `collect_scope_retired` to finish reclamation and free the scope's slot.
    pub fn close_scope(&self, name: &str) -> ScopeClosure {
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        let report = state.close_tree(name, &mut wakes);
        state.events_changed.notify_all();
        report
    }

    /// Shut down the inspected scope only if its incarnation and revision
    /// still match the snapshot.
    pub fn close_scope_at(
        &self,
        snapshot: &RegistrySnapshot,
    ) -> Result<ScopeClosure, StaleRegistry> {
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        state
            .scopes
            .get(&snapshot.scope)
            .filter(|scope| scope.matches_registry(snapshot))
            .ok_or(StaleRegistry)?;
        let report = state.close_tree(&snapshot.scope, &mut wakes);
        state.events_changed.notify_all();
        Ok(report)
    }

    /// Wait up to `budget` for retired calls to drain, then run ready cleanups.
    /// The budget covers calls, tasks and other collectors. Instances still held
    /// by another view remain pending. Synchronous cleanup runs to completion.
    pub fn collect_retired(&self, budget: Duration) -> ReapReport {
        crate::context::wait_cleanup(self.collect_retirements(budget, |_, _| true))
    }

    /// Poll ready retirements on the calling executor. If the caller stops
    /// waiting, automatic scopes resume the same cleanup. For manual, reviewed
    /// or closing scopes the next explicit collector resumes it.
    pub async fn collect_retired_async(&self) -> ReapReport {
        self.collect_retirements(Duration::ZERO, |_, _| true).await
    }

    /// Reclaim retired assemblies and a pending closure in one scope.
    /// The report only covers the scope incarnation found at entry. Returns
    /// `None` if the name had no scope at entry.
    /// The budget covers calls, tasks and other collectors in this scope.
    /// Synchronous cleanup runs to completion.
    pub fn collect_scope_retired(&self, name: &str, budget: Duration) -> Option<ReapReport> {
        self.collect_scope_retired_matching(name, None, budget)
    }

    /// Reclaim retirements only in the scope observed in `snapshot`.
    /// Later revisions of the same scope, including its closure, are eligible.
    /// A scope opened under the same name after closure is a different target.
    /// Waiting and cleanup follow the rules of `collect_scope_retired`.
    pub fn collect_scope_retired_at(
        &self,
        snapshot: &RegistrySnapshot,
        budget: Duration,
    ) -> Result<ReapReport, StaleRegistry> {
        self.collect_scope_retired_matching(&snapshot.scope, Some(&snapshot.incarnation), budget)
            .ok_or(StaleRegistry)
    }

    /// Wait for the calls and affected tasks of assemblies already retired
    /// when first polled. Later retirements remain separate.
    ///
    /// The scope's asynchronous wait budget is shared with event readers.
    /// Dropping the future releases its slot. This runs no cleanup callbacks.
    /// Use [Self::collect_scope_retired_at] to reclaim resources afterwards.
    /// Private candidates and other views can still hold retiring instances.
    pub async fn wait_retired_work(
        &self,
        snapshot: &RegistrySnapshot,
    ) -> Result<(), RetirementWaitError> {
        self.wait_retirements(snapshot, None).await
    }

    /// Wait until existing retirements through `revision` have left this
    /// scope's registry, including cleanups already owned by another collector.
    /// Later publications and a new incarnation of the same name are separate.
    /// Does not run cleanup. A managed scope or a separate collector must
    /// drive it. Bound the wait when other views may still retain resources.
    /// Check the collector's report or the managed target's reclamation
    /// failure for callback errors. Uses the same wait budget as event readers.
    pub async fn wait_reclaimed_at(
        &self,
        snapshot: &RegistrySnapshot,
        revision: u64,
    ) -> Result<(), RetirementWaitError> {
        self.wait_retirements(snapshot, Some(revision)).await
    }

    async fn wait_retirements(
        &self,
        snapshot: &RegistrySnapshot,
        reclaim_through: Option<u64>,
    ) -> Result<(), RetirementWaitError> {
        let name = &snapshot.scope;
        let through_revision = {
            let state = self.core.state.lock().expect("kernel state");
            state
                .scopes
                .get(name)
                .filter(|scope| scope.matches_incarnation(&snapshot.incarnation))
                .ok_or(RetirementWaitError::StaleScope)?
                .retired
                .last()
                .map(|retired| retired.generation.revision)
        };
        let Some(through_revision) = through_revision else {
            return Ok(());
        };
        let through_revision = through_revision.min(reclaim_through.unwrap_or(u64::MAX));
        let mut registration = WaitRegistration::new(Arc::downgrade(&self.core.state), name);
        poll_fn(|cx| {
            let mut waker = Some(cx.waker().clone());
            let mut state = self.core.state.lock().expect("kernel state");
            let scope = state.scopes.get_mut(name);
            let Some(scope) =
                scope.filter(|scope| scope.matches_incarnation(&snapshot.incarnation))
            else {
                // The scope observed at entry was reclaimed elsewhere.
                return Poll::Ready(Ok(()));
            };
            // Retirements are appended in revision order and removed after
            // cleanup. A revision bound observes the original work without
            // holding generations alive while an executor parks this future.
            // A racing completion acquires the same lock before notifying.
            if scope
                .retired
                .iter()
                .take_while(|retired| retired.generation.revision <= through_revision)
                .all(|retired| reclaim_through.is_none() && retired.work_is_idle())
            {
                return Poll::Ready(Ok(()));
            }
            registration
                .register(
                    &mut scope.event_waits,
                    &EventInterest::Retirement,
                    &mut waker,
                )
                .map_err(RetirementWaitError::AsyncWaitLimit)?;
            Poll::Pending
        })
        .await
    }

    fn collect_scope_retired_matching(
        &self,
        name: &str,
        expected: Option<&Weak<()>>,
        budget: Duration,
    ) -> Option<ReapReport> {
        let identity = {
            let state = self.core.state.lock().expect("kernel state");
            let scope = state.scopes.get(name)?;
            if expected.is_some_and(|identity| !scope.matches_incarnation(identity)) {
                return None;
            }
            Arc::downgrade(&scope.identity)
        };
        Some(crate::context::wait_cleanup(
            self.collect_retirements(budget, |candidate, scope| {
                candidate == name && scope.matches_incarnation(&identity)
            }),
        ))
    }

    pub(super) async fn collect_retirements(
        &self,
        budget: Duration,
        includes: impl Fn(&str, &Scope) -> bool,
    ) -> ReapReport {
        let mut retired: Vec<_> = self
            .core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .iter()
            .filter(|(name, scope)| includes(name, scope))
            .flat_map(|(_, scope)| scope.retired.iter().cloned())
            .collect();
        let start = Instant::now();
        let mut cleaned = Vec::new();
        // Release children's snapshot leases before evaluating their ancestors.
        retired.sort_by_key(|r| std::cmp::Reverse(r.generation.depth()));
        retired.reverse();
        let mut batch = reaper::ReapBatch {
            kernel: self,
            remaining: retired,
        };
        while let Some(retired) = batch.remaining.last() {
            let generation = &retired.generation;
            let idle = if budget.is_zero() {
                retired.work_is_idle()
            } else {
                generation
                    .gate
                    .wait_for_idle(budget.saturating_sub(start.elapsed()))
                    && generation
                        .task_pool
                        .wait_for_idle(&retired.owners, budget.saturating_sub(start.elapsed()))
            };
            if idle
                && let Some(failures) = retired.finish(budget.saturating_sub(start.elapsed())).await
            {
                cleaned.push(self.complete_retirement(retired, failures));
            }
            batch.remaining.pop();
        }
        let pending_retirements: Vec<_> = self
            .core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .iter()
            .filter(|(name, scope)| includes(name, scope))
            .flat_map(|(_, scope)| &scope.retired)
            .map(|retired| {
                let generation = &retired.generation;
                let activity = generation.gate.state.lock().expect("call gate");
                PendingRetirement {
                    scope: generation.scope.clone(),
                    revision: generation.revision,
                    active_calls: activity.count.calls,
                    tasks: generation.task_pool.pending(&retired.owners),
                    retained_components: generation.retained(&retired.owners),
                }
            })
            .collect();
        ReapReport {
            cleaned,
            pending: pending_retirements.len(),
            pending_retirements,
            closed_scopes: self.purge_closed_scopes(includes),
        }
    }

    fn purge_closed_scopes(&self, includes: impl Fn(&str, &Scope) -> bool) -> Vec<ClosedScope> {
        let ready: Vec<_> = self
            .core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .iter()
            .filter(|(name, scope)| includes(name, scope) && scope.ready_to_purge())
            .map(|(name, scope)| (name.clone(), scope.identity.clone()))
            .collect();
        let mut closed = Vec::new();
        for (scope, identity) in ready {
            let messages = {
                let mut state = self.core.state.lock().expect("kernel state");
                let Some(entry) = state.scopes.get_mut(&scope).filter(|entry| {
                    entry.ready_to_purge() && Arc::ptr_eq(&entry.identity, &identity)
                }) else {
                    continue;
                };
                entry.phase = ScopePhase::Purging;
                entry.messages.detach()
            };
            let message_drop_failures = messages.purge();
            let removed = self
                .core
                .state
                .lock()
                .expect("kernel state")
                .scopes
                .remove(&scope);
            drop(removed);
            closed.push(ClosedScope {
                scope,
                message_drop_failures,
            });
        }
        closed
    }
}

impl Scope {
    fn ready_to_purge(&self) -> bool {
        self.phase == ScopePhase::Closing && self.preparing == 0 && self.retired.is_empty()
    }

    pub(super) fn close(&mut self, wakes: &mut WakeBatch) -> ScopeClosure {
        if self.phase == ScopePhase::Open {
            self.phase = ScopePhase::Closing;
            self.capacity_wait = None;
            self.epoch = Arc::new(());
            self.wake_startups(wakes);
            if let Some(active) = self.active.take() {
                self.retired.push(Retirement::new(active, None, wakes));
            }
        }
        ScopeClosure::Draining {
            preparations: self.preparing,
            retirements: self.retired.len(),
        }
    }
}

impl Retirement {
    pub(super) fn new(
        generation: Arc<Generation>,
        replacement: Option<&Generation>,
        wakes: &mut WakeBatch,
    ) -> Self {
        generation.gate.close();
        #[cfg(feature = "scheduling")]
        generation.recheck_waiters(wakes);
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        if let Some(resources) = generation
            .resources
            .lock()
            .expect("assembly resources")
            .as_ref()
        {
            for branch in resources.fibers.task_branches() {
                branch.retire(generation.revision, wakes)
            }
        }
        let removed: Vec<_> = generation
            .owners
            .iter()
            .filter(|&(id, owner)| {
                replacement
                    .and_then(|generation| generation.owners.get(id))
                    .is_none_or(|new| !Arc::ptr_eq(owner, new))
            })
            .map(|(_, owner)| owner.as_ref())
            .collect();
        generation.task_pool.cancel(removed.iter().copied(), wakes);
        let owners = removed.into_iter().map(|owner| owner.id).collect();
        Self {
            generation,
            owners,
            cleanup: Arc::default(),
        }
    }

    pub(super) fn work_is_idle(&self) -> bool {
        self.generation.gate.is_idle() && self.generation.task_pool.is_idle(&self.owners)
    }
}

impl Generation {
    fn retained(&self, owners: &BTreeSet<InstanceId>) -> Vec<&'static str> {
        let resources = self.resources.lock().expect("assembly resources");
        resources
            .as_ref()
            .map_or_else(Vec::new, |resources| resources.retained(owners))
    }

    pub(super) fn take_ready(&self, owners: &BTreeSet<InstanceId>) -> Option<Resources> {
        let (closed, calls) = {
            let gate = self.gate.state.lock().expect("call gate");
            (gate.count.closed, gate.count.calls)
        };
        let idle = self.task_pool.is_idle(owners);
        {
            let mut slot = self.resources.lock().expect("assembly resources");
            // Retired instances cannot gain new owners. A private candidate
            // or an older view can still hold its original ownership pins.
            let held = !slot.as_ref()?.retained(owners).is_empty();
            #[cfg(all(feature = "ctx", feature = "scheduling"))]
            let held = held
                || slot
                    .as_ref()?
                    .fibers
                    .task_branches()
                    .any(|branch| branch.busy());
            if !crate::rules::may_reclaim(
                closed,
                calls,
                idle,
                Arc::strong_count(&self.child_leases),
                held,
            ) {
                return None;
            }
            slot.take()
        }
    }
}

// The producers release their call or task locks before checking for waiters.
// The pool identity prevents delayed notifications reaching a reopened scope.
pub(crate) fn wake_retirement_waiters(
    state: &Weak<Mutex<State>>,
    name: &str,
    pool: &Arc<TaskPool>,
) {
    let Some(state) = state.upgrade() else {
        return;
    };
    let mut wakes = WakeBatch::default();
    let mut state = state.lock().expect("kernel state");
    if let Some(scope) = state.scopes.get_mut(name)
        && Arc::ptr_eq(&scope.task_pool, pool)
    {
        scope.event_waits.wake_retirement(&mut wakes);
        let sweep = state.auto_sweep(name);
        drop(state);
        drop(wakes);
        if let Some(sweep) = sweep {
            sweep.start();
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("kernel state");
        for scope in state.scopes.values_mut() {
            if let Some(generation) = &scope.active {
                generation.gate.close();
                generation
                    .task_pool
                    .cancel(generation.owners.values().map(Arc::as_ref), &mut wakes);
            }
            scope.event_waits.wake_all(&mut wakes);
        }
        state.events_changed.notify_all();
    }
}
