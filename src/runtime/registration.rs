//! Registry snapshots and atomic changes to the set of available factories.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::{Kernel, PrepareError, ResolvedSelection, Scope, poll_synchronous};

use crate::message::WakeBatch;
use crate::{AssemblyError, Catalog, ComponentBatch, Plan, UnregisterError};

impl Kernel {
    /// Read a stable snapshot of the component declarations currently registered.
    pub fn catalog(&self) -> Arc<Catalog> {
        self.core
            .components
            .read()
            .expect("component registry")
            .catalog
            .clone()
    }

    /// Whether a late registration inherits mandatory service admission.
    /// This policy is immutable after the builder is consumed.
    #[cfg(feature = "scheduling")]
    pub fn requires_service_channels(&self) -> bool {
        self.core.channels.require_channel
    }

    /// Publish all declarations and factories in one update. Previously
    /// registered component IDs and contracts retain their original meaning.
    pub fn register_components(&self, added: ComponentBatch) -> Result<(), AssemblyError> {
        poll_synchronous(self.install_components(added, false))
    }

    /// Publish factories and allow waiting targets to run asynchronous startup.
    pub async fn register_components_async(
        &self,
        added: ComponentBatch,
    ) -> Result<(), AssemblyError> {
        self.install_components(added, true).await
    }

    async fn install_components(
        &self,
        added: ComponentBatch,
        allow_async: bool,
    ) -> Result<(), AssemblyError> {
        if added.factories.is_empty() {
            return Ok(());
        }
        let changed = added.factories.keys().copied().collect();
        {
            let mut wakes = WakeBatch::default();
            let mut state = self.core.state.lock().expect("kernel state");
            let mut components = self.core.components.write().expect("component registry");
            let merged = components.merged(&added)?;
            *components = Arc::new(merged);
            state.invalidate_catalog(&changed, &mut wakes);
        }
        self.registered_targets(&changed, allow_async).await;
        Ok(())
    }

    /// Remove a batch after all scopes release its components. Canonical
    /// interface and topic types remain valid for existing readers.
    pub fn unregister_components(&self, selected: &[&str]) -> Result<(), UnregisterError> {
        poll_synchronous(self.remove_components(selected, false))
    }

    /// Remove registrations and refresh any waiting asynchronous targets.
    pub async fn unregister_components_async(
        &self,
        selected: &[&str],
    ) -> Result<(), UnregisterError> {
        self.remove_components(selected, true).await
    }

    async fn remove_components(
        &self,
        selected: &[&str],
        allow_async: bool,
    ) -> Result<(), UnregisterError> {
        if selected.is_empty() {
            return Ok(());
        }
        let (previous, removed) = {
            let mut wakes = WakeBatch::default();
            let mut state = self.core.state.lock().expect("kernel state");
            let mut components = self.core.components.write().expect("component registry");
            let removed: BTreeSet<_> = selected
                .iter()
                .map(|&id| {
                    components
                        .catalog
                        .manifest(id)
                        .map(|manifest| manifest.id)
                        .ok_or_else(|| UnregisterError::UnknownComponent(id.to_owned()))
                })
                .collect::<Result<_, _>>()?;
            for (name, scope) in &state.scopes {
                if let Some(&component) = removed.iter().find(|&&id| scope.holds_component(id)) {
                    return Err(UnregisterError::InUse {
                        scope: name.clone(),
                        component,
                    });
                }
            }
            let replacement = Arc::new(components.without(&removed));
            for scope in state.scopes.values_mut() {
                scope.availability.forget_components(&removed);
                // Outstanding complete reports may describe the removed registration.
                scope.observations_applied = scope.observations_issued;
            }
            state.invalidate_catalog(&removed, &mut wakes);
            (std::mem::replace(&mut *components, replacement), removed)
        };
        drop(previous);
        self.registered_targets(&removed, allow_async).await;
        Ok(())
    }

    pub(super) fn registered_components(&self) -> Arc<ComponentBatch> {
        // Retain metadata for preparation without holding the registry lock across callbacks.
        self.core
            .components
            .read()
            .expect("component registry")
            .clone()
    }

    pub fn plan(&self, selected: &[&str]) -> Result<Plan, AssemblyError> {
        self.catalog().plan(selected)
    }

    /// The required Rust configuration type, reported as a diagnostic name.
    pub fn configuration_type(&self, component: &str) -> Option<&'static str> {
        self.core
            .components
            .read()
            .expect("component registry")
            .factories
            .get(component)?
            .configuration
            .map(|kind| kind.name)
    }

    // Called with the state lock held, so removal cannot race a successful check.
    pub(super) fn check_registration(
        &self,
        selection: &ResolvedSelection,
    ) -> Result<(), PrepareError> {
        let components = self.core.components.read().expect("component registry");
        for (&id, factory) in &selection.factories {
            if !components
                .factories
                .get(id)
                .is_some_and(|registered| registered.same_registration(factory))
            {
                return Err(PrepareError::RegistrationChanged(id));
            }
        }
        Ok(())
    }
}

impl Scope {
    fn holds_component(&self, id: &str) -> bool {
        self.preparing_components.contains_key(id)
            || self
                .active
                .iter()
                .chain(self.retired.iter().map(|retired| &retired.generation))
                .any(|generation| generation.plan.dependencies(id).is_some())
    }
}
