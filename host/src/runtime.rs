pub(crate) mod console;
pub(crate) mod profile;
use plugin_dylib_host::{
    Artifact, Host as DylibLoader,
    services::{Contracts, Deployment, Description, Registered, Replacement},
};
use plugin_sdk::{
    Result,
    host::{self, Kernel, PluginBatch, Target},
};
use profile::{GroupBinding, Profile, Source, approved};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

const LIMIT: Duration = Duration::from_secs(5);
#[derive(Clone)]
struct Selected {
    name: String,
    image: Artifact,
    deployment: Arc<Deployment>,
    groups: Vec<GroupBinding>,
    owner: Option<&'static str>,
}
struct Enrollment {
    description: Description,
    registration: Registered,
    discover: Vec<String>,
}
pub(crate) struct Runtime<'profile> {
    kernel: Kernel,
    loader: DylibLoader,
    contracts: Contracts,
    scope: &'profile str,
    registered: BTreeMap<&'static str, Enrollment>,
    active: BTreeMap<&'static str, Selected>,
}
impl<'profile> Runtime<'profile> {
    fn new(
        kernel: Kernel,
        loader: DylibLoader,
        contracts: Contracts,
        scope: &'profile str,
    ) -> Self {
        Self {
            kernel,
            loader,
            contracts,
            scope,
            registered: BTreeMap::new(),
            active: BTreeMap::new(),
        }
    }
    pub(crate) async fn start(source: Option<&'profile Source>) -> Result<Self> {
        // Changing the control interface must not change the scope or contracts.
        let scope = source.map_or("default", |s| s.profile.as_str());
        let contracts = Contracts::new();
        #[cfg(feature = "examples")]
        let contracts = console::with_example_contracts(contracts)?;
        let contracts = contracts
            .with_incremental_services()
            .with_incremental_events();
        let loader =
            DylibLoader::new(64 * 1024 * 1024, 4, LIMIT)?.with_shared_runtime(1.try_into()?);
        let mut builder = host::builder();
        // Use the application's executor. Timers share the plugin's existing
        // limits and are cancelled along with its other tasks.
        builder.async_task_executor(|job| {
            tokio::spawn(job);
        });
        // Empty startup never reads a profile or searches the working directory.
        let Some(source) = source else {
            return Ok(Self::new(builder.build(), loader, contracts, scope));
        };
        let directory = &source.directory;
        let profile = Profile::read(directory, &source.profile)?;
        let mut initial = Vec::new();
        for (id, entry) in &profile.0 {
            let id = profile.slot(id)?;
            if let Some(value) = &entry.scheduling {
                builder.service_channel(id, plugin_sdk::policy::product(value)?);
            }
            if !entry.disabled {
                let name = &entry.name;
                let approval = approved(directory, name)?;
                let image = approval.artifact(directory, name, entry.config.as_ref())?;
                let plugin = contracts
                    .resolve(id, approval.description.clone())?
                    .allow_discovery(&entry.discover)?;
                let registration = plugin.register_async(&mut builder, &loader)?;
                initial.push((id, name.clone(), image, approval.description, registration));
            }
        }
        let mut runtime = Self::new(builder.build(), loader, contracts, scope);
        let mut next = BTreeMap::new();
        for (id, name, image, description, registration) in initial {
            let deployment =
                Arc::new(profile.0[id].apply_groups(registration.select(scope, image.clone()))?);
            runtime.registered.insert(
                id,
                Enrollment {
                    description,
                    registration,
                    discover: profile.0[id].discover.clone(),
                },
            );
            next.insert(
                id,
                Selected {
                    name,
                    image,
                    deployment,
                    groups: profile.0[id].groups.clone(),
                    owner: profile.0[id]
                        .owner
                        .as_deref()
                        .map(|v| profile.slot(v))
                        .transpose()?,
                },
            );
        }
        if !next.is_empty() {
            runtime.commit(next).await?;
        }
        Ok(runtime)
    }
    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.commit(BTreeMap::new()).await?;
        Ok(())
    }
    pub(crate) fn summary(&self, state: &str) -> Value {
        let report = self.loader.report();
        json!({"state": state, "pid":std::process::id(), "selected": self.active.keys().collect::<Vec<_>>(),
               "loaded":report.live.len(), "unmapped":report.unmapped})
    }
    async fn commit(&mut self, next: BTreeMap<&'static str, Selected>) -> Result<u64> {
        let chosen = next
            .values()
            .filter(|a| a.owner.is_none())
            .map(|a| a.deployment.selection())
            .collect::<Vec<_>>();
        let mut target = Target::new(&chosen);
        // The operator may load a child first, or remove an ancestor while
        // the child is still selected. Never promote an orphan to a root.
        'grants: for selected in next.values() {
            let Some(owner) = selected.owner else {
                continue;
            };
            let mut current = Some(owner);
            let mut seen = BTreeSet::new();
            while let Some(id) = current {
                if !seen.insert(id) {
                    return Err("child owner cycle".into());
                }
                let Some(parent) = next.get(id) else {
                    continue 'grants;
                };
                current = parent.owner;
            }
            target = target.allow_child(owner, selected.deployment.selection());
        }
        let result = self.kernel.set_target_async(self.scope, target).await;
        if matches!(
            result,
            Ok(_)
                | Err(host::ReconcileError::Reclamation {
                    published: true,
                    ..
                })
        ) {
            self.active = next;
        }
        self.collect().await?;
        Ok(result?.revision)
    }
    async fn collect(&self) -> Result<()> {
        // A cancelled timer may still own the old image until the executor
        // polls it. Wait on the kernel notification, never spin or sleep.
        let retired = tokio::time::timeout(LIMIT, async {
            if let Some(view) = self.kernel.registry(self.scope) {
                self.kernel.wait_retired_work(&view).await?;
            }
            Result::Ok(self.kernel.collect_retired_async().await)
        })
        .await??;
        if self
            .loader
            .report()
            .live
            .iter()
            .any(|entry| entry.quarantine.is_some())
        {
            return Err("restart_required: image quarantined".into());
        }
        if retired.pending != 0
            || retired
                .cleaned
                .iter()
                .any(|r| !r.failures.is_empty() || !r.task_failures.is_empty())
        {
            return Err(format!("retirement incomplete, inspect status: {retired:?}").into());
        }
        Ok(())
    }
    async fn load(&mut self, source: &Source, name: &str) -> Result<Value> {
        let approval = approved(&source.directory, name)?;
        let profile = Profile::read(&source.directory, &source.profile)?;
        let id = profile.slot(&approval.description.name)?;
        let image = approval.artifact(&source.directory, name, profile.0[id].config.as_ref())?;
        let description = approval.description;
        let discover = &profile.0[id].discover;
        let row = &profile.0[id];
        let owner = row.owner.as_deref().map(|v| profile.slot(v)).transpose()?;
        let mut staged = None;
        let mut first = None;
        if let Some(existing) = self.registered.get(id) {
            if &existing.discover != discover {
                return Err(
                    "discovery grants changed; remove the plugin before reloading it".into(),
                );
            }
            if description != existing.description {
                self.contracts.validate_replacement(id, description)?;
                return Err(
                    "incompatible plugin interface; review the new declaration first".into(),
                );
            }
        } else {
            let catalog = self.contracts.staged();
            let plugin = catalog
                .resolve(id, description.clone())?
                .allow_discovery(discover)?;
            let mut batch = PluginBatch::new();
            let registration = plugin.register_async(&mut batch, &self.loader)?;
            first = Some(row.apply_groups(registration.select(self.scope, image.clone()))?);
            batch.install_async(&self.kernel).await?;
            self.registered.insert(
                id,
                Enrollment {
                    description,
                    registration,
                    discover: discover.clone(),
                },
            );
            staged = Some(catalog);
        }
        let replaced = self.active.contains_key(id);
        let deployment = if let Some(first) = first {
            first
        } else if let Some(selected) = self.active.get_mut(id) {
            // A repeated desired state is a no-op even while its required
            // dependency is missing. There is no active service to edit yet.
            let replacement = if selected.groups != row.groups
                || selected.owner != owner
                || (owner.is_some() && selected.image != image)
            {
                Replacement::Target(
                    self.registered[id]
                        .registration
                        .select(self.scope, image.clone()),
                )
            } else if selected.image == image {
                Replacement::Applied(false)
            } else {
                selected.deployment.replace_or_select(image.clone()).await?
            };
            match replacement {
                Replacement::Applied(changed) => {
                    selected.name = name.into();
                    selected.image = image;
                    self.collect().await?;
                    return Ok(json!({"replaced":changed,"selected":id,"state":self.status()?}));
                }
                Replacement::Target(deployment) => row.apply_groups(deployment)?,
            }
        } else {
            row.apply_groups(
                self.registered[id]
                    .registration
                    .select(self.scope, image.clone()),
            )?
        };
        let mut next = self.active.clone();
        next.insert(
            id,
            Selected {
                name: name.into(),
                image,
                deployment: Arc::new(deployment),
                groups: row.groups.clone(),
                owner,
            },
        );
        let result = self.commit(next).await;
        if let Some(catalog) = staged {
            // collect() can report a retirement failure after publication.
            // Roll back only if this candidate really was never published.
            if self.active.contains_key(id) {
                self.contracts = catalog;
            } else {
                self.kernel.unregister_components_async(&[id]).await?;
                self.registered.remove(id);
            }
        }
        let revision = result?;
        Ok(json!({"revision":revision,"selected":id,"replaced":replaced,"state":self.status()?}))
    }
    async fn remove(&mut self, id: &str) -> Result<Value> {
        // An operator must still be able to remove an already selected ID
        // after deleting it from the admission list.
        let (&id, _) = self.active.get_key_value(id).ok_or("plugin not selected")?;
        let mut next = self.active.clone();
        next.remove(id).ok_or("plugin not selected")?;
        let revision = self.commit(next).await?;
        self.kernel.unregister_components_async(&[id]).await?;
        self.registered.remove(id);
        Ok(json!({"revision":revision,"removed":id,"state":self.status()?}))
    }
}
