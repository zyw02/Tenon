//! Revalidate and publish a candidate or discard its private work.

use std::sync::Arc;

use super::{CleanupFailure, CommitError, Kernel, Prepared, Retirement};

use crate::message::WakeBatch;
use crate::preparation_cancellation::PreparationAttempt;
use crate::{CommitEvent, ScopeChange, ScopePhase};

impl Kernel {
    /// Atomically publish a candidate prepared against the current scope revision.
    ///
    /// The same prepared value cannot be submitted twice.
    ///
    /// ```compile_fail
    /// use kernel::KernelBuilder;
    /// let kernel = KernelBuilder::new().build();
    /// let candidate = kernel.prepare("scope", &[]).unwrap();
    /// kernel.commit(candidate).unwrap();
    /// kernel.commit(candidate).unwrap();
    /// ```
    pub fn commit(&self, prepared: Prepared) -> Result<u64, CommitError> {
        self.publish(prepared, false)
    }

    pub(super) fn publish(
        &self,
        mut prepared: Prepared,
        child_edit: bool,
    ) -> Result<u64, CommitError> {
        let generation = &prepared.generation;
        if !prepared
            .owner
            .upgrade()
            .is_some_and(|candidate| Arc::ptr_eq(&self.core.identity, &candidate))
        {
            return Err(CommitError::ForeignKernel);
        }
        if prepared
            .cancellation
            .as_ref()
            .is_some_and(PreparationAttempt::is_cancelled)
        {
            return Err(prepared.discard_cancelled());
        }
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        let scope_state = state
            .scopes
            .get_mut(&generation.scope)
            .expect("reserved scope");
        use crate::rules::PublicationFault;
        let current = scope_state.revision();
        let unavailable = scope_state.unavailable(&generation.plan);
        let changed = scope_state
            .availability
            .changed_component(&prepared.availability);
        let pending = scope_state.retired.len();
        let limit = scope_state.limits.retired_assemblies.get();
        if let Some(fault) = crate::rules::publication_fault(crate::rules::Publication {
            open: scope_state.phase == ScopePhase::Open,
            parents: generation.parents_current(),
            catalog: prepared.permit.catalog_current(scope_state),
            base: prepared.base_revision,
            current,
            unavailable: unavailable.is_some(),
            changed: changed.is_some(),
            room: scope_state.active.is_none() || pending < limit,
        }) {
            return Err(match fault {
                PublicationFault::Closed => CommitError::ScopeClosing(generation.scope.clone()),
                PublicationFault::Ancestor => CommitError::ParentChanged,
                PublicationFault::Catalog => {
                    drop(state);
                    CommitError::TargetChanged {
                        cleanup: prepared.discard_private(),
                    }
                }
                PublicationFault::Stale => CommitError::Stale {
                    expected: prepared.base_revision,
                    current,
                },
                PublicationFault::Unavailable => {
                    CommitError::Unavailable(unavailable.expect("unavailable component"))
                }
                PublicationFault::AvailabilityChanged => {
                    CommitError::AvailabilityChanged(changed.expect("changed component"))
                }
                PublicationFault::Capacity => CommitError::RetirementBacklog { pending, limit },
            });
        }
        if prepared
            .cancellation
            .as_ref()
            .is_some_and(|attempt| !attempt.claim_publication())
        {
            drop(state);
            return Err(prepared.discard_cancelled());
        }
        let scope = generation.scope.clone();
        let revision = generation.revision;
        let components = generation.plan.startup_order().to_vec();
        scope_state.availability.release_removed(|id| {
            generation
                .managed
                .as_ref()
                .is_some_and(|m| m.target.contains_component(id))
        });
        scope_state.managed_failure = None;
        scope_state.capacity_wait = None;
        #[cfg(feature = "ctx")]
        let transitions = {
            let mut slot = generation.resources.lock().expect("assembly resources");
            let resources = slot.as_mut().expect("committing prepared generation");
            #[cfg(feature = "scheduling")]
            for branch in resources.fibers.task_branches() {
                branch.publish(revision)
            }
            resources.fibers.publish()
        };
        if let Some(previous) = scope_state.active.replace(generation.clone()) {
            let mut retired = Retirement::new(previous, Some(generation), &mut wakes);
            if child_edit {
                self.observe_child_retirement(&mut retired, &scope_state.identity);
            }
            scope_state.retired.push(retired);
        }
        scope_state.record(
            CommitEvent {
                scope,
                revision,
                components,
                change: ScopeChange::Assembly,
            },
            &mut wakes,
        );
        scope_state.event_waits.wake_revision(&mut wakes);
        state.wake_stale_children(&mut wakes);
        state.events_changed.notify_all();
        drop(state);
        prepared.permit.published = true;
        drop(prepared.permit);
        #[cfg(feature = "ctx")]
        drop(transitions);
        prepared.tasks.activate();
        drop(wakes);
        Ok(revision)
    }
}

impl Prepared {
    fn discard_cancelled(&mut self) -> CommitError {
        CommitError::Cancelled {
            cleanup: self.discard_private(),
        }
    }

    fn discard_private(&mut self) -> Vec<CleanupFailure> {
        drop(std::mem::take(&mut self.tasks));
        let mut resources = self
            .generation
            .resources
            .lock()
            .expect("assembly resources")
            .take()
            .expect("private resources");
        resources.finish()
    }
}
