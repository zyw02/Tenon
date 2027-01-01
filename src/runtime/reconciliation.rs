//! Apply availability observations and reconcile the runnable subset.

use std::collections::BTreeSet;

use super::{
    Kernel, PrepareError, ReconcileError, ReconcileReport, ResolvedSelection, ScopeStatus,
    poll_synchronous, unconfigured,
};

use crate::availability::Availability;
use crate::message::WakeBatch;
use crate::{
    AvailabilityError, AvailabilityObservation, Catalog, ComponentSelection,
    PreparationCancellation, RegistrySnapshot, Suspension,
};

impl ResolvedSelection {
    fn filter_available(self, availability: &Availability) -> (Self, Vec<Suspension>) {
        let Some(usable) = availability.usable() else {
            return (self, Vec::new());
        };
        let (plan, suspended) = self.plan.resolve_available(usable);
        (
            Self {
                managed: self.managed,
                plan,
                configurations: self.configurations,
                catalog: self.catalog,
                factories: self.factories,
            },
            suspended,
        )
    }
}

enum ReconcileAvailability<'a> {
    Report {
        scope: &'a str,
        available: &'a [&'a str],
    },
    Recorded(&'a RegistrySnapshot),
}

impl Kernel {
    /// Reserve an observation sequence before dispatching an availability check.
    /// The observation follows the scope across assembly revisions until purged.
    pub fn begin_availability_observation(
        &self,
        snapshot: &RegistrySnapshot,
    ) -> Result<AvailabilityObservation, AvailabilityError> {
        let mut state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get_mut(&snapshot.scope)
            .filter(|scope| scope.matches_observed_scope(&snapshot.incarnation))
            .ok_or(AvailabilityError::StaleScope)?;
        let sequence = scope
            .observations_issued
            .checked_add(1)
            .ok_or(AvailabilityError::ObservationExhausted)?;
        scope.observations_issued = sequence;
        Ok(AvailabilityObservation {
            scope: snapshot.scope.clone(),
            incarnation: snapshot.incarnation.clone(),
            sequence,
        })
    }

    /// Apply a complete availability report. A scope with a Target automatically
    /// recomputes its runnable subset and updates its descendants.
    pub fn report_availability(
        &self,
        observation: AvailabilityObservation,
        available: &[&str],
    ) -> Result<ScopeStatus, AvailabilityError> {
        let status = self.record_observation(&observation, available)?;
        if let Some(status) = status {
            return Ok(status);
        }
        poll_synchronous(self.refresh_report(&observation.scope, &observation.incarnation, false))
    }

    /// Drive asynchronous factories after recording the same immediate fault withdrawal.
    pub async fn report_availability_async(
        &self,
        observation: AvailabilityObservation,
        available: &[&str],
    ) -> Result<ScopeStatus, AvailabilityError> {
        if let Some(status) = self.record_observation(&observation, available)? {
            return Ok(status);
        }
        self.refresh_report(&observation.scope, &observation.incarnation, true)
            .await
    }

    fn record_observation(
        &self,
        observation: &AvailabilityObservation,
        available: &[&str],
    ) -> Result<Option<ScopeStatus>, AvailabilityError> {
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get_mut(&observation.scope)
            .ok_or(AvailabilityError::StaleScope)?;
        let current = scope.matches_observed_scope(&observation.incarnation);
        if !crate::rules::accept_report(current, observation.sequence, scope.observations_applied) {
            return Err(if current {
                AvailabilityError::StaleObservation
            } else {
                AvailabilityError::StaleScope
            });
        }
        let catalog = self.catalog();
        let available = Self::available_components(&catalog, available);
        let changed = scope
            .observe(&observation.scope, available, &catalog, &mut wakes)
            .ok_or(AvailabilityError::RevisionExhausted)?;
        scope.observations_applied = observation.sequence;
        let status = scope
            .active
            .as_ref()
            .and_then(|g| g.managed.as_ref())
            .is_none()
            .then(|| scope.status());
        if changed {
            scope.event_waits.wake_revision(&mut wakes);
            state.wake_stale_children(&mut wakes);
            state.events_changed.notify_all();
        }
        state.propagate_withdrawals(&mut wakes);
        Ok(status)
    }

    /// Apply the transitive subset of a valid configuration that can currently run.
    /// `available` is the complete set of component IDs currently usable in this
    /// scope. The latest report also constrains manual preparations and commits.
    /// Withdrawals take effect before preparing replacements, including when the
    /// new configuration is invalid or preparation fails.
    pub fn reconcile(
        &self,
        scope: &str,
        configured: &[&str],
        available: &[&str],
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_configured(scope, &unconfigured(configured), available)
    }

    /// Reconcile availability and a selection with typed component configuration.
    pub fn reconcile_configured(
        &self,
        scope: &str,
        configured: &[ComponentSelection<'_>],
        available: &[&str],
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_selection(
            configured,
            ReconcileAvailability::Report { scope, available },
        )
    }

    /// Apply a desired selection using the scope's recorded availability.
    /// The registry snapshot authorizes only the inspected scope revision.
    /// Without an availability report, every registered component is eligible.
    pub fn reconcile_recorded_at(
        &self,
        snapshot: &RegistrySnapshot,
        configured: &[ComponentSelection<'_>],
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_selection(configured, ReconcileAvailability::Recorded(snapshot))
    }

    /// Apply the report on the first poll, then prepare and commit its runnable
    /// selection on the caller's executor. Cancellation and dropping the future
    /// discard private startup work. Withdrawals from the report remain effective.
    /// A cancellation control is bound only when a new assembly is needed.
    pub async fn reconcile_configured_async(
        &self,
        scope: &str,
        configured: &[ComponentSelection<'_>],
        available: &[&str],
        cancellation: Option<&PreparationCancellation>,
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_selection_async(
            configured,
            ReconcileAvailability::Report { scope, available },
            cancellation,
            true,
        )
        .await
    }

    /// Reconcile on the caller's executor using the availability and revision
    /// rules of [Kernel::reconcile_recorded_at].
    pub async fn reconcile_recorded_at_async(
        &self,
        snapshot: &RegistrySnapshot,
        configured: &[ComponentSelection<'_>],
        cancellation: Option<&PreparationCancellation>,
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_selection_async(
            configured,
            ReconcileAvailability::Recorded(snapshot),
            cancellation,
            true,
        )
        .await
    }

    fn reconcile_selection(
        &self,
        configured: &[ComponentSelection<'_>],
        availability: ReconcileAvailability<'_>,
    ) -> Result<ReconcileReport, ReconcileError> {
        poll_synchronous(self.reconcile_selection_async(configured, availability, None, false))
    }

    async fn reconcile_selection_async(
        &self,
        configured: &[ComponentSelection<'_>],
        availability: ReconcileAvailability<'_>,
        cancellation: Option<&PreparationCancellation>,
        allow_async: bool,
    ) -> Result<ReconcileReport, ReconcileError> {
        let scope = match &availability {
            ReconcileAvailability::Report { scope, .. } => *scope,
            ReconcileAvailability::Recorded(snapshot) => &snapshot.scope,
        };
        // Keep these factory owners outside the state lock, even on a rejected selection.
        let registered = self.registered_components();
        let target = Self::resolve_selection(&registered, configured);
        let mut wakes = WakeBatch::default();
        let (target, suspended, preparation) = {
            let mut state = self.core.state.lock().expect("kernel state");
            if state
                .scopes
                .get(scope)
                .and_then(|s| s.active.as_ref())
                .is_some_and(|g| g.managed.is_some())
            {
                return Err(ReconcileError::Prepare(PrepareError::InvalidTarget(
                    "use set_target or report_availability for a managed scope".into(),
                )));
            }
            let target = match target {
                Err(error)
                    if matches!(&availability, ReconcileAvailability::Report { .. })
                        && !state.scopes.contains_key(scope) =>
                {
                    return Err(ReconcileError::Prepare(error));
                }
                result => result,
            };
            let current_scope = match availability {
                ReconcileAvailability::Report { available, .. } => {
                    let signal = state.events_changed.clone();
                    let current_scope = state
                        .scope_or_insert(scope, self.core.scope_limit)
                        .map_err(ReconcileError::Prepare)?;
                    let catalog = self.catalog();
                    let usable = Self::available_components(&catalog, available);
                    let changed = current_scope
                        .observe(scope, usable, &catalog, &mut wakes)
                        .ok_or(ReconcileError::Prepare(PrepareError::RevisionExhausted))?;
                    current_scope.observations_applied = current_scope.observations_issued;
                    if changed {
                        current_scope.event_waits.wake_revision(&mut wakes);
                        signal.notify_all();
                    }
                    current_scope
                }
                ReconcileAvailability::Recorded(snapshot) => state
                    .scopes
                    .get_mut(scope)
                    .filter(|scope| scope.matches_registry(snapshot))
                    .ok_or(ReconcileError::Prepare(PrepareError::StaleRegistry))?,
            };
            current_scope
                .check_open(scope)
                .map_err(ReconcileError::Prepare)?;
            let target = target.map_err(ReconcileError::Prepare)?;
            let availability = current_scope
                .availability
                .capture(target.plan.startup_order());
            let (target, suspended) = target.filter_available(&current_scope.availability);
            if current_scope.matches_selection(&target) {
                self.check_registration(&target)
                    .map_err(ReconcileError::Prepare)?;
                return Ok(ReconcileReport {
                    revision: current_scope.revision(),
                    suspended,
                });
            }
            let preparation = self
                .reserve_preparation(&mut state, scope, &target, Some(availability))
                .map_err(ReconcileError::Prepare)?;
            (target, suspended, preparation)
        };
        drop(wakes);
        drop(registered);
        let cancellation = cancellation
            .map(PreparationCancellation::begin)
            .transpose()
            .map_err(ReconcileError::Prepare)?;
        let prepared = self
            .prepare_plan_async(scope, target, preparation, cancellation, allow_async)
            .await
            .map_err(ReconcileError::Prepare)?;
        let revision = self.commit(prepared).map_err(ReconcileError::Commit)?;
        Ok(ReconcileReport {
            revision,
            suspended,
        })
    }

    fn available_components(catalog: &Catalog, available: &[&str]) -> BTreeSet<&'static str> {
        available
            .iter()
            .filter_map(|id| catalog.manifest(id).map(|manifest| manifest.id))
            .collect()
    }
}
