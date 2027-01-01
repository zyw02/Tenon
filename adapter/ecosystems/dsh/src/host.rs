//! Real kernel assembly and independent process supervision for DSH splits.

use std::{
    collections::BTreeSet,
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use kernel::{Kernel, Target, TargetReport};
use plugin_sdk::host;
use serde_json::{Value, json};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;
use unified_adapter_interop::{
    CallOptions, Contract, Interop, InteropError, Method, WorkerHandle, WorkerRevocation,
    WorkerRevocationListener, WorkerSpec,
};

use crate::{
    contracts::WORKER_MOUNT_CONTRACT,
    invoker::KernelInvoker,
    mirror::{MirrorDirection, MirrorService, ServiceMirror, register_proxy_components},
    standin::interop_contract,
    tool_fs::{WORKER_DESCRIBE_METHOD, worker_lifecycle_contract},
};

pub const DEFAULT_SCOPE: &str = "adapter.dsh.sdk-minimal";
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Test-only native Web Agent driver. It is not a production forwarding API.
pub const WEB_AGENT_TEST_CONTRACT: &str = "adapter.dsh.test.webAgent";

pub fn web_agent_test_contract() -> Contract {
    Contract::new(
        WEB_AGENT_TEST_CONTRACT,
        "1",
        vec![
            Method::new("run", false),
            Method::new("dispose", false),
            Method::new("events", false),
            Method::new("describe", false),
            Method::new("skillsSnapshot", false),
            Method::new("cancel", false),
            Method::new("webFetch", false),
            Method::new("todoProbe", false),
            Method::new("presentProbe", false),
            Method::new("questionProbe", false),
        ],
    )
}

pub type DshResult<T> = std::result::Result<T, plugin_sdk::ComponentError>;

pub(crate) fn allowed_mirror_routes(
    component: SplitComponent,
) -> BTreeSet<(MirrorDirection, MirrorService)> {
    let mut routes = BTreeSet::new();
    for direction in [MirrorDirection::ToA, MirrorDirection::ToB] {
        for service in MirrorService::ALL {
            if component.allows(direction, service) {
                routes.insert((direction, service));
            }
        }
    }
    routes
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplitComponent {
    ToolFs,
    ToolBashPersistent,
    FsLocal,
    ToolRegistryNative,
    ToolRegistryNativeWeb,
    ToolSchedule,
    WebFetchHttp,
    ToolTodo,
    SkillFilesystem,
    ToolPresent,
    ToolAskUser,
    ToolSkill,
}

impl SplitComponent {
    fn allows(self, direction: MirrorDirection, service: MirrorService) -> bool {
        match self {
            Self::ToolFs => {
                direction == MirrorDirection::ToA
                    && matches!(
                        service,
                        MirrorService::Fs
                            | MirrorService::FsMutations
                            | MirrorService::FsEvents
                            | MirrorService::FsStream
                            | MirrorService::FsBytes
                            | MirrorService::Attachments
                            | MirrorService::Llm
                            | MirrorService::Tools
                            | MirrorService::SystemPrompt
                            | MirrorService::WorkingDirectory
                    )
            }
            Self::ToolBashPersistent => {
                direction == MirrorDirection::ToA
                    && matches!(
                        service,
                        MirrorService::Tools
                            | MirrorService::Terminals
                            | MirrorService::WorkingDirectory
                    )
            }
            Self::FsLocal => direction == MirrorDirection::ToB && service == MirrorService::Fs,
            Self::ToolRegistryNative | Self::ToolRegistryNativeWeb => {
                direction == MirrorDirection::ToA && service == MirrorService::ToolRoot
            }
            Self::ToolSchedule => {
                direction == MirrorDirection::ToA
                    && matches!(
                        service,
                        MirrorService::Tools
                            | MirrorService::SystemPrompt
                            | MirrorService::Schedule
                    )
            }
            Self::WebFetchHttp => {
                direction == MirrorDirection::ToA && service == MirrorService::Web
            }
            Self::ToolTodo => {
                direction == MirrorDirection::ToA
                    && matches!(
                        service,
                        MirrorService::Tools
                            | MirrorService::ToolsLookup
                            | MirrorService::SessionProjections
                            | MirrorService::AgentPreStep
                    )
            }
            Self::SkillFilesystem => {
                direction == MirrorDirection::ToA
                    && matches!(
                        service,
                        MirrorService::SkillsProvider | MirrorService::Fs | MirrorService::FsEvents
                    )
            }
            Self::ToolPresent => {
                direction == MirrorDirection::ToA
                    && matches!(
                        service,
                        MirrorService::Tools
                            | MirrorService::ToolsResult
                            | MirrorService::Fs
                            | MirrorService::Agents
                            | MirrorService::WorkingDirectory
                    )
            }
            Self::ToolAskUser => {
                direction == MirrorDirection::ToA
                    && matches!(service, MirrorService::Tools | MirrorService::UserQuestions)
            }
            Self::ToolSkill => {
                direction == MirrorDirection::ToA
                    && matches!(
                        service,
                        MirrorService::Agents
                            | MirrorService::Tools
                            | MirrorService::Skills
                            | MirrorService::WorkingDirectory
                            | MirrorService::AgentPreStep
                    )
            }
        }
    }

    async fn mount(
        self,
        worker: &WorkerHandle,
        timeout: Duration,
        config: Option<&Value>,
    ) -> Result<Value, unified_adapter_interop::InteropError> {
        if config.is_some()
            && self != Self::ToolFs
            && self != Self::ToolBashPersistent
            && self != Self::WebFetchHttp
            && self != Self::ToolTodo
            && self != Self::SkillFilesystem
            && self != Self::ToolPresent
            && self != Self::ToolAskUser
            && self != Self::ToolSkill
        {
            return Err(unified_adapter_interop::InteropError::new(
                "invalid_request",
                "configured mounts are only supported for tool-fs, persistent-bash, web-fetch-http, tool-todo, skill-filesystem, tool-present, tool-ask-user and tool-skill",
            ));
        }
        match self {
            Self::ToolFs => match config {
                Some(config) => {
                    crate::tool_fs::mount_with_config(worker, timeout, config.clone()).await
                }
                None => crate::tool_fs::mount(worker, timeout).await,
            },
            Self::ToolBashPersistent => {
                crate::tool_bash::mount(
                    worker,
                    timeout,
                    config
                        .cloned()
                        .unwrap_or_else(crate::tool_bash::default_tool_bash_config),
                )
                .await
            }
            Self::FsLocal => crate::fs_local::mount(worker, timeout).await,
            Self::ToolRegistryNative => crate::tool_registry::mount(worker, timeout).await,
            Self::ToolRegistryNativeWeb => crate::tool_registry::mount_web(worker, timeout).await,
            Self::ToolSchedule => crate::tool_schedule::mount(worker, timeout).await,
            Self::WebFetchHttp => match config {
                Some(config) => {
                    crate::tool_web_fetch::mount_with_config(worker, timeout, config.clone()).await
                }
                None => crate::tool_web_fetch::mount(worker, timeout).await,
            },
            Self::ToolTodo => match config {
                Some(config) => {
                    crate::tool_todo::mount_with_config(worker, timeout, config.clone()).await
                }
                None => crate::tool_todo::mount(worker, timeout).await,
            },
            Self::SkillFilesystem => {
                crate::skill_filesystem::mount(
                    worker,
                    timeout,
                    config
                        .cloned()
                        .unwrap_or_else(crate::skill_filesystem::default_skill_filesystem_config),
                )
                .await
            }
            Self::ToolPresent => {
                crate::tool_present::mount(
                    worker,
                    timeout,
                    config
                        .cloned()
                        .unwrap_or_else(crate::tool_present::default_tool_present_config),
                )
                .await
            }
            Self::ToolAskUser => match config {
                Some(config) => {
                    crate::tool_ask_user::mount_with_config(worker, timeout, config.clone()).await
                }
                None => crate::tool_ask_user::mount(worker, timeout).await,
            },
            Self::ToolSkill => {
                crate::tool_skill::mount(
                    worker,
                    timeout,
                    config
                        .cloned()
                        .unwrap_or_else(crate::tool_skill::default_tool_skill_config),
                )
                .await
            }
        }
    }

    async fn unmount(
        self,
        worker: &WorkerHandle,
        timeout: Duration,
    ) -> Result<(), unified_adapter_interop::InteropError> {
        match self {
            Self::ToolFs => crate::tool_fs::unmount(worker, timeout).await,
            Self::ToolBashPersistent => crate::tool_bash::unmount(worker, timeout).await,
            Self::FsLocal => crate::fs_local::unmount(worker, timeout).await,
            Self::ToolRegistryNative | Self::ToolRegistryNativeWeb => {
                crate::tool_registry::unmount(worker, timeout).await
            }
            Self::ToolSchedule => crate::tool_schedule::unmount(worker, timeout).await,
            Self::WebFetchHttp => crate::tool_web_fetch::unmount(worker, timeout).await,
            Self::ToolTodo => crate::tool_todo::unmount(worker, timeout).await,
            Self::SkillFilesystem => crate::skill_filesystem::unmount(worker, timeout).await,
            Self::ToolPresent => crate::tool_present::unmount(worker, timeout).await,
            Self::ToolAskUser => crate::tool_ask_user::unmount(worker, timeout).await,
            Self::ToolSkill => crate::tool_skill::unmount(worker, timeout).await,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerSnapshot {
    pub id: String,
    pub pid: u32,
    pub epoch: u64,
    pub healthy: bool,
}

impl From<&WorkerHandle> for WorkerSnapshot {
    fn from(worker: &WorkerHandle) -> Self {
        Self {
            id: worker.id().into(),
            pid: worker.pid(),
            epoch: worker.epoch(),
            healthy: worker.healthy(),
        }
    }
}

struct ProviderState {
    handle: WorkerHandle,
    mounted: bool,
    cleanup_failed: bool,
    plugin_cleanup_failed: bool,
}

struct ProviderShared {
    state: Mutex<ProviderState>,
    shutting_down: AtomicBool,
}

struct DshRevocationListener {
    plugin_id: String,
    plugin_epoch: u64,
    provider_id: String,
    shared: Weak<ProviderShared>,
    mirror: Weak<ServiceMirror>,
}

impl WorkerRevocationListener for DshRevocationListener {
    fn worker_revoked(&self, revocation: WorkerRevocation) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        if shared.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Some(mirror) = self.mirror.upgrade() else {
            return;
        };
        let plugin_id = self.plugin_id.clone();
        let plugin_epoch = self.plugin_epoch;
        let provider_id = self.provider_id.clone();
        tokio::spawn(async move {
            let mut provider = shared.state.lock().await;
            if shared.shutting_down.load(Ordering::Acquire) {
                return;
            }
            if revocation.worker_id == plugin_id && revocation.epoch == plugin_epoch {
                provider.plugin_cleanup_failed = mirror
                    .worker_stopped_for_epoch(&plugin_id, revocation.epoch)
                    .await
                    .is_err();
                return;
            }
            if revocation.worker_id != provider_id
                || provider.handle.id() != provider_id
                || provider.handle.epoch() != revocation.epoch
                || (!provider.mounted && !provider.cleanup_failed)
            {
                return;
            }
            provider.mounted = false;
            provider.cleanup_failed = mirror
                .worker_stopped_for_epoch(&provider_id, revocation.epoch)
                .await
                .is_err();
        });
    }
}

/// Owns two native Cordis runtimes and one Rust Kernel. Service availability is
/// mirrored from real native snapshots; business fibers remain owned by Cordis.
pub struct DshHost {
    interop: Arc<Interop>,
    kernel: Arc<Kernel>,
    scope: String,
    plugin: WorkerHandle,
    component: SplitComponent,
    mount_config: Option<Value>,
    provider: Arc<ProviderShared>,
    mirror: Arc<ServiceMirror>,
    timeout: Duration,
    plugin_mounted: AtomicBool,
    _revocation_listener: Arc<DshRevocationListener>,
}

impl DshHost {
    pub async fn start(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
    ) -> DshResult<Self> {
        Self::start_component(root, plugin_spec, provider_spec, SplitComponent::ToolFs).await
    }

    pub async fn start_component(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        component: SplitComponent,
    ) -> DshResult<Self> {
        Self::start_component_internal(root, plugin_spec, provider_spec, component, None).await
    }

    /// Start a component with an explicit validated worker mount config.
    /// `tool-fs`, `persistent-bash`, `web-fetch-http`, `tool-todo`,
    /// `skill-filesystem` and `tool-skill` support configured mounts in this slice.
    pub async fn start_component_configured(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        component: SplitComponent,
        config: Value,
    ) -> DshResult<Self> {
        if component != SplitComponent::ToolFs
            && component != SplitComponent::ToolBashPersistent
            && component != SplitComponent::WebFetchHttp
            && component != SplitComponent::ToolTodo
            && component != SplitComponent::SkillFilesystem
            && component != SplitComponent::ToolPresent
            && component != SplitComponent::ToolAskUser
            && component != SplitComponent::ToolSkill
        {
            return Err(
                "configured mounts are only supported for tool-fs, persistent-bash, web-fetch-http, tool-todo, skill-filesystem, tool-present, tool-ask-user and tool-skill"
                    .into(),
            );
        }
        Self::start_component_internal(root, plugin_spec, provider_spec, component, Some(config))
            .await
    }

    async fn start_component_internal(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        component: SplitComponent,
        mount_config: Option<Value>,
    ) -> DshResult<Self> {
        let host = Self::start_component_unmounted_with_config(
            root,
            plugin_spec,
            provider_spec,
            component,
            mount_config,
        )
        .await?;
        let mounted = async {
            host.mount_plugin().await?;
            host.wait_plugin_active().await?;
            Ok(())
        }
        .await;
        if let Err(error) = mounted {
            // A rejected mount must not strand supervised B processes whose
            // background monitor tasks still hold InteropInner references.
            let _ = host.shutdown().await;
            return Err(error);
        }
        Ok(host)
    }

    /// Start only the native Cordis mirrors. The caller decides when to insert
    /// the business fiber, making genuine PENDING dependency states observable.
    pub async fn start_component_unmounted(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        component: SplitComponent,
    ) -> DshResult<Self> {
        Self::start_component_unmounted_with_config(
            root,
            plugin_spec,
            provider_spec,
            component,
            None,
        )
        .await
    }

    async fn start_component_unmounted_with_config(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        component: SplitComponent,
        mount_config: Option<Value>,
    ) -> DshResult<Self> {
        if mount_config.is_some()
            && component != SplitComponent::ToolFs
            && component != SplitComponent::ToolBashPersistent
            && component != SplitComponent::WebFetchHttp
            && component != SplitComponent::ToolTodo
            && component != SplitComponent::SkillFilesystem
            && component != SplitComponent::ToolPresent
            && component != SplitComponent::ToolAskUser
            && component != SplitComponent::ToolSkill
        {
            return Err(
                "configured mounts are only supported for tool-fs, persistent-bash, web-fetch-http, tool-todo, skill-filesystem, tool-present, tool-ask-user and tool-skill"
                    .into(),
            );
        }
        let mut host = Self::start_component_unmounted_in_scope(
            root,
            plugin_spec,
            provider_spec,
            component,
            DEFAULT_SCOPE,
            DEFAULT_CALL_TIMEOUT,
        )
        .await?;
        host.mount_config = mount_config;
        Ok(host)
    }

    pub async fn start_in_scope(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        scope: impl Into<String>,
        timeout: Duration,
    ) -> DshResult<Self> {
        let mut host = Self::start_component_unmounted_in_scope(
            root,
            plugin_spec,
            provider_spec,
            SplitComponent::ToolFs,
            scope,
            timeout,
        )
        .await?;
        host.mount_config = Some(crate::tool_fs::read_only_tool_fs_config());
        host.mount_plugin().await?;
        host.wait_plugin_active().await?;
        Ok(host)
    }

    async fn start_component_unmounted_in_scope(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        component: SplitComponent,
        scope: impl Into<String>,
        timeout: Duration,
    ) -> DshResult<Self> {
        let interop = Arc::new(Interop::new(root.as_ref())?);
        let scope = scope.into();
        let startup = Self::assemble(
            interop.clone(),
            plugin_spec,
            provider_spec,
            component,
            scope.clone(),
            timeout,
        )
        .await;
        match startup {
            Ok(host) => Ok(host),
            Err(error) => {
                let _ = interop.shutdown().await;
                Err(error)
            }
        }
    }

    async fn assemble(
        interop: Arc<Interop>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        component: SplitComponent,
        scope: String,
        timeout: Duration,
    ) -> DshResult<Self> {
        let plugin = interop.spawn(plugin_spec).await?;
        let provider = interop.spawn(provider_spec).await?;
        let plugin_id = plugin.id().to_owned();
        let provider_id = provider.id().to_owned();

        interop.bind_remote(
            plugin_id.clone(),
            plugin_id.clone(),
            worker_lifecycle_contract(),
        )?;
        let mut builder = host::builder();
        register_proxy_components(&mut builder, interop.clone(), &plugin_id, &provider_id)?;
        let kernel = Arc::new(builder.build());
        let empty = kernel.set_target_async(&scope, Target::default()).await?;
        ensure_mounted(&empty)?;
        let allowed_routes = allowed_mirror_routes(component);
        let mirror = Arc::new(ServiceMirror::new(
            interop.clone(),
            kernel.clone(),
            scope.clone(),
            plugin.clone(),
            provider.clone(),
            allowed_routes.clone(),
        ));
        mirror.install_bindings()?;

        for (direction, service) in &allowed_routes {
            let (consumer, provider) = match direction {
                MirrorDirection::ToA => (&plugin_id, &provider_id),
                MirrorDirection::ToB => (&provider_id, &plugin_id),
            };
            let descriptor = service.descriptor();
            interop.bind(
                consumer.clone(),
                provider.clone(),
                interop_contract(descriptor),
                Arc::new(KernelInvoker::new(
                    kernel.clone(),
                    mirror.scope(*direction),
                    descriptor,
                )),
            )?;
        }
        interop.bind_remote(
            provider_id.clone(),
            provider_id.clone(),
            Contract::new(
                "adapter.dsh.test.nativeProvider",
                "1",
                vec![
                    Method::new("mount", false),
                    Method::new("unmount", false),
                    Method::new("describe", false),
                ],
            ),
        )?;
        interop.bind_remote(
            provider_id.clone(),
            provider_id.clone(),
            web_agent_test_contract(),
        )?;

        // Flush only after every binding exists. Reports are full snapshots of
        // actual ACTIVE native services, never declarations from a config file.
        mirror.flush(&provider).await?;
        mirror.flush(&plugin).await?;

        let provider_shared = Arc::new(ProviderShared {
            state: Mutex::new(ProviderState {
                handle: provider,
                mounted: true,
                cleanup_failed: false,
                plugin_cleanup_failed: false,
            }),
            shutting_down: AtomicBool::new(false),
        });
        let listener = Arc::new(DshRevocationListener {
            plugin_id: plugin_id.clone(),
            plugin_epoch: plugin.epoch(),
            provider_id: provider_id.clone(),
            shared: Arc::downgrade(&provider_shared),
            mirror: Arc::downgrade(&mirror),
        });
        interop.on_worker_revoked(listener.clone());
        Ok(Self {
            interop,
            kernel,
            scope,
            plugin,
            component,
            mount_config: None,
            provider: provider_shared,
            mirror,
            timeout,
            plugin_mounted: AtomicBool::new(false),
            _revocation_listener: listener,
        })
    }

    pub fn kernel(&self) -> &Kernel {
        &self.kernel
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn service_mirror(&self) -> Arc<ServiceMirror> {
        self.mirror.clone()
    }

    pub fn plugin_worker(&self) -> WorkerSnapshot {
        WorkerSnapshot::from(&self.plugin)
    }

    pub async fn provider_worker(&self) -> WorkerSnapshot {
        WorkerSnapshot::from(&self.provider.state.lock().await.handle)
    }

    pub async fn provider_mounted(&self) -> bool {
        self.provider.state.lock().await.mounted
    }

    pub async fn provider_cleanup_failed(&self) -> bool {
        self.provider.state.lock().await.cleanup_failed
    }

    /// Test-only hook that delivers a revocation notice through the real
    /// listener path so late/duplicate epoch handling can be exercised.
    #[doc(hidden)]
    pub fn deliver_revocation_for_test(&self, worker_id: &str, epoch: u64) {
        self._revocation_listener.worker_revoked(WorkerRevocation {
            worker_id: worker_id.to_owned(),
            epoch,
        });
    }

    pub fn plugin_handle(&self) -> WorkerHandle {
        self.plugin.clone()
    }

    pub async fn provider_handle(&self) -> WorkerHandle {
        self.provider.state.lock().await.handle.clone()
    }

    pub async fn mount_plugin(&self) -> DshResult<Value> {
        let description = self
            .component
            .mount(&self.plugin, self.timeout, self.mount_config.as_ref())
            .await?;
        self.plugin_mounted.store(true, Ordering::Release);
        Ok(description)
    }

    async fn wait_plugin_active(&self) -> DshResult<()> {
        let mut last_description = Value::Null;
        tokio::time::timeout(self.timeout, async {
            loop {
                let description = self.describe_plugin().await?;
                last_description = description.clone();
                let mount = &description["mounts"][0];
                let failed = mount["fiberState"].as_u64() == Some(3)
                    || mount["fibers"]
                        .as_array()
                        .is_some_and(|fibers| fibers.iter().any(|fiber| fiber["state"] == 3));
                if failed {
                    let failures = mount["fibers"]
                        .as_array()
                        .map(|fibers| {
                            fibers
                                .iter()
                                .filter(|fiber| fiber["state"] == 3)
                                .cloned()
                                .collect::<Vec<_>>()
                        })
                        .filter(|fibers| !fibers.is_empty())
                        .unwrap_or_else(|| vec![mount.clone()]);
                    return Err(format!("plugin fiber tree entered FAILED: {failures:?}").into());
                }
                let active = mount["fiberState"].as_u64() == Some(2)
                    && mount["fibers"].as_array().is_none_or(|fibers| {
                        self.component != SplitComponent::ToolSchedule
                            || fibers.iter().any(|fiber| {
                                fiber["name"] == "registerScheduleTools" && fiber["state"] == 2
                            })
                    });
                if active {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| {
            format!("plugin did not become ACTIVE before the mount timeout: {last_description}")
        })?
    }

    pub async fn describe_provider(&self) -> DshResult<Value> {
        let provider = self.provider.state.lock().await;
        Ok(provider
            .handle
            .call(
                "adapter.dsh.mirror",
                "1",
                "describe",
                json!({}),
                CallOptions {
                    timeout: Some(self.timeout),
                    parent_request_id: None,
                },
            )
            .await?)
    }

    pub async fn take_provider_stdio(&self) -> DshResult<(ChildStdin, ChildStdout)> {
        let provider = self.provider.state.lock().await;
        let stdin = provider
            .handle
            .take_stdin()
            .ok_or("provider stdin was already taken or was not piped")?;
        let stdout = provider
            .handle
            .take_stdout()
            .ok_or("provider stdout was already taken or was not piped")?;
        Ok((stdin, stdout))
    }

    pub async fn describe_plugin(&self) -> DshResult<Value> {
        Ok(self
            .plugin
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                WORKER_DESCRIBE_METHOD,
                json!({}),
                CallOptions {
                    timeout: Some(self.timeout),
                    parent_request_id: None,
                },
            )
            .await?)
    }

    pub async fn unmount_plugin(&self) -> DshResult<()> {
        self.component.unmount(&self.plugin, self.timeout).await?;
        self.plugin_mounted.store(false, Ordering::Release);
        Ok(())
    }

    /// Stop B and clear only the services that its real process supplied. A's
    /// native Cordis decides how dependent fibers unload and wait.
    pub async fn stop_provider(&self) -> DshResult<()> {
        let mut provider = self.provider.state.lock().await;
        if !provider.mounted && !provider.cleanup_failed {
            return Ok(());
        }
        let epoch = provider.handle.epoch();
        if provider.mounted {
            self.interop.stop(provider.handle.id()).await?;
            provider.mounted = false;
        }
        match self
            .mirror
            .worker_stopped_for_epoch(provider.handle.id(), epoch)
            .await
        {
            Ok(()) => {
                provider.cleanup_failed = false;
                Ok(())
            }
            Err(error) => {
                provider.cleanup_failed = true;
                Err(Box::new(error))
            }
        }
    }

    /// Await and retry listener-triggered handle releases on both live workers.
    pub async fn drain_mirror_releases(&self) -> DshResult<()> {
        let provider = self.provider_handle().await;
        for worker in [self.plugin.clone(), provider] {
            if !worker.healthy() {
                continue;
            }
            self.mirror.drain_releases(&worker).await?;
        }
        Ok(())
    }

    /// Advance B's epoch and synchronize its fresh native snapshot. A keeps
    /// its existing pending fiber and Cordis performs any native reactivation.
    pub async fn restart_provider(&self) -> DshResult<WorkerSnapshot> {
        let mut provider = self.provider.state.lock().await;
        if provider.mounted {
            return Err("provider is already mounted".into());
        }
        // A failed withdrawal from a crash or explicit stop must succeed
        // before B advances to a new epoch.
        if provider.plugin_cleanup_failed {
            self.mirror
                .worker_stopped_for_epoch(self.plugin.id(), self.plugin.epoch())
                .await?;
            provider.plugin_cleanup_failed = false;
        }
        if provider.cleanup_failed {
            self.mirror
                .worker_stopped_for_epoch(provider.handle.id(), provider.handle.epoch())
                .await?;
            provider.cleanup_failed = false;
        }
        let next = self.interop.restart(provider.handle.id()).await?;
        let snapshot = WorkerSnapshot::from(&next);
        self.mirror.provider_restarted(next.clone()).await?;
        provider.handle = next;
        provider.mounted = true;
        self.mirror.flush(&provider.handle).await?;
        if self.describe_plugin().await?["mounts"]
            .as_array()
            .is_none_or(Vec::is_empty)
        {
            self.mount_plugin().await?;
        }
        self.wait_plugin_active().await?;
        Ok(snapshot)
    }

    /// Dispose A's mounted component while B and mirror proxies are still
    /// live, then withdraw mirror targets and stop both workers. Every later
    /// cleanup step still runs if an earlier one fails; the first failure is
    /// returned rather than reported as successful remote cleanup.
    pub async fn shutdown(self) -> DshResult<()> {
        self.provider.shutting_down.store(true, Ordering::Release);
        let _provider_guard = self.provider.state.lock().await;
        let mut failure: Option<plugin_sdk::ComponentError> = None;
        if self.plugin_mounted.load(Ordering::Acquire) {
            if self.plugin.healthy() {
                match self.component.unmount(&self.plugin, self.timeout).await {
                    Ok(()) => self.plugin_mounted.store(false, Ordering::Release),
                    Err(error) => failure = Some(Box::new(error)),
                }
            } else {
                // Any unhealthy A with an unconfirmed mount (alive or exited)
                // cannot have completed host-verified disposal. External
                // endpoint/mirror close disposal is fire-and-forget, so record
                // a real failure and still run all later cleanup.
                failure = Some(Box::new(InteropError::new(
                    "dependency_unavailable",
                    "cannot unmount A during shutdown: plugin worker is not healthy",
                )));
            }
        }
        if let Some(error) = self.mirror.withdraw_targets_for_shutdown().await
            && failure.is_none()
        {
            failure = Some(error);
        }
        self.kernel.collect_retired_async().await;
        if let Err(error) = self.interop.shutdown().await
            && failure.is_none()
        {
            failure = Some(Box::new(error) as plugin_sdk::ComponentError);
        }
        if let Some(error) = failure {
            Err(error)
        } else {
            Ok(())
        }
    }
}

pub(crate) fn startup_failure(report: &TargetReport) -> Option<String> {
    let mut failures = Vec::new();
    for (component, error) in &report.startup_failures {
        failures.push(format!("{component}: {error}"));
    }
    for component in &report.failed {
        failures.push(format!("{component}: failed"));
    }
    for component in &report.unregistered {
        failures.push(format!("{component}: unregistered"));
    }
    if let Some(error) = &report.last_error {
        failures.push(error.clone());
    }
    if let Some(retired) = &report.last_reclamation_failure {
        let reasons = retired
            .failures
            .iter()
            .map(|failure| failure.reason.clone())
            .collect::<Vec<_>>()
            .join("; ");
        failures.push(format!("retired revision {}: {reasons}", retired.revision));
    }
    (!failures.is_empty()).then(|| failures.join("; "))
}

pub(crate) fn ensure_mounted(report: &TargetReport) -> DshResult<()> {
    if let Some(failures) = startup_failure(report) {
        return Err(failures.into());
    }
    if !report.suspended.is_empty() {
        return Err(format!("DSH assembly is suspended: {:?}", report.suspended).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_validation_rejects_partial_or_failed_mounts() {
        let mut report = TargetReport::default();
        report.suspended.push(kernel::Suspension {
            component: "adapter.dsh.tool-fs",
            reason: kernel::SuspensionReason::Unavailable,
        });
        assert!(ensure_mounted(&report).is_err());

        let mut report = TargetReport::default();
        report
            .startup_failures
            .insert("adapter.dsh.tool-fs", "boom".into());
        assert!(ensure_mounted(&report).is_err());
    }

    #[tokio::test]
    async fn configured_mount_rejects_non_bash_components() {
        let plugin = crate::specs::plugin_worker_spec(
            Path::new("/node"),
            Path::new("/adapter/worker.mjs"),
            Path::new("/tmp/work"),
            Path::new("/release"),
        );
        let provider = crate::specs::provider_worker_spec(crate::specs::ProviderWorkerOptions {
            node: Path::new("/node"),
            dsh_root: Path::new("/release"),
            overlay: Path::new("/tmp/overlay.yml"),
            dsh_home: Path::new("/tmp/home"),
            cwd: Path::new("/tmp/work"),
            read_path: Path::new("/tmp/work/read.txt"),
            requests_file: Path::new("/tmp/requests.jsonl"),
            final_text: "done",
        });
        let error = DshHost::start_component_configured(
            Path::new("/tmp/never-started"),
            plugin,
            provider,
            SplitComponent::ToolSchedule,
            json!({}),
        )
        .await
        .err()
        .expect("configured mount for tool-schedule must be rejected");
        assert!(error.to_string().contains("persistent-bash"));
    }

    #[test]
    fn web_tool_registry_selector_has_only_root_to_a_authorization() {
        for service in MirrorService::ALL {
            assert_eq!(
                SplitComponent::ToolRegistryNativeWeb.allows(MirrorDirection::ToA, service),
                SplitComponent::ToolRegistryNative.allows(MirrorDirection::ToA, service),
            );
            assert!(!SplitComponent::ToolRegistryNativeWeb.allows(MirrorDirection::ToB, service));
        }
        assert!(
            SplitComponent::ToolRegistryNativeWeb
                .allows(MirrorDirection::ToA, MirrorService::ToolRoot,)
        );
    }

    #[test]
    fn only_tool_todo_is_authorized_for_tools_lookup() {
        assert!(SplitComponent::ToolTodo.allows(MirrorDirection::ToA, MirrorService::ToolsLookup));
        for component in [
            SplitComponent::ToolFs,
            SplitComponent::ToolBashPersistent,
            SplitComponent::FsLocal,
            SplitComponent::ToolRegistryNative,
            SplitComponent::ToolRegistryNativeWeb,
            SplitComponent::ToolSchedule,
            SplitComponent::WebFetchHttp,
        ] {
            assert!(!component.allows(MirrorDirection::ToA, MirrorService::ToolsLookup));
            assert!(!component.allows(MirrorDirection::ToB, MirrorService::ToolsLookup));
        }
    }

    #[test]
    fn tool_fs_authorization_includes_mutation_stream_and_image_services_only_to_a() {
        for service in [
            MirrorService::Fs,
            MirrorService::FsMutations,
            MirrorService::FsEvents,
            MirrorService::FsStream,
            MirrorService::FsBytes,
            MirrorService::Attachments,
            MirrorService::Llm,
            MirrorService::Tools,
            MirrorService::SystemPrompt,
            MirrorService::WorkingDirectory,
        ] {
            assert!(SplitComponent::ToolFs.allows(MirrorDirection::ToA, service));
            assert!(!SplitComponent::ToolFs.allows(MirrorDirection::ToB, service));
        }
        for service in [
            MirrorService::FsMutations,
            MirrorService::FsEvents,
            MirrorService::FsStream,
            MirrorService::FsBytes,
            MirrorService::Attachments,
            MirrorService::Llm,
        ] {
            for component in [
                SplitComponent::ToolBashPersistent,
                SplitComponent::FsLocal,
                SplitComponent::ToolRegistryNative,
                SplitComponent::ToolRegistryNativeWeb,
                SplitComponent::ToolSchedule,
                SplitComponent::WebFetchHttp,
                SplitComponent::ToolTodo,
            ] {
                assert!(!component.allows(MirrorDirection::ToA, service));
                assert!(!component.allows(MirrorDirection::ToB, service));
            }
        }
    }

    #[test]
    fn tool_skill_authorizes_only_its_five_to_a_services() {
        for service in MirrorService::ALL {
            assert_eq!(
                SplitComponent::ToolSkill.allows(MirrorDirection::ToA, service),
                matches!(
                    service,
                    MirrorService::Agents
                        | MirrorService::Tools
                        | MirrorService::Skills
                        | MirrorService::WorkingDirectory
                        | MirrorService::AgentPreStep
                ),
                "unexpected ToolSkill ToA service {service:?}"
            );
            assert!(!SplitComponent::ToolSkill.allows(MirrorDirection::ToB, service));
        }
        assert!(
            !SplitComponent::ToolSkill.allows(MirrorDirection::ToA, MirrorService::SkillsProvider)
        );
    }

    #[test]
    fn skill_filesystem_authorizes_only_skills_provider_fs_and_fs_events_to_a() {
        for service in MirrorService::ALL {
            assert_eq!(
                SplitComponent::SkillFilesystem.allows(MirrorDirection::ToA, service),
                matches!(
                    service,
                    MirrorService::SkillsProvider | MirrorService::Fs | MirrorService::FsEvents
                ),
                "unexpected ToA service {service:?}"
            );
            assert!(!SplitComponent::SkillFilesystem.allows(MirrorDirection::ToB, service));
        }
        let all_components = [
            SplitComponent::ToolFs,
            SplitComponent::ToolBashPersistent,
            SplitComponent::FsLocal,
            SplitComponent::ToolRegistryNative,
            SplitComponent::ToolRegistryNativeWeb,
            SplitComponent::ToolSchedule,
            SplitComponent::WebFetchHttp,
            SplitComponent::ToolTodo,
            SplitComponent::SkillFilesystem,
            SplitComponent::ToolSkill,
        ];
        for component in all_components {
            let expected = matches!(
                component,
                SplitComponent::ToolFs | SplitComponent::SkillFilesystem
            );
            assert_eq!(
                component.allows(MirrorDirection::ToA, MirrorService::FsEvents),
                expected,
                "FsEvents ToA authorization for {component:?}"
            );
            assert!(!component.allows(MirrorDirection::ToB, MirrorService::FsEvents));
        }
    }
    #[test]
    fn tool_ask_user_authorizes_only_tools_and_user_questions_to_a() {
        for service in MirrorService::ALL {
            assert_eq!(
                SplitComponent::ToolAskUser.allows(MirrorDirection::ToA, service),
                matches!(service, MirrorService::Tools | MirrorService::UserQuestions),
                "unexpected ToolAskUser ToA service {service:?}"
            );
            assert!(!SplitComponent::ToolAskUser.allows(MirrorDirection::ToB, service));
        }
        let contract = web_agent_test_contract();
        assert_eq!(contract.methods.len(), 10);
        assert!(
            contract
                .methods
                .iter()
                .any(|method| method.name == "events")
        );
        assert!(
            contract
                .methods
                .iter()
                .any(|method| method.name == "questionProbe")
        );
        assert!(
            contract
                .methods
                .iter()
                .any(|method| method.name == "webFetch")
        );
        assert!(
            contract
                .methods
                .iter()
                .any(|method| method.name == "presentProbe")
        );
        assert!(contract.methods.iter().all(|method| method.name != "call"));
    }

    #[test]
    fn tool_present_authorizes_only_the_five_to_a_services() {
        for service in MirrorService::ALL {
            assert_eq!(
                SplitComponent::ToolPresent.allows(MirrorDirection::ToA, service),
                matches!(
                    service,
                    MirrorService::Tools
                        | MirrorService::ToolsResult
                        | MirrorService::Fs
                        | MirrorService::Agents
                        | MirrorService::WorkingDirectory
                ),
                "unexpected ToolPresent service {service:?}"
            );
            assert!(!SplitComponent::ToolPresent.allows(MirrorDirection::ToB, service));
        }
    }
}
