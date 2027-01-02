//! Resolve a selection, preview changes and reserve a private candidate.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use super::{
    AssemblyCapacity, AssemblyPreview, CapacityUsage, ComponentChange, Kernel, Preparation,
    PreparationPermit, PrepareError, Prepared, ResolvedSelection, Scope, State, unconfigured,
};

use crate::availability::AvailabilityBasis;
use crate::configuration::Configurations;
use crate::preparation_cancellation::PreparationAttempt;
use crate::resource::Resources;
use crate::{
    ComponentBatch, ComponentSelection, Plan, PreparationCancellation, RegistrySnapshot, ScopePhase,
};

impl Kernel {
    /// Validate a configured assembly without executing any component.
    pub fn plan_configured(
        &self,
        selected: &[ComponentSelection<'_>],
    ) -> Result<Plan, PrepareError> {
        Ok(Self::resolve_selection(&self.registered_components(), selected)?.plan)
    }

    pub(super) fn resolve_selection(
        components: &ComponentBatch,
        selected: &[ComponentSelection<'_>],
    ) -> Result<ResolvedSelection, PrepareError> {
        Self::resolve_in(components, selected, None)
    }

    pub(super) fn resolve_in(
        components: &ComponentBatch,
        selected: &[ComponentSelection<'_>],
        inherited: Option<&crate::assembly::InheritedServices>,
    ) -> Result<ResolvedSelection, PrepareError> {
        let plan = components
            .catalog
            .plan_in(
                selected
                    .iter()
                    .map(|choice| (choice.id, Some(&choice.routes))),
                inherited,
            )
            .map_err(PrepareError::Plan)?;
        let mut configurations = Configurations::new();
        let mut factories = BTreeMap::new();
        for choice in selected {
            let (&id, factory) = components
                .factories
                .get_key_value(choice.id)
                .expect("planned component");
            match (factory.configuration, choice.configuration.as_ref()) {
                (None, None) => {}
                (Some(_), None) => return Err(PrepareError::ConfigurationRequired(id)),
                (None, Some(_)) => return Err(PrepareError::UnexpectedConfiguration(id)),
                (Some(expected), Some(value)) if !expected.matches(value.kind) => {
                    return Err(PrepareError::ConfigurationMismatch {
                        component: id,
                        expected: expected.name,
                        actual: value.kind.name,
                    });
                }
                (Some(_), Some(value)) => {
                    configurations.insert(id, value.clone());
                }
            }
            factories.insert(id, factory.clone());
        }
        Ok(ResolvedSelection {
            managed: None,
            plan,
            configurations: Arc::new(configurations),
            catalog: components.catalog.clone(),
            factories,
        })
    }

    /// Validate and start a candidate privately. A failed candidate leaves the
    /// active assembly alone. Start callbacks and cleanup run outside state locks.
    pub fn prepare(&self, scope: &str, selected: &[&str]) -> Result<Prepared, PrepareError> {
        self.prepare_configured(scope, &unconfigured(selected))
    }

    /// Prepare only when the inspected scope is still current. A subsequent
    /// concurrent change can still make the prepared assembly stale at commit.
    pub fn prepare_at(
        &self,
        snapshot: &RegistrySnapshot,
        selected: &[&str],
    ) -> Result<Prepared, PrepareError> {
        self.prepare_configured_at(snapshot, &unconfigured(selected))
    }

    /// Prepare a selection with typed configuration for each applicable component.
    pub fn prepare_configured(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
    ) -> Result<Prepared, PrepareError> {
        self.prepare_selection(scope, selected, None, None)
    }

    /// Prepare a selection with one-shot host cancellation. Components can
    /// cooperate through their startup context. Cancellation prevents publication
    /// if accepted before the commit claims the attempt.
    pub fn prepare_configured_cancellable(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
        cancellation: &PreparationCancellation,
    ) -> Result<Prepared, PrepareError> {
        self.prepare_selection(scope, selected, None, Some(cancellation.begin()?))
    }

    /// Prepare synchronous and asynchronous components on the caller's executor.
    /// The first poll reserves capacity. Dropping the future discards its private
    /// work. The kernel wakes suspended startup on invalidation or explicit
    /// cancellation so the executor can poll again and drive cleanup.
    pub async fn prepare_configured_async(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
        cancellation: Option<&PreparationCancellation>,
    ) -> Result<Prepared, PrepareError> {
        let cancellation = cancellation
            .map(PreparationCancellation::begin)
            .transpose()?;
        let (selection, preparation) = self.reserve_selection(scope, selected, None)?;
        self.prepare_plan_async(scope, selection, preparation, cancellation, true)
            .await
    }

    /// Prepare a configured selection only if the inspected scope is still current.
    pub fn prepare_configured_at(
        &self,
        snapshot: &RegistrySnapshot,
        selected: &[ComponentSelection<'_>],
    ) -> Result<Prepared, PrepareError> {
        self.prepare_selection(&snapshot.scope, selected, Some(snapshot), None)
    }

    /// Inspect exactly which instances a configured selection would change.
    /// This validates component declarations and the availability basis without
    /// starting components or reserving preparation capacity or resources.
    pub fn preview_configured_at(
        &self,
        snapshot: &RegistrySnapshot,
        selected: &[ComponentSelection<'_>],
    ) -> Result<AssemblyPreview, PrepareError> {
        let selection = Self::resolve_selection(&self.registered_components(), selected)?;
        self.preview_selection_at(snapshot, selection)
    }

    pub(super) fn preview_selection_at(
        &self,
        snapshot: &RegistrySnapshot,
        selection: ResolvedSelection,
    ) -> Result<AssemblyPreview, PrepareError> {
        let (availability, changes, capacity) = {
            let state = self.core.state.lock().expect("kernel state");
            let scope = state
                .scopes
                .get(&snapshot.scope)
                .filter(|scope| scope.matches_registry(snapshot))
                .ok_or(PrepareError::StaleRegistry)?;
            self.check_registration(&selection)?;
            if let Some(id) = scope.unavailable(&selection.plan) {
                return Err(PrepareError::Unavailable(id));
            }
            let changes = scope.changes(&selection);
            let new_instances = changes
                .iter()
                .filter_map(ComponentChange::new_instance)
                .count();
            let capacity = self.assembly_capacity(&state, scope, new_instances);
            (
                scope.availability.capture(selection.plan.startup_order()),
                changes,
                capacity,
            )
        };
        let exclusive_conflicts = self.core.exclusive.conflicts(
            &selection.catalog,
            changes.iter().filter_map(ComponentChange::new_instance),
        );
        Ok(AssemblyPreview {
            target: selection.managed.map(|m| m.target),
            scope: snapshot.scope.clone(),
            base_revision: snapshot.revision,
            incarnation: snapshot.incarnation.clone(),
            plan: selection.plan,
            configurations: selection.configurations,
            registrations: Arc::new(
                selection
                    .factories
                    .iter()
                    .map(|(&id, factory)| (id, factory.registration()))
                    .collect(),
            ),
            availability,
            changes: changes.into(),
            capacity,
            exclusive_conflicts,
        })
    }

    /// Refresh the capacity and exclusive resource observations for the same
    /// preview. This reserves nothing and preserves the inspected plan and
    /// configuration. The scope revision, registrations, and availability
    /// must still match, just as for [Self::prepare_preview].
    ///
    /// An error leaves the preview unchanged. Preparation and commit check
    /// current usage again.
    pub fn refresh_preview(&self, preview: &mut AssemblyPreview) -> Result<(), PrepareError> {
        let (capacity, catalog) = {
            let state = self.core.state.lock().expect("kernel state");
            let registered = self.registered_components();
            let scope = Self::check_preview(&state, preview, &registered)?;
            let capacity = self.assembly_capacity(&state, scope, preview.capacity.new_instances);
            (capacity, registered.catalog.clone())
        };
        preview.exclusive_conflicts = self.core.exclusive.conflicts(
            &catalog,
            preview
                .changes
                .iter()
                .filter_map(ComponentChange::new_instance),
        );
        preview.capacity = capacity;
        Ok(())
    }

    fn assembly_capacity(
        &self,
        state: &State,
        scope: &Scope,
        new_instances: usize,
    ) -> AssemblyCapacity {
        AssemblyCapacity {
            new_instances,
            scope_instances: CapacityUsage {
                in_use: scope.instance_quota.in_use(),
                limit: scope.limits.component_instances.map(NonZeroUsize::get),
            },
            kernel_instances: self
                .core
                .instance_quota
                .as_ref()
                .map(|quota| CapacityUsage {
                    in_use: quota.in_use(),
                    limit: Some(quota.limit()),
                }),
            scope_preparations: CapacityUsage {
                in_use: scope.preparing,
                limit: Some(scope.limits.preparations.get()),
            },
            kernel_preparations: CapacityUsage {
                in_use: state.preparing,
                limit: Some(self.core.preparation_limit),
            },
            scope_retirements: scope.active.as_ref().map(|_| CapacityUsage {
                in_use: scope.retired.len(),
                limit: Some(scope.limits.retired_assemblies.get()),
            }),
        }
    }

    /// Prepare the exact selection from a preview if its scope, registrations,
    /// and observed component availability are still current.
    ///
    /// Pass a clone to retain the original preview for another attempt.
    pub fn prepare_preview(&self, preview: AssemblyPreview) -> Result<Prepared, PrepareError> {
        self.prepare_preview_selection(preview, None)
    }

    /// Prepare an inspected change with one-shot host cancellation.
    pub fn prepare_preview_cancellable(
        &self,
        preview: AssemblyPreview,
        cancellation: &PreparationCancellation,
    ) -> Result<Prepared, PrepareError> {
        self.prepare_preview_selection(preview, Some(cancellation.begin()?))
    }

    /// Prepare exactly the inspected selection on the caller's executor.
    pub async fn prepare_preview_async(
        &self,
        preview: AssemblyPreview,
        cancellation: Option<&PreparationCancellation>,
    ) -> Result<Prepared, PrepareError> {
        let cancellation = cancellation
            .map(PreparationCancellation::begin)
            .transpose()?;
        let (scope, selection, preparation) = self.reserve_preview(preview)?;
        self.prepare_plan_async(&scope, selection, preparation, cancellation, true)
            .await
    }

    fn prepare_preview_selection(
        &self,
        preview: AssemblyPreview,
        cancellation: Option<PreparationAttempt>,
    ) -> Result<Prepared, PrepareError> {
        let (scope, selection, preparation) = self.reserve_preview(preview)?;
        self.prepare_plan(&scope, selection, preparation, cancellation)
    }

    fn reserve_preview(
        &self,
        preview: AssemblyPreview,
    ) -> Result<(String, ResolvedSelection, Preparation), PrepareError> {
        if preview.target.is_some() {
            return Err(PrepareError::InvalidTarget(
                "use commit_target_preview to preserve the approved child grants".into(),
            ));
        }
        let name;
        let selection;
        let preparation = {
            let mut state = self.core.state.lock().expect("kernel state");
            let registered = self.registered_components();
            Self::check_preview(&state, &preview, &registered)?;
            let AssemblyPreview {
                scope,
                plan,
                configurations,
                registrations,
                availability,
                ..
            } = preview;
            name = scope;
            let factories = registrations
                .keys()
                .map(|&id| (id, registered.factories[id].clone()))
                .collect();
            selection = ResolvedSelection {
                managed: None,
                plan,
                configurations,
                catalog: registered.catalog.clone(),
                factories,
            };
            self.reserve_preparation(&mut state, &name, &selection, Some(availability))?
        };
        Ok((name, selection, preparation))
    }

    pub(super) fn check_preview<'a>(
        state: &'a State,
        preview: &AssemblyPreview,
        registered: &ComponentBatch,
    ) -> Result<&'a Scope, PrepareError> {
        let scope = state
            .scopes
            .get(&preview.scope)
            .filter(|scope| scope.matches_revision(preview.base_revision, &preview.incarnation))
            .ok_or(PrepareError::StaleRegistry)?;
        if let Some(id) = scope.availability.changed_component(&preview.availability) {
            return Err(PrepareError::AvailabilityChanged(id));
        }
        for (&id, registration) in preview.registrations.iter() {
            if !registered
                .factories
                .get(id)
                .is_some_and(|factory| registration.ptr_eq(&factory.registration()))
            {
                return Err(PrepareError::RegistrationChanged(id));
            }
        }
        Ok(scope)
    }

    fn prepare_selection(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
        snapshot: Option<&RegistrySnapshot>,
        cancellation: Option<PreparationAttempt>,
    ) -> Result<Prepared, PrepareError> {
        let (selection, preparation) = self.reserve_selection(scope, selected, snapshot)?;
        self.prepare_plan(scope, selection, preparation, cancellation)
    }

    pub(super) fn reserve_selection(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
        snapshot: Option<&RegistrySnapshot>,
    ) -> Result<(ResolvedSelection, Preparation), PrepareError> {
        let selection = Self::resolve_selection(&self.registered_components(), selected)?;
        let preparation = {
            let mut state = self.core.state.lock().expect("kernel state");
            if let Some(snapshot) = snapshot
                && !state
                    .scopes
                    .get(scope)
                    .is_some_and(|scope| scope.matches_registry(snapshot))
            {
                return Err(PrepareError::StaleRegistry);
            }
            self.reserve_preparation(&mut state, scope, &selection, None)?
        };
        Ok((selection, preparation))
    }

    pub(super) fn reserve_preparation(
        &self,
        state: &mut State,
        name: &str,
        selection: &ResolvedSelection,
        availability: Option<AvailabilityBasis>,
    ) -> Result<Preparation, PrepareError> {
        self.check_registration(selection)?;
        if let Some(scope) = state.scopes.get(name) {
            scope.check_open(name)?;
            if selection.managed.is_none()
                && scope.active.as_ref().is_some_and(|g| g.managed.is_some())
            {
                return Err(PrepareError::InvalidTarget(
                    "use set_target for a managed scope".into(),
                ));
            }
            if let Some(id) = scope.unavailable(&selection.plan) {
                return Err(PrepareError::Unavailable(id));
            }
            let limit = scope.limits.preparations.get();
            if scope.preparing == limit {
                return Err(PrepareError::ScopePreparationLimit {
                    scope: name.to_owned(),
                    limit,
                });
            }
        }
        if state.preparing == self.core.preparation_limit {
            return Err(PrepareError::PreparationLimit(self.core.preparation_limit));
        }
        let scope = state.scope_or_insert(name, self.core.scope_limit)?;
        scope.preparations_issued = scope
            .preparations_issued
            .checked_add(1)
            .ok_or(PrepareError::PreparationExhausted)?;
        scope.preparing += 1;
        let components: Vec<_> = selection.factories.keys().copied().collect();
        for &id in &components {
            *scope.preparing_components.entry(id).or_default() += 1;
        }
        let mut ancestors = Vec::new();
        let mut parent = selection.managed.as_ref().and_then(|m| m.parent.as_ref());
        let parent_scope = parent.map(|p| {
            (
                p.generation.scope.clone(),
                Arc::downgrade(&p.generation.task_pool),
            )
        });
        while let Some(view) = parent {
            ancestors.push(view.epoch.clone());
            parent = view.generation.bindings.parent.as_ref();
        }
        if let Some(managed) = &selection.managed {
            scope
                .catalog_watches
                .insert(scope.preparations_issued, managed.catalog_keys());
        }
        let permit = PreparationPermit {
            managed: selection.managed.is_some(),
            published: false,
            parent_scope,
            ancestors,
            state: Arc::downgrade(&self.core.state),
            scope: name.to_owned(),
            serial: scope.preparations_issued,
            components,
        };
        let availability = availability
            .unwrap_or_else(|| scope.availability.capture(selection.plan.startup_order()));
        let preparation = scope.preparation(selection, availability, permit);
        state.preparing += 1;
        Ok(preparation)
    }
}

impl Scope {
    fn preparation(
        &self,
        selection: &ResolvedSelection,
        availability: AvailabilityBasis,
        permit: PreparationPermit,
    ) -> Preparation {
        let mut resources =
            Resources::new(selection.plan.startup_order().to_vec(), &selection.plan);
        if let Some(parent) = selection.managed.as_ref().and_then(|m| m.parent.as_ref()) {
            resources.inherit(parent, &selection.plan);
        }
        if let Some(previous) = &self.active {
            let activity = previous.gate.state.lock().expect("call gate");
            let previous_resources = previous.resources.lock().expect("assembly resources");
            resources.reuse(
                previous_resources.as_ref().expect("active resources"),
                &selection.plan,
                &previous.plan,
                &activity.withdrawn,
                &selection.configurations,
            );
        }
        Preparation {
            base_revision: self.revision(),
            availability,
            resources,
            task_pool: self.task_pool.clone(),
            instance_quota: self.instance_quota.clone(),
            permit,
            retain: Vec::new(),
        }
    }

    pub(super) fn matches_selection(&self, selection: &ResolvedSelection) -> bool {
        self.active
            .as_ref()
            .map_or(selection.plan.startup_order().is_empty(), |current| {
                let activity = current.gate.state.lock().expect("call gate");
                activity.withdrawn.is_empty()
                    && current.plan == selection.plan
                    && current
                        .resources
                        .lock()
                        .expect("assembly resources")
                        .as_ref()
                        .expect("active resources")
                        .matches_configurations(&selection.configurations)
            })
    }

    pub(super) fn changes(&self, selection: &ResolvedSelection) -> Vec<ComponentChange> {
        let Some(current) = &self.active else {
            return selection
                .plan
                .startup_order()
                .iter()
                .copied()
                .map(ComponentChange::Start)
                .collect();
        };
        let activity = current.gate.state.lock().expect("call gate");
        let resources = current.resources.lock().expect("assembly resources");
        resources
            .as_ref()
            .expect("active resources")
            .changes(
                &selection.plan,
                &current.plan,
                &activity.withdrawn,
                &selection.configurations,
            )
            .collect()
    }
}

impl Drop for PreparationPermit {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let (removed, local, parent, ready) = {
            let mut state = state.lock().expect("kernel state");
            state.preparing -= 1;
            let scope = state.scopes.get_mut(&self.scope).expect("reserved scope");
            scope.preparing -= 1;
            scope.catalog_watches.remove(&self.serial);
            for id in &self.components {
                let held = scope
                    .preparing_components
                    .get_mut(id)
                    .expect("reserved component");
                *held -= 1;
                if *held == 0 {
                    scope.preparing_components.remove(id);
                }
            }
            let removed = if !scope.explicitly_opened
                && scope.phase == ScopePhase::Open
                && scope.preparing == 0
                && scope.active.is_none()
                && scope.availability.usable().is_none()
            {
                state.scopes.remove(&self.scope)
            } else {
                None
            };
            // A rejected or cancelled candidate can be the last owner of
            // reused instances and of a parent view. Wake both after releasing
            // the lock. The successful path collects after publishing the tree.
            let mut local = None;
            let mut parent = None;
            if !self.published {
                local = state.auto_sweep(&self.scope);
                if let Some((name, pool)) = &self.parent_scope
                    && state
                        .scopes
                        .get(name)
                        .is_some_and(|s| pool.ptr_eq(&Arc::downgrade(&s.task_pool)))
                {
                    parent = state.auto_sweep(name);
                }
            }
            (removed, local, parent, state.capacity_recoveries())
        };
        drop(removed);
        for sweep in local.into_iter().chain(parent) {
            sweep.start();
        }
        for recovery in ready {
            recovery.run();
        }
    }
}
