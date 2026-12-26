//! Real kernel assembly and independent process supervision for DSH splits.

use std::{path::Path, sync::Arc, time::Duration};

use aios_adapter_interop::{CallOptions, Contract, Interop, Method, WorkerHandle, WorkerSpec};
use kernel::{Kernel, Target, TargetReport};
use plugin_sdk::host;
use serde_json::{Value, json};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;

use crate::{
    contracts::WORKER_MOUNT_CONTRACT,
    invoker::KernelInvoker,
    mirror::{MirrorDirection, MirrorService, ServiceMirror, register_proxy_components},
    standin::interop_contract,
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
    fn allows(self, direction: MirrorDirection, service: MirrorService) -> bool {
        match self {
            Self::ToolFs => {
                direction == MirrorDirection::ToA
                    && matches!(
                        service,
                        MirrorService::Fs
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
            Self::ToolRegistryNative => {
                direction == MirrorDirection::ToA && service == MirrorService::ToolRoot
            }
        }
    }

    async fn mount(
        self,
        worker: &WorkerHandle,
        timeout: Duration,
    ) -> Result<Value, aios_adapter_interop::InteropError> {
        match self {
            Self::ToolFs => crate::tool_fs::mount(worker, timeout).await,
            Self::ToolBashPersistent => crate::tool_bash::mount(worker, timeout).await,
            Self::FsLocal => crate::fs_local::mount(worker, timeout).await,
            Self::ToolRegistryNative => crate::tool_registry::mount(worker, timeout).await,
        }
    }

    async fn unmount(
        self,
        worker: &WorkerHandle,
        timeout: Duration,
    ) -> Result<(), aios_adapter_interop::InteropError> {
        match self {
            Self::ToolFs => crate::tool_fs::unmount(worker, timeout).await,
            Self::ToolBashPersistent => crate::tool_bash::unmount(worker, timeout).await,
            Self::FsLocal => crate::fs_local::unmount(worker, timeout).await,
            Self::ToolRegistryNative => crate::tool_registry::unmount(worker, timeout).await,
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

/// Owns two native Cordis runtimes and one Rust Kernel. Service availability is
/// mirrored from real native snapshots; business fibers remain owned by Cordis.
pub struct DshHost {
    interop: Arc<Interop>,
    kernel: Arc<Kernel>,
    scope: String,
    plugin: WorkerHandle,
    component: SplitComponent,
    provider: Mutex<ProviderState>,
    mirror: Arc<ServiceMirror>,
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
        let host =
            Self::start_component_unmounted(root, plugin_spec, provider_spec, component).await?;
        host.mount_plugin().await?;
        host.wait_plugin_active().await?;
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
        Self::start_component_unmounted_in_scope(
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
        let host = Self::start_component_unmounted_in_scope(
            root,
            plugin_spec,
            provider_spec,
            SplitComponent::ToolFs,
            scope,
            timeout,
        )
        .await?;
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
        let mirror = Arc::new(ServiceMirror::new(
            interop.clone(),
            kernel.clone(),
            scope.clone(),
            plugin.clone(),
            provider.clone(),
        ));
        mirror.install_bindings()?;

        for service in MirrorService::ALL {
            if !component.allows(MirrorDirection::ToA, service)
                && !component.allows(MirrorDirection::ToB, service)
            {
                continue;
            }
            let descriptor = service.descriptor();
            for (direction, consumer, provider) in [
                (MirrorDirection::ToA, &plugin_id, &provider_id),
                (MirrorDirection::ToB, &provider_id, &plugin_id),
            ] {
                if !component.allows(direction, service) {
                    continue;
                }
                interop.bind(
                    consumer.clone(),
                    provider.clone(),
                    interop_contract(descriptor),
                    Arc::new(KernelInvoker::new(
                        kernel.clone(),
                        mirror.scope(direction),
                        descriptor,
                    )),
                )?;
            }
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

        // Flush only after every binding exists. Reports are full snapshots of
        // actual ACTIVE native services, never declarations from a config file.
        mirror.flush(&provider).await?;
        mirror.flush(&plugin).await?;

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
            mirror,
            timeout,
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
        WorkerSnapshot::from(&self.provider.lock().await.handle)
    }

    pub fn plugin_handle(&self) -> WorkerHandle {
        self.plugin.clone()
    }

    pub async fn provider_handle(&self) -> WorkerHandle {
        self.provider.lock().await.handle.clone()
    }

    pub async fn mount_plugin(&self) -> DshResult<Value> {
        Ok(self.component.mount(&self.plugin, self.timeout).await?)
    }

    async fn wait_plugin_active(&self) -> DshResult<()> {
        tokio::time::timeout(self.timeout, async {
            loop {
                let description = self.describe_plugin().await?;
                match description["mounts"][0]["fiberState"].as_u64() {
                    Some(2) => return Ok(()),
                    Some(3) => return Err(format!("plugin entered FAILED: {description}").into()),
                    _ => tokio::time::sleep(Duration::from_millis(25)).await,
                }
            }
        })
        .await
        .map_err(|_| "plugin did not become ACTIVE before the mount timeout")?
    }

    pub async fn describe_provider(&self) -> DshResult<Value> {
        let provider = self.provider.lock().await;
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
        Ok(())
    }

    /// Stop B and clear only the services that its real process supplied. A's
    /// native Cordis decides how dependent fibers unload and wait.
    pub async fn stop_provider(&self) -> DshResult<()> {
        let mut provider = self.provider.lock().await;
        if !provider.mounted {
            return Ok(());
        }
        self.interop.stop(provider.handle.id()).await?;
        provider.mounted = false;
        self.mirror.worker_stopped(provider.handle.id()).await?;
        Ok(())
    }

    /// Advance B's epoch and synchronize its fresh native snapshot. A keeps
    /// its existing pending fiber and Cordis performs any native reactivation.
    pub async fn restart_provider(&self) -> DshResult<WorkerSnapshot> {
        let mut provider = self.provider.lock().await;
        if provider.mounted {
            return Err("provider is already mounted".into());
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

    pub async fn shutdown(self) -> DshResult<()> {
        let mut failure: Option<plugin_sdk::ComponentError> = None;
        for direction in [MirrorDirection::ToA, MirrorDirection::ToB] {
            match self
                .kernel
                .set_target_async(&self.mirror.scope(direction), Target::default())
                .await
            {
                Ok(report) => {
                    if failure.is_none() {
                        failure = startup_failure(&report).map(|message| {
                            Box::new(std::io::Error::other(message)) as plugin_sdk::ComponentError
                        });
                    }
                }
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(Box::new(error) as plugin_sdk::ComponentError);
                    }
                }
            }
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
}
