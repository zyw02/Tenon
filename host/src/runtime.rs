mod control;
mod explain;
#[cfg(feature = "bridge")]
mod network;
pub(crate) mod profile;
pub(crate) mod receipts;
mod rules;
pub(crate) mod timeouts;
pub(crate) mod updates;
use dylib_loader::{
    Artifact, DylibLoader,
    services::{Contracts, Deployment, Description, Registered, Replacement},
};
use plugin_sdk::{
    Result,
    host::{self, Kernel, PluginBatch, Target},
};
use profile::{GroupBinding, PluginSource, Profile, approved};
use receipts::{CallReceipt, Failures, Publication, UpdateReceipt, UpdateStage};
use serde_json::Value;
#[cfg(any(feature = "bridge", test))]
use std::time::Duration;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use updates::{Candidate, ImageVersion};

#[derive(Clone)]
struct Selected {
    version: ImageVersion,
    image: Artifact,
    deployment: Arc<Deployment>,
    groups: Vec<GroupBinding>,
    owner: Option<&'static str>,
}
struct Enrollment {
    description: Description,
    registration: Registered,
    discover: Option<Vec<String>>,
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

/// Approved image registrations and their selected profile. This lets an
/// embedded host use the very same profile loader on its existing builder.
pub struct ProfileAssembly {
    source: PluginSource,
    scope: String,
    loader: DylibLoader,
    contracts: Contracts,
    budgets: BTreeMap<&'static str, profile::Budget>,
    registered: BTreeMap<&'static str, Enrollment>,
    active: BTreeMap<&'static str, Selected>,
}

impl ProfileAssembly {
    /// Register approved artifacts without starting a kernel or any image.
    /// The selected Profile and the target kernel scope can have different names.
    pub fn prepare(
        source: PluginSource,
        scope: &str,
        builder: &mut host::KernelBuilder,
        contracts: Contracts,
    ) -> Result<Self> {
        let loader = timeouts::loader()?;
        let profile = Profile::read(&source.directory, &source.profile)?;
        #[cfg(feature = "bridge")]
        if profile.bridge.is_some() {
            return Err("use Host::start to manage a profile's bridge lifetime".into());
        }
        if profile.execution.is_some() {
            return Err("embedded builders own their execution budget, use Host::start for a managed profile".into());
        }
        Self::register(
            source,
            scope,
            builder,
            contracts
                .with_incremental_services()
                .with_incremental_events(),
            loader,
            &profile,
            #[cfg(feature = "bridge")]
            None,
        )
    }

    fn register(
        source: PluginSource,
        scope: &str,
        builder: &mut host::KernelBuilder,
        contracts: Contracts,
        loader: DylibLoader,
        profile: &Profile,
        #[cfg(feature = "bridge")] grants: Option<&network::Grants>,
    ) -> Result<Self> {
        let directory = &source.directory;
        let mut batch = PluginBatch::new();
        let mut channels = Vec::new();
        let mut budgets = BTreeMap::new();
        let mut registered = BTreeMap::new();
        let mut active = BTreeMap::new();
        for (id, entry) in &profile.rows {
            let id = profile.slot(id)?;
            // Disabled providers also reserve their budget for later loads.
            let (budget, channel) = entry.budget()?;
            if let Some(limits) = channel {
                budgets.insert(id, budget);
                channels.push((id, limits));
            }
            if entry.disabled {
                continue;
            }
            let approval = approved(directory, &entry.name)?;
            let version = approval.version(&entry.name);
            let image = approval.artifact(directory, &entry.name, entry.config.as_ref())?;
            let discover = entry.grants(&approval).map(<[String]>::to_vec);
            let plugin = entry.resolve(&contracts, id, &approval)?;
            #[cfg(feature = "bridge")]
            let plugin = match grants {
                Some(grants) => grants.authorize(id, entry, &approval.description, plugin)?,
                None => plugin,
            };
            let registration = plugin.register_async(&mut batch, &loader)?;
            let deployment =
                Arc::new(entry.apply_groups(registration.select(scope, image.clone()))?);
            let owner = entry
                .owner
                .as_deref()
                .map(|v| profile.slot(v))
                .transpose()?;
            registered.insert(
                id,
                Enrollment {
                    description: approval.description,
                    registration,
                    discover,
                },
            );
            active.insert(
                id,
                Selected {
                    version,
                    image,
                    deployment,
                    groups: entry.groups.clone(),
                    owner,
                },
            );
        }
        batch.install_at_boot(builder)?;
        for (id, scheduling) in channels {
            builder.service_channel(id, scheduling);
        }
        Ok(Self {
            source,
            scope: scope.into(),
            loader,
            contracts,
            budgets,
            registered,
            active,
        })
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Combine selected images with resident infrastructure in one commit.
    pub fn target(&self, base: Target) -> Result<Target> {
        selection_target(base, &self.active)
    }
}

fn selection_target(base: Target, next: &BTreeMap<&'static str, Selected>) -> Result<Target> {
    let chosen = next
        .values()
        .filter(|a| a.owner.is_none())
        .map(|a| a.deployment.selection())
        .collect::<Vec<_>>();
    let mut target = base.with_components(&chosen);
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
    Ok(target)
}

// The node owns its Kernel. Never start a second registry, or submit
// image edits behind Bridge's back while a remote catalog is changing.
enum Engine {
    Local(Kernel),
    #[cfg(feature = "bridge")]
    Network(Box<network::Running>),
}

impl std::ops::Deref for Engine {
    type Target = Kernel;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Local(kernel) => kernel,
            #[cfg(feature = "bridge")]
            Self::Network(running) => running.node.kernel(),
        }
    }
}

/// Owns the kernel, the in-process loader and one profile's assembly.
/// Complete lifecycle operations before dropping the host or its executor.
#[must_use = "call shutdown().await before shutting down the Tokio runtime"]
pub struct Host {
    kernel: Engine,
    timeouts: timeouts::Timeouts,
    loader: DylibLoader,
    contracts: Contracts,
    source: Option<PluginSource>,
    execution: Option<profile::Execution>,
    stopped: bool,
    // Some in-place updates publish without changing the assembly revision.
    // Discard all outstanding previews on either publication path.
    plan_nonce: Option<[u8; 32]>,
    observed_cleanup_failure: AtomicU64,
    budgets: BTreeMap<&'static str, profile::Budget>,
    registered: BTreeMap<&'static str, Enrollment>,
    active: BTreeMap<&'static str, Selected>,
}
/// A single read of the startup Profile, before any library is mapped.
/// Embedders can choose an appropriate executor without rereading a changed file.
pub struct HostStartup {
    source: Option<(PluginSource, Profile)>,
    tokio_wait_timer: bool,
}

impl HostStartup {
    pub fn read(source: Option<PluginSource>) -> Result<Self> {
        let source = match source {
            Some(source) => {
                let profile = Profile::read(&source.directory, &source.profile)?;
                Some((source, profile))
            }
            None => None,
        };
        Ok(Self {
            source,
            tokio_wait_timer: false,
        })
    }

    /// Drive finite context sleeps on the Tokio runtime used by `start`.
    /// Keep its time driver running through shutdown. The default shared
    /// kernel timer remains responsible for enforcing request deadlines.
    pub fn with_tokio_wait_timer(mut self) -> Self {
        self.tokio_wait_timer = true;
        self
    }

    /// Synchronous cross-process calls and events need an independent I/O worker.
    pub fn uses_bridge(&self) -> bool {
        #[cfg(feature = "bridge")]
        {
            self.source
                .as_ref()
                .is_some_and(|(_, profile)| profile.bridge.is_some())
        }
        #[cfg(not(feature = "bridge"))]
        {
            false
        }
    }

    /// Activate this exact Profile on the current executor.
    pub async fn start(self) -> Result<Host> {
        // Erasure happens on activation only, never on ordinary service calls.
        let activation: std::pin::Pin<Box<dyn Future<Output = Result<Host>> + Send>> =
            Box::pin(Host::initialize(self));
        activation.await
    }
}

impl Host {
    fn new(
        kernel: Engine,
        loader: DylibLoader,
        contracts: Contracts,
        source: Option<PluginSource>,
        execution: Option<profile::Execution>,
    ) -> Self {
        Self {
            kernel,
            timeouts: timeouts::Timeouts::default(),
            loader,
            contracts,
            source,
            execution,
            stopped: false,
            plan_nonce: None,
            observed_cleanup_failure: AtomicU64::new(0),
            budgets: BTreeMap::new(),
            registered: BTreeMap::new(),
            active: BTreeMap::new(),
        }
    }

    fn scope(&self) -> &str {
        #[cfg(feature = "bridge")]
        if let Engine::Network(running) = &self.kernel {
            return running.node.scope();
        }
        self.source
            .as_ref()
            .map_or("default", |s| s.profile.as_str())
    }

    /// Start on the calling Tokio runtime with timers enabled. Without an
    /// explicit source, startup never scans for plugins or reads a profile.
    pub async fn start(source: Option<PluginSource>) -> Result<Self> {
        HostStartup::read(source)?.start().await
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

    async fn initialize(startup: HostStartup) -> Result<Self> {
        let contracts = Self::initial_contracts()?;
        let loader = timeouts::loader()?;
        let mut builder = host::builder();
        // Use the application's executor. Timers share the plugin's existing
        // limits and are cancelled along with its other tasks.
        builder.async_task_executor(|job| {
            tokio::spawn(job);
        });
        // A later wake may come from the only plugin blocking worker or
        // the clock thread. Neither should run the next synchronous undo.
        let reaper = tokio::runtime::Handle::current();
        builder.reaper_executor(move |job| {
            reaper.spawn_blocking(job);
        });
        if startup.tokio_wait_timer {
            let handle = tokio::runtime::Handle::current();
            builder.wait_timer(move |at| {
                // A plugin may first poll outside the host runtime.
                let _entered = handle.enter();
                tokio::time::sleep_until(at.into())
            });
        }
        // Empty startup never reads a profile or searches the working directory.
        let Some((source, profile)) = startup.source else {
            return Ok(Self::new(
                Engine::Local(builder.build()),
                loader,
                contracts,
                None,
                None,
            ));
        };
        if let Some(execution) = profile.execution {
            builder.blocking_pool(execution.limits()?);
        }
        #[cfg(feature = "bridge")]
        if let Some(spec) = &profile.bridge {
            return network::start(source, &profile, spec, builder, contracts, loader).await;
        }
        let scope = source.profile.clone();
        let prepared = ProfileAssembly::register(
            source,
            &scope,
            &mut builder,
            contracts,
            loader,
            &profile,
            #[cfg(feature = "bridge")]
            None,
        )?;
        let ProfileAssembly {
            source,
            loader,
            contracts,
            budgets,
            registered,
            active: next,
            ..
        } = prepared;
        let mut runtime = Self::new(
            Engine::Local(builder.build()),
            loader,
            contracts,
            Some(source),
            profile.execution,
        );
        runtime.budgets = budgets;
        runtime.registered = registered;
        if !next.is_empty() {
            runtime.commit(next, false).await.failures.check(&runtime)?;
        }
        Ok(runtime)
    }

    /// Withdraw all selections and await managed cleanup. Once stopped, the
    /// host cannot admit more images. Repeated shutdowns are harmless.
    pub async fn shutdown(&mut self) -> Result<()> {
        if !self.stopped {
            #[cfg(feature = "bridge")]
            let close = match &mut self.kernel {
                Engine::Local(_) => Ok(()),
                Engine::Network(running) => running.close().await,
            };
            self.commit(BTreeMap::new(), false)
                .await
                .failures
                .check(self)?;
            self.stopped = true;
            #[cfg(feature = "bridge")]
            close?;
        }
        Ok(())
    }

    /// Prepare a managed operator stop before terminating the process. Signals,
    /// process exit and error cleanup still use shutdown directly.
    pub async fn prepare_planned_stop(&mut self) -> Result<()> {
        #[cfg(feature = "bridge")]
        if let Engine::Network(running) = &self.kernel
            && running.protects_exports()
        {
            running.check_planned_stop()?;
            self.commit(BTreeMap::new(), true)
                .await
                .failures
                .check(self)?;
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

    /// Invoke a service as the trusted host. A completed call keeps its value
    /// even if later collection fails. Use [`Self::call_with_receipt`] to
    /// inspect cleanup separately. Plugin code uses its own context.
    pub async fn call(&self, key: &str, method: &str, input: Value) -> Result<Value> {
        Ok(self.call_with_receipt(key, method, input).await?.0)
    }

    /// As [`Self::call`], with evidence for this call's child publications.
    /// A read or a no-op does not join other calls' retirement waits.
    /// If both fail, [`crate::CallCleanupError`] preserves both causes.
    pub async fn call_with_receipt(
        &self,
        key: &str,
        method: &str,
        input: Value,
    ) -> Result<(Value, CallReceipt)> {
        let request = self.timeouts.call(|options| {
            self.contracts
                .call_with(&self.kernel, self.scope(), key, method, input, options)
        });
        let mut failures = Failures::default();
        if !self.active.values().any(|v| v.owner.is_some()) {
            return failures.finish_call(request.await, false);
        }
        let (result, mut retired) = self.kernel.track_call_retirements(request).await;
        if let Some(release) = retired.take_release() {
            // The last holder may be a peer. Notify the managed reaper
            // even when this call has no retirement of its own.
            release();
        }
        if !retired.published() {
            return failures.finish_call(result, false);
        }
        // Only observe our retirements. Waiting for the worker itself can
        // exceed the budget or include unrelated work in the same sweep.
        let work = async {
            retired.wait().await?;
            Ok(())
        };
        match self.timeouts.collect(work).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.retirement(UpdateStage::Unknown, error),
            Err(expired) => failures.retirement(UpdateStage::Pending, expired.into()),
        }
        if let Some(issue) = retired.failure() {
            // Observers may resume in a different order than the failures.
            // Never replace a peer's acknowledgement with an older one.
            let _ = self.observed_cleanup_failure.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |_| {
                    self.kernel
                        .target_report(self.scope())?
                        .last_reclamation_failure
                        .filter(|latest| latest.revision == issue.revision)
                        .map(|latest| latest.revision)
                },
            );
            failures.reclamation(Some(issue.revision), issue);
        }
        failures.finish_call(result, true)
    }

    // Shutdown and removal also cross the public async boundary. As with
    // start and load, keep the recursive assembly future inside this crate.
    fn commit(
        &mut self,
        next: BTreeMap<&'static str, Selected>,
        planned: bool,
    ) -> std::pin::Pin<Box<dyn Future<Output = Publication> + Send + '_>> {
        Box::pin(async move {
            let mut change = match self.apply_selection(&next, planned).await {
                Ok(report) => Publication::applied(Some(report.revision), true),
                Err(error) => Publication::error(error),
            };
            if change.published() {
                self.plan_nonce = None;
                self.active = next;
            }
            self.collect_into(&mut change.failures).await;
            change
        })
    }

    async fn apply_selection(
        &self,
        next: &BTreeMap<&'static str, Selected>,
        _planned: bool,
    ) -> Result<host::TargetReport> {
        match &self.kernel {
            Engine::Local(kernel) => kernel
                .set_target_async(self.scope(), selection_target(Target::default(), next)?)
                .await
                .map_err(Into::into),
            #[cfg(feature = "bridge")]
            Engine::Network(running) if _planned => running.apply_planned(next).await,
            #[cfg(feature = "bridge")]
            Engine::Network(running) => running.apply(next).await,
        }
    }

    // Exercise the same strict lifecycle check without a new publication.
    #[cfg(test)]
    async fn collect(&self) -> Result<()> {
        let mut failures = Failures::default();
        self.collect_into(&mut failures).await;
        failures.check(self)
    }

    async fn collect_into(&self, failures: &mut Failures) {
        // A cancelled timer may still own the old image until the executor
        // polls it. Wait on the kernel notification, never spin or sleep.
        let work = async {
            let snapshot = self.kernel.registry(self.scope());
            if let Some(view) = &snapshot {
                self.kernel.wait_retired_work(view).await?;
            }
            let mut retired = self.kernel.collect_retired_async().await;
            // Keep a fixed prefix. A peer may be cleaning an earlier revision
            // that still pins the next one. Recollect even after the last wait.
            let through = retired.pending_retirements.iter().map(|r| r.revision).max();
            loop {
                // Save each completed failure before another fallible wait.
                for issue in &retired.cleaned {
                    if !issue.failures.is_empty()
                        || !issue.task_failures.is_empty()
                        || issue.omitted_task_failures != 0
                    {
                        failures.reclamation(
                            (issue.scope == self.scope()).then_some(issue.revision),
                            issue,
                        );
                    }
                }
                let pending = &retired.pending_retirements;
                if retired.pending == 0 && pending.is_empty() {
                    return Result::Ok(());
                }
                let next = pending
                    .iter()
                    .filter(|r| r.scope == self.scope() && Some(r.revision) <= through)
                    .map(|r| r.revision)
                    .min();
                let view = snapshot
                    .as_ref()
                    .filter(|_| pending.iter().all(|r| r.scope == self.scope()));
                let (Some(view), Some(revision)) = (view, next) else {
                    failures.retirement(
                        UpdateStage::Pending,
                        format!("retirement incomplete, inspect status: {retired:?}").into(),
                    );
                    return Ok(());
                };
                self.kernel.wait_reclaimed_at(view, revision).await?;
                retired = self.kernel.collect_retired_async().await;
            }
        };
        let waited = self.timeouts.collect(work).await;
        match waited {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.retirement(UpdateStage::Unknown, error),
            Err(expired) => failures.retirement(UpdateStage::Pending, expired.into()),
        }
        // A peer collector can finish even before we take our first
        // snapshot. Its failure lives on the managed target, never in our
        // report. The target coalesces concurrent failures to the last one.
        // Revisions are unique for the lifetime of this host's one scope.
        let failure = self
            .kernel
            .target_report(self.scope())
            .and_then(|report| report.last_reclamation_failure)
            .filter(|failure| {
                self.observed_cleanup_failure
                    .swap(failure.revision, Ordering::Relaxed)
                    != failure.revision
            });
        if let Some(failure) = failure {
            failures.reclamation(
                (failure.scope == self.scope()).then_some(failure.revision),
                &failure,
            );
        }
    }

    /// Select an approved local image by artifact name. The profile must
    /// admit the plugin ID. A failed candidate is never used as a fallback.
    /// Await to completion: retirement errors may occur after publication.
    pub async fn load(&mut self, name: &str) -> Result<LoadResult> {
        Ok(self.load_with_receipt(name).await?.0)
    }

    /// As `load`, with independent publication, retirement and image evidence.
    pub async fn load_with_receipt(&mut self, name: &str) -> Result<(LoadResult, UpdateReceipt)> {
        self.load_selected(name, None).await
    }

    async fn load_selected(
        &mut self,
        name: &str,
        token: Option<&str>,
    ) -> Result<(LoadResult, UpdateReceipt)> {
        let _read = self
            .read_installation()
            .map_err(|e| self.validation_error(e))?;
        let candidate = self
            .candidate(name, token)
            .map_err(|e| self.validation_error(e))?;
        let id = candidate.id;
        let previous = self.previous_images(id);
        // Retain the installation lock through the commit, cleanup, any
        // registration rollback and the receipt's final loader snapshot.
        let activation = Box::pin(self.select_image(name, candidate));
        let (replaced, change) = match activation.await {
            Ok(outcome) => outcome,
            Err(error) => (false, Publication::rejected("preparation", error)),
        };
        let receipt = change.finish(self, "load", id, if replaced { &previous } else { &[] })?;
        Ok((
            LoadResult {
                selected: id,
                replaced,
                revision: receipt.revision,
            },
            receipt,
        ))
    }

    async fn select_image(
        &mut self,
        name: &str,
        candidate: Candidate,
    ) -> Result<(bool, Publication)> {
        let Candidate {
            id,
            approval,
            row,
            image,
            owner,
            force_activation,
            ..
        } = candidate;
        let scope = self.scope().to_owned();
        let version = approval.version(name);
        let mut staged = None;
        let mut first = None;
        if !self.registered.contains_key(id) {
            let discover = row.grants(&approval);
            let catalog = self.contracts.staged();
            let plugin = row.resolve(&catalog, id, &approval)?;
            #[cfg(feature = "bridge")]
            let plugin = match &self.kernel {
                Engine::Network(runtime) => {
                    runtime
                        .grants
                        .authorize(id, &row, &approval.description, plugin)?
                }
                Engine::Local(_) => plugin,
            };
            let mut batch = PluginBatch::new();
            let registration = plugin.register_async(&mut batch, &self.loader)?;
            first = Some(row.apply_groups(registration.select(&scope, image.clone()))?);
            batch.install_async(&self.kernel).await?;
            self.registered.insert(
                id,
                Enrollment {
                    description: approval.description,
                    registration,
                    discover: discover.map(<[String]>::to_vec),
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
            let same_image = selected.image.same_input(&image);
            let replacement = if rules::reactivate(
                selected.groups != row.groups || selected.owner != owner,
                !same_image,
                force_activation,
                owner.is_some(),
            ) {
                Ok(Replacement::Target(
                    self.registered[id]
                        .registration
                        .select(&scope, image.clone()),
                ))
            } else if same_image {
                Ok(Replacement::Applied(false))
            } else {
                selected.deployment.replace_or_select(image.clone()).await
            };
            if let Ok(Replacement::Target(deployment)) = replacement {
                row.apply_groups(deployment)?
            } else {
                let edited = matches!(replacement, Ok(Replacement::Applied(true)));
                let mut change = match replacement {
                    Ok(_) => Publication::applied(
                        None,
                        rules::selection_changed(edited, same_image, selected.version == version),
                    ),
                    Err(error) => Publication::error(error),
                };
                // A late failure also changed the old service. Metadata-only
                // changes invalidate plans without retiring the current image.
                let replaced = edited || (change.published() && !same_image);
                if change.published() {
                    self.plan_nonce = None;
                    selected.version = version;
                    selected.image = image;
                }
                self.collect_into(&mut change.failures).await;
                return Ok((replaced, change));
            }
        } else {
            row.apply_groups(
                self.registered[id]
                    .registration
                    .select(&scope, image.clone()),
            )?
        };
        let mut next = self.active.clone();
        next.insert(
            id,
            Selected {
                version,
                image,
                deployment: Arc::new(deployment),
                groups: row.groups.clone(),
                owner,
            },
        );
        let mut change = self.commit(next, true).await;
        if let Some(catalog) = staged {
            // A published catalog remains current even if retirement failed.
            if change.published() {
                self.contracts = catalog;
            } else {
                self.unregister(id, &mut change).await;
            }
        }
        Ok((replaced, change))
    }

    async fn unregister(&mut self, id: &'static str, change: &mut Publication) {
        let result = self.kernel.unregister_components_async(&[id]).await;
        // Only InUse proves that the kernel still holds the registration.
        // A missing component is an error too, but must not leave a stale slot.
        if !matches!(result, Err(host::UnregisterError::InUse { .. })) {
            self.registered.remove(id);
        }
        if let Err(error) = result {
            change.failures.record("unregister", error.into());
        }
    }

    /// Withdraw a selected plugin ID and return the new assembly revision.
    pub async fn remove(&mut self, id: &str) -> Result<u64> {
        Ok(self.remove_with_receipt(id).await?.0)
    }

    /// Withdraw an ID, reporting any surviving registration independently.
    pub async fn remove_with_receipt(&mut self, id: &str) -> Result<(u64, UpdateReceipt)> {
        let previous = self.previous_images(id);
        let change = match self.withdraw(id).await {
            Ok(change) => change,
            Err(error) => Publication::rejected("validation", error),
        };
        let receipt = change.finish(self, "remove", id, &previous)?;
        Ok((
            receipt.revision.expect("successful whole-target removal"),
            receipt,
        ))
    }

    async fn withdraw(&mut self, id: &str) -> Result<Publication> {
        // An operator must still be able to remove an already selected ID
        // after deleting it from the admission list.
        let (&id, _) = self.active.get_key_value(id).ok_or("plugin not selected")?;
        #[cfg(feature = "bridge")]
        if let Engine::Network(running) = &self.kernel {
            running.check_planned_plugin_change(id)?;
        }
        let mut next = self.active.clone();
        next.remove(id);
        let mut change = self.commit(next, true).await;
        if change.published() {
            // Try even after failed retirement. Keep any registration in use.
            self.unregister(id, &mut change).await;
        }
        Ok(change)
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize},
        },
        task::{Context, Poll, Wake, Waker},
    };

    #[plugin_sdk::service(key = "test.retirement.discovery", version = "1.0")]
    trait Discovery {
        fn inspect(&self) -> Result<()>;
    }

    struct StaticDiscovery;
    impl Discovery for StaticDiscovery {
        fn inspect(&self) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct Receipt(AtomicBool);
    impl Wake for Receipt {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[tokio::test]
    async fn tokio_context_timer_keeps_call_ownership_and_drains_on_drop() -> Result<()> {
        use std::time::Instant;
        let mut runtime = HostStartup::read(None)?
            .with_tokio_wait_timer()
            .start()
            .await?;
        let mut batch = PluginBatch::new();
        host::register(
            &mut batch,
            plugin_sdk::Manifest::new("clock").provide::<DiscoveryService>(0),
            |ctx| ctx.provide::<DiscoveryService>(StaticDiscovery),
        )?;
        batch.install_async(&runtime.kernel).await?;
        runtime
            .kernel
            .set_target_async("default", Target::from_ids(&["clock"]))
            .await?;
        {
            let port = runtime
                .kernel
                .service::<DiscoveryService>("default")
                .expect("activated clock service");
            let at = Instant::now() + Duration::from_millis(5);
            let call =
                port.call_async(|_, ctx| Box::pin(async move { ctx.wait_until(at, None).await }));
            tokio::time::timeout(Duration::from_secs(2), call).await???;
            assert!(Instant::now() >= at);

            let mut pending = Box::pin(port.call_async(|_, ctx| {
                Box::pin(async move {
                    ctx.wait_until(Instant::now() + Duration::from_secs(60), None)
                        .await
                })
            }));
            assert!(
                pending
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert_eq!(port.load()?.unwrap().running, 1);
            drop(pending);
            assert_eq!(port.load()?.unwrap().running, 0);
        }
        runtime.shutdown().await
    }

    #[tokio::test]
    async fn collector_awaits_the_older_view_before_reclaiming_a_reused_component() -> Result<()> {
        let (entered, mut cleanup_started) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        let gate = Mutex::new(Some((entered, resume)));
        let disposals = Arc::new(AtomicUsize::new(0));
        let cleaned = disposals.clone();
        let mut builder = host::builder();
        host::register(
            &mut builder,
            plugin_sdk::Manifest::new("discovery-static").provide::<DiscoveryService>(0),
            move |ctx| {
                let cleaned = cleaned.clone();
                ctx.defer(move |_| {
                    cleaned.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                });
                ctx.provide::<DiscoveryService>(StaticDiscovery)
            },
        )?;
        host::register(
            &mut builder,
            plugin_sdk::Manifest::new("peer").inject::<DiscoveryService>(0),
            move |ctx| {
                let (entered, resume) = gate.lock().unwrap().take().unwrap();
                ctx.defer_async(move |_| {
                    Box::pin(async move {
                        entered.send(()).expect("observe the suspended cleanup");
                        resume.await?;
                        Ok(())
                    })
                });
                Ok(())
            },
        )?;
        let mut runtime = Host::start(None).await?;
        runtime.kernel = Engine::Local(builder.build());
        let scope = runtime.scope();
        runtime
            .kernel
            .set_target_async(scope, Target::from_ids(&["discovery-static", "peer"]))
            .await?;
        {
            let discovery = runtime
                .kernel
                .service::<DiscoveryService>(scope)
                .expect("discovery active before retirement");
            DiscoveryService::bind(&discovery).inspect()?;
        }
        let mut older = Box::pin(
            runtime
                .kernel
                .set_target_async(scope, Target::from_ids(&["discovery-static"])),
        );
        let mut cx = Context::from_waker(Waker::noop());
        assert!(older.as_mut().poll(&mut cx).is_pending());
        cleanup_started.try_recv()?;
        runtime
            .kernel
            .set_target_async(scope, Target::default())
            .await?;
        let report = runtime.kernel.collect_retired_async().await;
        assert_eq!(report.pending, 2);
        assert_eq!(
            report.pending_retirements[1].retained_components,
            ["discovery-static"]
        );

        let receipt = Arc::new(Receipt::default());
        let waker = Waker::from(receipt.clone());
        let mut waiting = Box::pin(runtime.collect());
        assert!(matches!(
            waiting.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Pending
        ));
        release.send(()).expect("cleanup is still draining");
        older.await?;
        assert!(receipt.0.load(Ordering::Acquire));
        waiting.await?;
        assert_eq!(runtime.kernel.scope_usage(scope).unwrap().retirements, 0);
        assert_eq!(disposals.load(Ordering::Relaxed), 1);
        runtime.shutdown().await
    }

    #[tokio::test]
    async fn collector_reports_later_retirement_pending_at_the_last_receipt() -> Result<()> {
        let mut builder = host::builder();
        let (first, wait_first) = tokio::sync::oneshot::channel::<()>();
        let (second, wait_second) = tokio::sync::oneshot::channel::<()>();
        for (name, wait) in [("first", wait_first), ("second", wait_second)] {
            let gate = Mutex::new(Some(wait));
            host::register(&mut builder, plugin_sdk::Manifest::new(name), move |ctx| {
                let wait = gate.lock().unwrap().take().unwrap();
                ctx.defer_async(move |_| {
                    Box::pin(async move {
                        wait.await?;
                        Ok(())
                    })
                });
                Ok(())
            })?;
        }
        let mut runtime = Host::start(None).await?;
        runtime.kernel = Engine::Local(builder.build());
        let scope = runtime.scope();
        runtime
            .kernel
            .set_target_async(scope, Target::from_ids(&["first"]))
            .await?;
        let mut cx = Context::from_waker(Waker::noop());
        let mut older = Box::pin(
            runtime
                .kernel
                .set_target_async(scope, Target::from_ids(&["second"])),
        );
        assert!(older.as_mut().poll(&mut cx).is_pending());
        let mut waiting = Box::pin(runtime.collect());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());

        // Publish another retirement after the collector captured its prefix.
        let mut newer = Box::pin(runtime.kernel.set_target_async(scope, Target::default()));
        assert!(newer.as_mut().poll(&mut cx).is_pending());
        first.send(()).unwrap();
        older.await?;
        let error = waiting.await.unwrap_err();
        assert!(error.to_string().contains("retirement incomplete"));
        assert_eq!(runtime.kernel.scope_usage(scope).unwrap().retirements, 1);

        second.send(()).unwrap();
        newer.await?;
        runtime.collect().await?;
        runtime.shutdown().await
    }

    #[tokio::test]
    async fn cleanup_finished_by_another_collector_is_reported_even_with_nothing_pending()
    -> Result<()> {
        let mut builder = host::builder();
        host::register(&mut builder, plugin_sdk::Manifest::new("worker"), |ctx| {
            ctx.defer(|_| Err("cleanup rejected".into()));
            Ok(())
        })?;
        let mut runtime = Host::start(None).await?;
        runtime.kernel = Engine::Local(builder.build());
        for _ in 0..2 {
            runtime
                .kernel
                .set_target("default", Target::from_ids(&["worker"]))?;
            assert!(
                runtime
                    .kernel
                    .set_target("default", Target::default())
                    .is_err()
            );
            assert_eq!(
                runtime.kernel.scope_usage("default").unwrap().retirements,
                0
            );
            assert!(
                runtime
                    .collect()
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("cleanup rejected")
            );
            runtime.collect().await?;
        }
        runtime.shutdown().await
    }
}
