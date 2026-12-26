mod control;
pub(crate) mod profile;
use dylib_loader::{
    Artifact, DylibLoader,
    services::{Contracts, Deployment, Description, Registered, Replacement},
};
use plugin_sdk::{
    Result,
    host::{self, Kernel, PluginBatch, Target},
};
use profile::{GroupBinding, PluginSource, Profile, approved};
use serde_json::Value;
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
    discover: Option<Vec<String>>,
    legacy: bool,
}

/// Snapshot for embedders. Selection does not imply dependency readiness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostStatus {
    pub selected: Vec<&'static str>,
    pub loaded: usize,
    pub unmapped: u64,
}

/// A successful selection or replacement. The fast path may update just
/// one provider without publishing a new assembly revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadResult {
    pub selected: &'static str,
    pub replaced: bool,
    pub revision: Option<u64>,
}

/// Owns the kernel, the in-process loader and one profile's assembly.
/// Complete lifecycle operations before dropping the host or its executor.
#[must_use = "call shutdown().await before shutting down the Tokio runtime"]
pub struct Host {
    kernel: Kernel,
    loader: DylibLoader,
    contracts: Contracts,
    source: Option<PluginSource>,
    stopped: bool,
    registered: BTreeMap<&'static str, Enrollment>,
    active: BTreeMap<&'static str, Selected>,
}
impl Host {
    fn new(
        kernel: Kernel,
        loader: DylibLoader,
        contracts: Contracts,
        source: Option<PluginSource>,
    ) -> Self {
        Self {
            kernel,
            loader,
            contracts,
            source,
            stopped: false,
            registered: BTreeMap::new(),
            active: BTreeMap::new(),
        }
    }

    fn scope(&self) -> &str {
        self.source
            .as_ref()
            .map_or("default", |s| s.profile.as_str())
    }

    /// Start on the calling Tokio runtime with timers enabled. Without an
    /// explicit source, startup never scans for plugins or reads a profile.
    pub async fn start(source: Option<PluginSource>) -> Result<Self> {
        // Keep the recursive activation futures inside this crate. Erasure
        // happens on image changes only, never on ordinary service calls.
        let activation: std::pin::Pin<Box<dyn Future<Output = Result<Self>> + Send>> =
            Box::pin(Self::initialize(source));
        activation.await
    }

    fn initial_contracts() -> Result<Contracts> {
        let contracts = Contracts::new();
        #[cfg(feature = "examples")]
        let contracts = control::with_example_contracts(contracts)?;
        Ok(contracts
            .with_incremental_services()
            .with_incremental_events())
    }

    /// Project a declaration into the same manifest used by a running host.
    /// This path never maps a library or calls a plugin.
    pub fn package_manifest(package: &str, declaration: Value) -> Result<Value> {
        let description: Description = serde_json::from_value(declaration)?;
        let id = profile::slot(&description.name)?;
        Self::initial_contracts()?.preview(id, description, &[], Some(&[]), package, "0.1.0")
    }

    async fn initialize(source: Option<PluginSource>) -> Result<Self> {
        let contracts = Self::initial_contracts()?;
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
            return Ok(Self::new(builder.build(), loader, contracts, None));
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
                let plugin = entry.resolve(&contracts, id, &approval)?;
                let enrollment = Enrollment {
                    discover: entry.grants(&approval).map(<[String]>::to_vec),
                    legacy: approval.contracts.is_none(),
                    description: approval.description,
                    registration: plugin.register_async(&mut builder, &loader)?,
                };
                initial.push((id, name.clone(), image, enrollment));
            }
        }
        let mut runtime = Self::new(builder.build(), loader, contracts, Some(source));
        let mut next = BTreeMap::new();
        for (id, name, image, enrollment) in initial {
            let deployment = enrollment
                .registration
                .select(runtime.scope(), image.clone());
            let deployment = Arc::new(profile.0[id].apply_groups(deployment)?);
            runtime.registered.insert(id, enrollment);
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

    /// Withdraw all selections and await managed cleanup. Once stopped, the
    /// host cannot admit more images. Repeated shutdowns are harmless.
    pub async fn shutdown(&mut self) -> Result<()> {
        if !self.stopped {
            self.commit(BTreeMap::new()).await?;
            self.stopped = true;
        }
        Ok(())
    }

    /// Get selection and image counts without polling the console or procfs.
    pub fn status(&self) -> HostStatus {
        let report = self.loader.report();
        HostStatus {
            selected: self.active.keys().copied().collect(),
            loaded: report.live.len(),
            unmapped: report.unmapped,
        }
    }

    /// Discover ready services from the incremental contract catalog.
    pub fn services(&self) -> Vec<crate::ServiceDescription> {
        self.contracts.services(&self.kernel, self.scope())
    }

    /// Invoke a service as the trusted host, with the same timeout and
    /// retirement checks as the operator console. Plugin code uses its ctx.
    pub async fn call(&self, key: &str, method: &str, input: Value) -> Result<Value> {
        let result = tokio::time::timeout(
            LIMIT,
            self.contracts
                .call(&self.kernel, self.scope(), key, method, input),
        )
        .await;
        if self.active.values().any(|v| v.owner.is_some()) {
            self.collect().await?;
        }
        result?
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
        let result = self.kernel.set_target_async(self.scope(), target).await;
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
            if let Some(view) = self.kernel.registry(self.scope()) {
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

    /// Select an approved local image by artifact name. The profile must
    /// admit the plugin ID. A failed candidate is never used as a fallback.
    /// Await to completion: retirement errors may occur after publication.
    pub async fn load(&mut self, name: &str) -> Result<LoadResult> {
        let activation: std::pin::Pin<Box<dyn Future<Output = Result<LoadResult>> + Send + '_>> =
            Box::pin(self.select_image(name));
        activation.await
    }

    async fn select_image(&mut self, name: &str) -> Result<LoadResult> {
        if self.stopped {
            return Err("host already stopped".into());
        }
        let source = self
            .source
            .as_ref()
            .ok_or("no plugin directory configured")?;
        let scope = source.profile.as_str();
        let approval = approved(&source.directory, name)?;
        let profile = Profile::read(&source.directory, &source.profile)?;
        let id = profile.slot(&approval.description.name)?;
        let row = &profile.0[id];
        let image = approval.artifact(&source.directory, name, row.config.as_ref())?;
        let discover = row.grants(&approval);
        let legacy = approval.contracts.is_none();
        let owner = row.owner.as_deref().map(|v| profile.slot(v)).transpose()?;
        let mut staged = None;
        let mut first = None;
        if let Some(existing) = self.registered.get(id) {
            // Reinstalling an identical image may add metadata for explicit
            // contracts without changing a single effective client binding.
            let compiled = approval.contracts.as_deref().unwrap_or_default();
            let mode_changed = legacy != existing.legacy
                && discover.is_some_and(|names| !names.is_empty())
                && (self.active.get(id).is_none_or(|s| {
                    s.image != image || s.groups != row.groups || s.owner != owner
                }) || !existing
                    .registration
                    .matches_clients(compiled, discover.unwrap_or_default())?);
            if existing.discover.as_deref() != discover || mode_changed {
                return Err(
                    "discovery grants changed; remove the plugin before reloading it".into(),
                );
            }
            if approval.description != existing.description {
                self.contracts
                    .validate_replacement(id, approval.description)?;
                return Err(
                    "incompatible plugin interface; review the new declaration first".into(),
                );
            }
            // An unchanged declaration may still hide a changed client type,
            // even when the profile disables all undeclared service lookups.
            existing.registration.validate_clients(compiled)?;
        } else {
            let catalog = self.contracts.staged();
            let plugin = row.resolve(&catalog, id, &approval)?;
            let mut batch = PluginBatch::new();
            let registration = plugin.register_async(&mut batch, &self.loader)?;
            first = Some(row.apply_groups(registration.select(scope, image.clone()))?);
            batch.install_async(&self.kernel).await?;
            self.registered.insert(
                id,
                Enrollment {
                    description: approval.description,
                    registration,
                    discover: discover.map(<[String]>::to_vec),
                    legacy,
                },
            );
            staged = Some(catalog);
        }
        let replaced = self.active.contains_key(id);
        let deployment = if let Some(first) = first {
            first
        } else if let Some(selected) = self.active.get_mut(id) {
            // Compare the full artifact, including the configuration format.
            // The legacy text alone cannot distinguish e.g. 123 from "123".
            // Identical intent is a no-op even with a missing dependency.
            let same_image = selected.image == image;
            let replacement = if selected.groups != row.groups
                || selected.owner != owner
                || (owner.is_some() && !same_image)
            {
                Replacement::Target(
                    self.registered[id]
                        .registration
                        .select(scope, image.clone()),
                )
            } else if same_image {
                Replacement::Applied(false)
            } else {
                selected.deployment.replace_or_select(image.clone()).await?
            };
            match replacement {
                Replacement::Applied(changed) => {
                    selected.name = name.into();
                    selected.image = image;
                    self.collect().await?;
                    return Ok(LoadResult {
                        selected: id,
                        replaced: changed,
                        revision: None,
                    });
                }
                Replacement::Target(deployment) => row.apply_groups(deployment)?,
            }
        } else {
            row.apply_groups(
                self.registered[id]
                    .registration
                    .select(scope, image.clone()),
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
        Ok(LoadResult {
            selected: id,
            replaced,
            revision: Some(revision),
        })
    }

    /// Withdraw a selected plugin ID and return the new assembly revision.
    pub async fn remove(&mut self, id: &str) -> Result<u64> {
        // An operator must still be able to remove an already selected ID
        // after deleting it from the admission list.
        let (&id, _) = self.active.get_key_value(id).ok_or("plugin not selected")?;
        let mut next = self.active.clone();
        next.remove(id).ok_or("plugin not selected")?;
        let revision = self.commit(next).await?;
        self.kernel.unregister_components_async(&[id]).await?;
        self.registered.remove(id);
        Ok(revision)
    }
}
