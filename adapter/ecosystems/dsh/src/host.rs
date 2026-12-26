//! Real kernel assembly and independent process supervision for the DSH M0.

use std::{path::Path, sync::Arc, time::Duration};

use aios_adapter_interop::{Contract, Interop, Method, WorkerHandle, WorkerSpec};
use kernel::{Kernel, Target, TargetReport};
use plugin_sdk::host;
use serde_json::{Value, json};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;

use crate::{
    contracts::{
        ContractDescriptor, FS_LOCAL_COMPONENT, FS_LOCAL_CONTRACTS, STANDIN_COMPONENT,
        TOOL_BASH_COMPONENT, TOOL_BASH_CONTRACTS, TOOL_FS_COMPONENT, TOOL_FS_CONTRACTS,
        TOOL_REGISTRY_COMPONENT, TOOL_REGISTRY_CONTRACTS, WORKER_MOUNT_CONTRACT,
    },
    invoker::KernelInvoker,
    standin::{Standin, interop_contract},
    tool_fs::{WORKER_DESCRIBE_METHOD, worker_lifecycle_contract},
};

pub const DEFAULT_SCOPE: &str = "adapter.dsh.sdk-minimal";
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

pub type DshResult<T> = std::result::Result<T, plugin_sdk::ComponentError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplitComponent {
    ToolFs,
    ToolBashPersistent,
    FsLocal,
    ToolRegistryNative,
}

impl SplitComponent {
    fn component_id(self) -> &'static str {
        match self {
            Self::ToolFs => TOOL_FS_COMPONENT,
            Self::ToolBashPersistent => TOOL_BASH_COMPONENT,
            Self::FsLocal => FS_LOCAL_COMPONENT,
            Self::ToolRegistryNative => TOOL_REGISTRY_COMPONENT,
        }
    }

    fn contracts(self) -> &'static [ContractDescriptor] {
        match self {
            Self::ToolFs => TOOL_FS_CONTRACTS,
            Self::ToolBashPersistent => TOOL_BASH_CONTRACTS,
            Self::FsLocal => FS_LOCAL_CONTRACTS,
            Self::ToolRegistryNative => TOOL_REGISTRY_CONTRACTS,
        }
    }

    fn is_reverse(self) -> bool {
        matches!(self, Self::FsLocal)
    }

    fn register(
        self,
        builder: &mut impl host::PluginRegistry,
        worker: WorkerHandle,
        timeout: Duration,
    ) -> std::result::Result<(), kernel::AssemblyError> {
        match self {
            Self::ToolFs => crate::tool_fs::register(builder, worker, timeout),
            Self::ToolBashPersistent => crate::tool_bash::register(builder, worker, timeout),
            Self::FsLocal => crate::fs_local::register(builder, worker, timeout),
            Self::ToolRegistryNative => crate::tool_registry::register(builder, worker, timeout),
        }
    }

    async fn mount(
        self,
        worker: &WorkerHandle,
        timeout: Duration,
    ) -> std::result::Result<Value, aios_adapter_interop::InteropError> {
        match self {
            Self::ToolFs => crate::tool_fs::mount(worker, timeout).await,
            Self::ToolBashPersistent => crate::tool_bash::mount(worker, timeout).await,
            Self::FsLocal => crate::fs_local::mount(worker, timeout).await,
            Self::ToolRegistryNative => crate::tool_registry::mount(worker, timeout).await,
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
}

/// Owns one Rust kernel and two workers with independent failure domains.
/// Removing B changes only the kernel provider branch; A is stopped exclusively
/// by interop shutdown or an explicit A lifecycle operation.
pub struct DshHost {
    interop: Arc<Interop>,
    kernel: Arc<Kernel>,
    scope: String,
    plugin: WorkerHandle,
    component: SplitComponent,
    provider: Mutex<ProviderState>,
    timeout: Duration,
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
        Self::start_component_in_scope(
            root,
            plugin_spec,
            provider_spec,
            component,
            DEFAULT_SCOPE,
            DEFAULT_CALL_TIMEOUT,
        )
        .await
    }

    pub async fn start_in_scope(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        scope: impl Into<String>,
        timeout: Duration,
    ) -> DshResult<Self> {
        Self::start_component_in_scope(
            root,
            plugin_spec,
            provider_spec,
            SplitComponent::ToolFs,
            scope,
            timeout,
        )
        .await
    }

    pub async fn start_component_in_scope(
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
                // Startup is transactional at the process boundary even when a
                // worker or a later kernel mount failed after partial progress.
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

        // Worker A exposes only host lifecycle operations. Each selected
        // component receives its own direction-specific service bindings below.
        interop.bind_remote(
            plugin_id.clone(),
            plugin_id.clone(),
            worker_lifecycle_contract(),
        )?;
        interop.bind_remote(
            provider_id.clone(),
            provider_id.clone(),
            Contract::new(
                "adapter.dsh.standin",
                "1",
                vec![Method::new("describe", false)],
            ),
        )?;
        let (consumer, route_provider) = if component.is_reverse() {
            (provider_id.clone(), plugin_id.clone())
        } else {
            (plugin_id.clone(), provider_id.clone())
        };
        let standin = Standin::new(interop.clone(), consumer.clone(), route_provider.clone());
        let mut builder = host::builder();
        if component.is_reverse() {
            crate::standin::register_fs(&mut builder, standin)?;
        } else {
            crate::standin::register(&mut builder, standin)?;
        }
        component.register(&mut builder, plugin.clone(), timeout)?;
        let kernel = Arc::new(builder.build());
        for descriptor in component.contracts() {
            interop.bind(
                consumer.clone(),
                route_provider.clone(),
                interop_contract(descriptor),
                Arc::new(KernelInvoker::new(
                    kernel.clone(),
                    scope.clone(),
                    descriptor,
                )),
            )?;
        }
        let report = kernel
            .set_target_async(
                &scope,
                Target::from_ids(&[STANDIN_COMPONENT, component.component_id()]),
            )
            .await?;
        ensure_mounted(&report)?;
        component.mount(&plugin, timeout).await?;

        Ok(Self {
            interop,
            kernel,
            scope,
            plugin,
            component,
            provider: Mutex::new(ProviderState {
                handle: provider,
                mounted: true,
            }),
            timeout,
        })
    }

    pub fn kernel(&self) -> &Kernel {
        &self.kernel
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn plugin_worker(&self) -> WorkerSnapshot {
        WorkerSnapshot::from(&self.plugin)
    }

    pub async fn provider_worker(&self) -> WorkerSnapshot {
        WorkerSnapshot::from(&self.provider.lock().await.handle)
    }

    /// Return A's stable epoch handle for explicit authorization counterexamples.
    pub fn plugin_handle(&self) -> WorkerHandle {
        self.plugin.clone()
    }

    /// Return B's current epoch handle for authorization and stale-epoch tests.
    pub async fn provider_handle(&self) -> WorkerHandle {
        self.provider.lock().await.handle.clone()
    }

    /// Inspect B's actual native services and invocation counts.
    pub async fn describe_provider(&self) -> DshResult<Value> {
        let provider = self.provider.lock().await;
        Ok(provider
            .handle
            .call(
                "adapter.dsh.standin",
                "1",
                "describe",
                json!({}),
                aios_adapter_interop::CallOptions {
                    timeout: Some(self.timeout),
                    parent_request_id: None,
                },
            )
            .await?)
    }

    /// Take B's private SDK JSON-RPC streams. Interop frames never use them.
    pub async fn take_provider_stdio(&self) -> DshResult<(ChildStdin, ChildStdout)> {
        let provider = self.provider.lock().await;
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

    /// Inspect A's actual Cordis mounts, not the Rust target's intentions.
    pub async fn describe_plugin(&self) -> DshResult<Value> {
        Ok(self
            .plugin
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                WORKER_DESCRIBE_METHOD,
                json!({}),
                aios_adapter_interop::CallOptions {
                    timeout: Some(self.timeout),
                    parent_request_id: None,
                },
            )
            .await?)
    }

    /// Retire only A's mounted branch while B remains available. This is used
    /// by lifecycle tests and by products that remove a tool intentionally.
    pub async fn unmount_plugin(&self) -> DshResult<()> {
        let report = self
            .kernel
            .set_target_async(&self.scope, Target::from_ids(&[STANDIN_COMPONENT]))
            .await?;
        if let Some(failures) = startup_failure(&report) {
            return Err(failures.into());
        }
        Ok(())
    }

    /// Stop B, fail its in-flight calls, and withdraw the provider/consumer
    /// branch without stopping or restarting A.
    pub async fn stop_provider(&self) -> DshResult<()> {
        let mut provider = self.provider.lock().await;
        if !provider.mounted {
            return Ok(());
        }
        self.interop.stop(provider.handle.id()).await?;
        provider.mounted = false;
        let report = self
            .kernel
            .set_target_async(
                &self.scope,
                Target::from_ids(&[self.component.component_id()]),
            )
            .await?;
        // A missing required provider is the expected suspended state here;
        // startup failures are not.
        if let Some(failures) = startup_failure(&report) {
            return Err(failures.into());
        }
        Ok(())
    }

    /// Start a fresh B epoch and let the kernel reactivate the selected
    /// component, which issues a new mount rather than replaying old work.
    pub async fn restart_provider(&self) -> DshResult<WorkerSnapshot> {
        let mut provider = self.provider.lock().await;
        if provider.mounted {
            return Err("provider is already mounted".into());
        }
        let next = self.interop.restart(provider.handle.id()).await?;
        let snapshot = WorkerSnapshot::from(&next);
        provider.handle = next;
        let report = self
            .kernel
            .set_target_async(
                &self.scope,
                Target::from_ids(&[STANDIN_COMPONENT, self.component.component_id()]),
            )
            .await?;
        ensure_mounted(&report)?;
        self.component.mount(&self.plugin, self.timeout).await?;
        provider.mounted = true;
        Ok(snapshot)
    }

    /// Unmount A before closing either process, then reap kernel cleanup and
    /// remove both workers' sockets through the interop supervisor.
    pub async fn shutdown(self) -> DshResult<()> {
        let mut failure: Option<plugin_sdk::ComponentError> = match self
            .kernel
            .set_target_async(&self.scope, Target::default())
            .await
        {
            Ok(report) => startup_failure(&report).map(|message| {
                Box::new(std::io::Error::other(message)) as plugin_sdk::ComponentError
            }),
            Err(error) => Some(Box::new(error) as plugin_sdk::ComponentError),
        };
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
            component: TOOL_FS_COMPONENT,
            reason: kernel::SuspensionReason::Unavailable,
        });
        assert!(ensure_mounted(&report).is_err());

        let mut report = TargetReport::default();
        report
            .startup_failures
            .insert(STANDIN_COMPONENT, "boom".into());
        assert_eq!(
            startup_failure(&report).unwrap(),
            "adapter.dsh.standin: boom"
        );
    }
}
