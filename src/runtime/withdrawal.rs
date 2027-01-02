//! Propagate provider loss and critical task failures through dependent snapshots.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::{Activity, Generation, Recovery, Scope, State, TaskFailure};

use crate::message::WakeBatch;
use crate::task::TaskOwner;
use crate::{Catalog, CommitEvent, ScopeChange};

impl State {
    pub(crate) fn report_critical_task_failure(
        &mut self,
        name: &str,
        owner: &Arc<TaskOwner>,
        failure: TaskFailure,
        wakes: &mut WakeBatch,
    ) -> Option<Recovery> {
        let mut recovery = None;
        if let Some(scope) = self.scopes.get_mut(name)
            && scope.withdraw_failed_instance(name, owner, failure, wakes)
        {
            recovery = scope.recover_after_failure(
                name,
                owner.id.component,
                &self.runtime,
                &self.async_task_executor,
            );
            scope.event_waits.wake_revision(wakes);
            self.wake_stale_children(wakes);
            self.events_changed.notify_all();
        }
        self.propagate_withdrawals(wakes);
        recovery
    }

    // A normal switch keeps old calls valid. Only a fault closes the same
    // required dependency edges in descendant snapshots, including retired ones.
    pub(super) fn propagate_withdrawals(&self, wakes: &mut WakeBatch) {
        let mut descendants: Vec<_> = self
            .scopes
            .values()
            .flat_map(|scope| {
                scope
                    .active
                    .iter()
                    .chain(scope.retired.iter().map(|r| &r.generation))
            })
            .filter(|generation| generation.bindings.parent.is_some())
            .collect();
        descendants.sort_by_key(|generation| generation.depth());
        for generation in descendants {
            generation.withdraw_missing_imports(wakes);
        }
    }
}

impl Scope {
    pub(super) fn observe(
        &mut self,
        scope: &str,
        available: BTreeSet<&'static str>,
        catalog: &Catalog,
        wakes: &mut WakeBatch,
    ) -> Option<bool> {
        let withdrawn = if let Some(generation) = &self.active {
            let mut activity = generation.gate.state.lock().expect("call gate");
            let withdrawn = generation.new_withdrawals(|id| available.contains(id), &activity);
            if !withdrawn.is_empty() {
                crate::rules::successor(self.revision())?;
                generation.withdraw(&mut activity, &withdrawn, wakes);
            }
            withdrawn
        } else {
            Vec::new()
        };
        for generation in self.retired.iter().map(|retired| &retired.generation) {
            let mut activity = generation.gate.state.lock().expect("call gate");
            let withdrawn = generation.new_withdrawals(|id| available.contains(id), &activity);
            generation.withdraw(&mut activity, &withdrawn, wakes);
        }
        self.availability.record(available, catalog);
        if withdrawn.is_empty() {
            // A private target can change eligibility before any active
            // component is withdrawn or a lifecycle revision is issued.
            let availability = &self.availability;
            for waiter in self.startup_waiters.extract_if(.., |waiter| {
                availability
                    .changed_component(&waiter.availability)
                    .is_some()
            }) {
                wakes.push(waiter.waker);
            }
            return Some(false);
        }
        let revision = self.revision() + 1;
        let components = self.status().components;
        self.record(
            CommitEvent {
                scope: scope.to_owned(),
                revision,
                components,
                change: ScopeChange::Withdrawal(withdrawn),
            },
            wakes,
        );
        Some(true)
    }

    fn withdraw_failed_instance(
        &mut self,
        name: &str,
        owner: &Arc<TaskOwner>,
        failure: TaskFailure,
        wakes: &mut WakeBatch,
    ) -> bool {
        let withdrawn = self.active.as_ref().map_or_else(Vec::new, |generation| {
            generation.withdraw_failed_instance(owner, wakes)
        });
        for retirement in &self.retired {
            retirement.generation.withdraw_failed_instance(owner, wakes);
        }
        if withdrawn.is_empty() {
            return false;
        }
        let Some(revision) = crate::rules::successor(self.revision()) else {
            self.close(wakes);
            return true;
        };
        self.record(
            CommitEvent {
                scope: name.to_owned(),
                revision,
                components: self.status().components,
                change: ScopeChange::CriticalTaskFailure { failure, withdrawn },
            },
            wakes,
        );
        true
    }
}

impl Generation {
    fn withdraw_missing_imports(&self, wakes: &mut WakeBatch) {
        let mut blocked = BTreeSet::new();
        for binding in self.plan.bindings() {
            let Some(origin) = self.plan.inherited_from(binding.key()) else {
                continue;
            };
            let mut source = self;
            while source.scope != origin.scope() {
                source = &source
                    .bindings
                    .parent
                    .as_ref()
                    .expect("imported owner")
                    .generation;
            }
            if source.provider_available(origin.component()).is_err() {
                blocked.extend(
                    binding
                        .consumers
                        .iter()
                        .filter(|c| c.required)
                        .map(|c| c.component),
                );
            }
        }
        if !blocked.is_empty() {
            let mut activity = self.gate.state.lock().expect("call gate");
            let withdrawn = self.new_withdrawals(|id| !blocked.contains(id), &activity);
            self.withdraw(&mut activity, &withdrawn, wakes);
        }
    }

    pub(super) fn new_withdrawals(
        &self,
        available: impl Fn(&str) -> bool,
        activity: &Activity,
    ) -> Vec<&'static str> {
        self.plan
            .suspensions(available)
            .into_iter()
            .map(|item| item.component)
            .filter(|component| !activity.withdrawn.contains(component))
            .collect()
    }

    pub(super) fn withdraw(
        &self,
        activity: &mut Activity,
        components: &[&'static str],
        wakes: &mut WakeBatch,
    ) {
        // This set only grows within a generation. Publish the conservative
        // slow path *before* inserting under the gate lock. Readers observing
        // the flag must take that lock before inspecting the provider.
        if !components.is_empty() {
            self.gate
                .withdrawals
                .store(true, std::sync::atomic::Ordering::Release);
            activity.withdrawn.extend(components.iter().copied());
        }
        #[cfg(feature = "scheduling")]
        self.recheck_waiters(wakes);
        self.task_pool
            .cancel(components.iter().map(|id| self.owners[id].as_ref()), wakes);
    }

    fn withdraw_failed_instance(
        &self,
        owner: &Arc<TaskOwner>,
        wakes: &mut WakeBatch,
    ) -> Vec<&'static str> {
        let component = owner.id.component;
        if !self
            .owners
            .get(component)
            .is_some_and(|active| Arc::ptr_eq(active, owner))
        {
            return Vec::new();
        }
        let mut activity = self.gate.state.lock().expect("call gate");
        let withdrawn = self.new_withdrawals(|id| id != component, &activity);
        if !withdrawn.is_empty() {
            self.withdraw(&mut activity, &withdrawn, wakes);
        }
        withdrawn
    }
}
