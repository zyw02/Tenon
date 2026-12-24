//! The scope's complete set of components and ordered Agent bindings.
use std::collections::BTreeSet;

use aios_kernel::{
    AssemblyPreview, Catalog, ComponentChange, ComponentSelection, Kernel, RegistrySnapshot,
    ScopeLimits, Service, Target,
};

use crate::delegation;
use crate::gateway_lifecycle::{self, GatewayLifecycleSlot};
use crate::{
    ContextEngine, Control, Coordinator, Delegation, Hooks, Loop, MODEL_HISTORY_COMPONENT,
    ModelHistory, Policy, Result, SessionArchive, SessionManager, Tool, ToolCatalog, ToolExecutor,
};

#[derive(Clone, Copy)]
pub struct Binding {
    pub component: &'static str,
    pub address: &'static str,
}

pub struct AgentLayout<'a> {
    pub driver: Binding,
    pub tools: &'a [Binding],
    pub hooks: &'a [Binding],
    pub context_engine: Option<Binding>,
    /// Context, model, ledger and any optional components specific to a product.
    pub base: &'a [ComponentSelection<'a>],
}

impl Binding {
    fn exports<S: Service>(self, catalog: &Catalog) -> Result<()> {
        let valid = catalog.manifest(self.component).is_some_and(|manifest| {
            manifest
                .exports
                .iter()
                .any(|export| export.id() == S::ID && export.key().name == Some(self.address))
        });
        if !valid {
            return Err(format!(
                "{} does not export {} at {}",
                self.component,
                S::ID,
                self.address
            )
            .into());
        }
        Ok(())
    }
}

impl<'a> AgentLayout<'a> {
    fn selections(
        &self,
        catalog: &Catalog,
        controls: &[Binding],
        archive: Option<Binding>,
        select: impl Fn(&'static str) -> ComponentSelection<'static>,
    ) -> Result<Vec<ComponentSelection<'a>>> {
        self.driver.exports::<Loop>(catalog)?;
        for tool in self.tools {
            tool.exports::<ToolCatalog>(catalog)?;
            tool.exports::<Tool>(catalog)?;
        }
        for hook in self.hooks {
            hook.exports::<Hooks>(catalog)?;
        }
        for control in controls {
            control.exports::<Control>(catalog)?;
        }
        if let Some(engine) = self.context_engine {
            engine.exports::<ContextEngine>(catalog)?;
        }
        if let Some(archive) = archive {
            archive.exports::<SessionArchive>(catalog)?;
        }
        let tools: Vec<_> = self
            .tools
            .iter()
            .map(|binding| Some(binding.address))
            .collect();
        let hooks: Vec<_> = self
            .hooks
            .iter()
            .map(|binding| Some(binding.address))
            .collect();
        let engine: Vec<_> = self
            .context_engine
            .iter()
            .map(|binding| Some(binding.address))
            .collect();
        let control_names: Vec<_> = controls
            .iter()
            .map(|binding| Some(binding.address))
            .collect();
        let archive_names: Vec<_> = archive
            .iter()
            .map(|binding| Some(binding.address))
            .collect();
        let mut selected = self.base.to_vec();
        let mut seen: BTreeSet<_> = self.base.iter().map(ComponentSelection::id).collect();
        if seen.len() != self.base.len()
            || !seen.insert("agent-entry")
            || !seen.insert(self.driver.component)
        {
            return Err("duplicate Agent entry or driver in the base selection".into());
        }
        for (service, default) in [
            (ToolExecutor::ID, "agent-tool-executor"),
            (Policy::ID, "agent-tool-policy"),
        ] {
            if !self.base.iter().any(|component| {
                catalog.manifest(component.id()).is_some_and(|manifest| {
                    manifest
                        .exports
                        .iter()
                        .any(|export| export.id() == service && export.key().name.is_none())
                })
            }) {
                selected.push(ComponentSelection::new(default));
            }
        }
        selected.push(
            ComponentSelection::new("agent-entry")
                .bind_dependency::<Loop>(None, Some(self.driver.address))
                .bind_group::<ToolCatalog>("catalogs", &tools)
                .bind_group::<Tool>("tools", &tools)
                .bind_group::<Hooks>("hooks", &hooks)
                .bind_group::<ContextEngine>("context-engine", &engine)
                .bind_group::<Control>("controls", &control_names)
                .bind_group::<SessionArchive>("session-archive", &archive_names),
        );
        selected.push(select(self.driver.component));
        for adapter in self
            .tools
            .iter()
            .chain(self.hooks)
            .chain(&self.context_engine)
            .chain(controls)
            .chain(&archive)
        {
            if seen.insert(adapter.component) {
                selected.push(select(adapter.component));
            }
        }
        for (service, provider) in [
            (GatewayLifecycleSlot::ID, gateway_lifecycle::COMPONENT),
            (Delegation::ID, delegation::COMPONENT),
            (ModelHistory::ID, MODEL_HISTORY_COMPONENT),
        ] {
            if catalog.manifest(provider).is_some()
                && selected.iter().any(|component| {
                    catalog.manifest(component.id()).is_some_and(|manifest| {
                        manifest.imports.iter().any(|import| import.id() == service)
                    })
                })
                && !selected.iter().any(|component| {
                    catalog.manifest(component.id()).is_some_and(|manifest| {
                        manifest
                            .exports
                            .iter()
                            .any(|export| export.id() == service && export.key().name.is_none())
                    })
                })
            {
                selected.push(ComponentSelection::new(provider));
            }
        }
        Ok(selected)
    }

    /// Prepare off the published graph, then commit against the caller's snapshot.
    /// Without an existing scope, use Kernel's initial assembly and conflict checks.
    pub fn apply(
        &self,
        kernel: &Kernel,
        scope: &str,
        base: Option<&RegistrySnapshot>,
    ) -> Result<u64> {
        self.apply_with_controls(kernel, scope, base, &[])
    }

    pub fn apply_with_controls(
        &self,
        kernel: &Kernel,
        scope: &str,
        base: Option<&RegistrySnapshot>,
        controls: &[Binding],
    ) -> Result<u64> {
        self.apply_with_controls_and_archive(kernel, scope, base, controls, None)
    }

    pub fn apply_with_controls_and_archive(
        &self,
        kernel: &Kernel,
        scope: &str,
        base: Option<&RegistrySnapshot>,
        controls: &[Binding],
        archive: Option<Binding>,
    ) -> Result<u64> {
        let selected = self.selections(
            &kernel.catalog(),
            controls,
            archive,
            ComponentSelection::new,
        )?;
        Self::apply_preview(kernel, scope, base, &selected, |base, selected| {
            Ok(kernel.preview_configured_at(base, selected)?)
        })
    }

    /// Select an immutable code image once per component, before binding its
    /// slots. This keeps the worker's Loop routes and the session owner checks.
    #[cfg(feature = "code-update")]
    pub fn apply_with_code(
        &self,
        kernel: &Kernel,
        scope: &str,
        base: Option<&RegistrySnapshot>,
        controls: &[Binding],
        archive: Option<Binding>,
        code: &crate::code_update::Versions,
    ) -> Result<u64> {
        let selected =
            self.selections(&kernel.catalog(), controls, archive, |id| code.select(id))?;
        Self::apply_preview(kernel, scope, base, &selected, |base, selected| {
            Ok(kernel.preview_configured_at(base, selected)?)
        })
    }

    /// Delegate child activation and customize service calls without changing
    /// the selected Agent roots or surrendering the session owner checks.
    pub fn apply_with_extensions(
        &self,
        kernel: &Kernel,
        scope: &str,
        base: Option<&RegistrySnapshot>,
        controls: &[Binding],
        archive: Option<Binding>,
        configure: impl FnOnce(Target) -> Target,
    ) -> Result<u64> {
        let selected = self.selections(
            &kernel.catalog(),
            controls,
            archive,
            ComponentSelection::new,
        )?;
        Self::apply_preview(kernel, scope, base, &selected, |base, selected| {
            Ok(kernel.preview_extended_at(base, selected, configure)?)
        })
    }

    fn apply_preview(
        kernel: &Kernel,
        scope: &str,
        base: Option<&RegistrySnapshot>,
        selections: &[ComponentSelection<'_>],
        preview: impl FnOnce(&RegistrySnapshot, &[ComponentSelection<'_>]) -> Result<AssemblyPreview>,
    ) -> Result<u64> {
        let initial;
        let base = match base {
            Some(base) if base.scope() == scope => base,
            Some(_) => return Err("assembly snapshot belongs to another Agent scope".into()),
            None => {
                kernel.open_scope(scope, ScopeLimits::default())?;
                initial = kernel.registry(scope).ok_or("new Agent scope was closed")?;
                if initial.revision() != 0 {
                    return Err("new Agent scope was changed before its initial assembly".into());
                }
                &initial
            }
        };
        let candidate = preview(base, selections)?;
        for existing in &base.services {
            let binding = &existing.binding;
            if binding.name.is_none()
                && [SessionManager::ID, Coordinator::ID].contains(&binding.service)
                && !candidate
                    .changes()
                    .contains(&ComponentChange::Retain(binding.provider))
            {
                return Err(
                    "replacing a session owner requires an explicit session migration".into(),
                );
            }
        }
        let owners: Vec<_> = candidate
            .plan()
            .bindings()
            .filter(|binding| {
                binding.name.is_none()
                    && [SessionManager::ID, Coordinator::ID].contains(&binding.service)
            })
            .map(|binding| binding.provider)
            .collect();
        Ok(kernel.commit_target_preview_preserving(candidate, &owners)?)
    }
}
