//! Shared two-process host for directly registered external tools.
//!
//! A owns the original plugin and its execute callbacks. B keeps the selected
//! official DSH application. The Kernel owns registration and withdrawal
//! of the translated tool in B; no direct A-to-B socket or model loop exists.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use kernel::{Kernel, Target};
use plugin_sdk::{ComponentError, host, prelude::*};
use serde_json::{Value, json};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;
use unified_adapter_interop::{
    BoxFuture, CallOptions, Contract, ContractInvoker, Interop, InteropError, Method, RoutedCall,
    WorkerHandle, WorkerRevocation, WorkerRevocationListener, WorkerSpec, current_request_id,
};

use crate::{
    contracts::{
        ContractDescriptor, DirectToolRegistration, DirectToolRegistrationService,
        STANDIN_COMPONENT, WORKER_MOUNT_CONTRACT,
    },
    host::{
        DEFAULT_CALL_TIMEOUT, DEFAULT_SCOPE, DshResult, WorkerSnapshot, ensure_mounted,
        web_agent_test_contract,
    },
    tool_fs::{
        WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD,
        worker_lifecycle_contract,
    },
};

pub const DIRECT_TOOL_MOUNT_COMPONENT: &str = "adapter.dsh.direct-tool.mount";
pub const DIRECT_TOOL_STANDIN_COMPONENT: &str = STANDIN_COMPONENT;

#[derive(Clone)]
struct DirectToolStandin {
    interop: Arc<Interop>,
    consumer: String,
    provider: String,
    descriptor: &'static ContractDescriptor,
}

type RegistrationCatalog = Arc<Mutex<BTreeMap<String, Value>>>;

impl DirectToolStandin {
    fn contract(&self) -> Contract {
        crate::standin::interop_contract(self.descriptor)
    }

    async fn provider_stopped(&self) -> bool {
        match self.interop.worker(&self.provider) {
            Some(worker) => worker.process_exited().await.unwrap_or(false),
            None => true,
        }
    }

    async fn call(
        &self,
        method: &'static str,
        payload: Value,
    ) -> unified_adapter_interop::Result<Value> {
        self.interop
            .call_remote(RoutedCall {
                consumer: self.consumer.clone(),
                provider: self.provider.clone(),
                contract: self.contract(),
                method: method.into(),
                payload,
                parent: current_request_id(),
                deadline: None,
            })
            .await
    }
}

impl DirectToolRegistration for DirectToolStandin {
    async fn configure(&self, description: Value) -> Result<Value> {
        Ok(self
            .call("configure", json!({ "description": description }))
            .await?)
    }

    async fn unconfigure(&self) -> Result<Value> {
        Ok(self.call("unconfigure", json!({})).await?)
    }

    async fn register(&self, description: Value) -> Result<Value> {
        Ok(self
            .call("register", json!({ "description": description }))
            .await?)
    }

    async fn restore(&self, description: Value) -> Result<Value> {
        Ok(self
            .call(
                "register",
                json!({ "description": description, "restore": true }),
            )
            .await?)
    }

    async fn unregister(&self, name: String) -> Result<Value> {
        Ok(self.call("unregister", json!({ "name": name })).await?)
    }

    async fn continue_hook(&self, token: String, event: Value) -> Result<Value> {
        Ok(self
            .call("continue", json!({ "token": token, "event": event }))
            .await?)
    }
}

/// Backend-independent control plane for direct external registrations.
///
/// Callers see only the Kernel service. The current provider translates the
/// descriptors into Node DSH registrations; a future Rust provider can occupy
/// the same seam without changing the plugin worker or this catalog logic.
#[derive(Clone)]
struct DirectToolControl {
    kernel: Arc<Kernel>,
    scope: String,
}

impl DirectToolControl {
    fn service(
        &self,
    ) -> unified_adapter_interop::Result<kernel::ServiceHandle<DirectToolRegistrationService>> {
        self.kernel
            .service::<DirectToolRegistrationService>(&self.scope)
            .ok_or_else(|| {
                InteropError::new(
                    "dependency_unavailable",
                    "direct tool registration is not assembled",
                )
            })
    }

    async fn configure(&self, description: Value) -> unified_adapter_interop::Result<Value> {
        let service = self.service()?;
        DirectToolRegistrationService::bind(&service)
            .configure(description)
            .await
            .map_err(registration_error)
    }

    async fn unconfigure(&self) -> unified_adapter_interop::Result<Value> {
        let service = self.service()?;
        DirectToolRegistrationService::bind(&service)
            .unconfigure()
            .await
            .map_err(registration_error)
    }

    async fn register(&self, description: Value) -> unified_adapter_interop::Result<Value> {
        let service = self.service()?;
        DirectToolRegistrationService::bind(&service)
            .register(description)
            .await
            .map_err(registration_error)
    }

    async fn unregister(&self, name: String) -> unified_adapter_interop::Result<Value> {
        let service = self.service()?;
        DirectToolRegistrationService::bind(&service)
            .unregister(name)
            .await
            .map_err(registration_error)
    }

    async fn continue_hook(
        &self,
        token: String,
        event: Value,
    ) -> unified_adapter_interop::Result<Value> {
        let service = self.service()?;
        DirectToolRegistrationService::bind(&service)
            .continue_hook(token, event)
            .await
            .map_err(registration_error)
    }
}

fn registration_error(error: ComponentError) -> InteropError {
    match error.downcast::<InteropError>() {
        Ok(error) => *error,
        Err(error) => InteropError::new("internal", error.to_string()),
    }
}

struct DirectToolInvoker {
    control: DirectToolControl,
    descriptor: &'static ContractDescriptor,
    catalog: RegistrationCatalog,
}

impl ContractInvoker for DirectToolInvoker {
    fn call(&self, call: RoutedCall) -> BoxFuture {
        let descriptor = self.descriptor;
        let result = (|| {
            if call.contract.service != descriptor.service
                || call.contract.version != descriptor.version.to_string()
                || !descriptor
                    .methods
                    .iter()
                    .any(|method| method.name == call.method)
            {
                return Err(InteropError::new(
                    "unsupported",
                    "method is outside the direct-tool registration descriptor",
                ));
            }
            Ok((
                self.control.clone(),
                self.catalog.clone(),
                call.method,
                call.payload,
            ))
        })();
        Box::pin(async move {
            let (control, catalog, method, payload) = result?;
            match method.as_str() {
                "configure" => {
                    let description = payload.get("description").cloned().ok_or_else(|| {
                        InteropError::new("invalid_request", "configure requires a description")
                    })?;
                    control.configure(description).await
                }
                "unconfigure" => control.unconfigure().await,
                "register" => {
                    let description = payload.get("description").cloned().ok_or_else(|| {
                        InteropError::new("invalid_request", "register requires a description")
                    })?;
                    let name = description
                        .pointer("/tools/0/name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            InteropError::new(
                                "invalid_request",
                                "direct-tool description has no tools[0].name",
                            )
                        })?
                        .to_owned();
                    let mut catalog = catalog.lock().await;
                    let previous = catalog.insert(name.clone(), description.clone());
                    match control.register(description.clone()).await {
                        Ok(value) => Ok(value),
                        Err(error) => {
                            if !error.started() {
                                if let Some(previous) = previous {
                                    catalog.insert(name, previous);
                                } else {
                                    catalog.remove(&name);
                                }
                            }
                            Err(error)
                        }
                    }
                }
                "unregister" => {
                    let name = payload.get("name").and_then(Value::as_str).ok_or_else(|| {
                        InteropError::new("invalid_request", "unregister requires a name")
                    })?;
                    let mut catalog = catalog.lock().await;
                    let value = control.unregister(name.into()).await?;
                    catalog.remove(name);
                    Ok(value)
                }
                "continue" => {
                    let token = payload
                        .get("token")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            InteropError::new("invalid_request", "continue requires a token")
                        })?;
                    let event = payload.get("event").cloned().ok_or_else(|| {
                        InteropError::new("invalid_request", "continue requires an event")
                    })?;
                    control.continue_hook(token.into(), event).await
                }
                _ => Err(InteropError::new(
                    "unsupported",
                    "unknown direct-tool registration method",
                )),
            }
        })
    }
}

fn register_standin(
    builder: &mut impl host::PluginRegistry,
    standin: DirectToolStandin,
) -> std::result::Result<(), kernel::AssemblyError> {
    let manifest =
        Manifest::new(DIRECT_TOOL_STANDIN_COMPONENT).provide::<DirectToolRegistrationService>(0);
    host::register(builder, manifest, move |ctx| {
        ctx.provide::<DirectToolRegistrationService>(standin.clone())
    })
}

fn has_hook_description(description: &Value) -> bool {
    description
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| !hooks.is_empty())
}

fn revoked(error: &InteropError) -> bool {
    matches!(
        error.code(),
        "dependency_unavailable" | "binding_retired" | "outcome_unknown"
    )
}

fn register_binding(
    builder: &mut impl host::PluginRegistry,
    standin: DirectToolStandin,
    catalog: RegistrationCatalog,
) -> std::result::Result<(), kernel::AssemblyError> {
    let manifest =
        Manifest::new(DIRECT_TOOL_MOUNT_COMPONENT).inject::<DirectToolRegistrationService>(0);
    host::register_async(builder, manifest, move |mut ctx| {
        let standin = standin.clone();
        let catalog = catalog.clone();
        Box::pin(async move {
            let _ = ctx.get(DirectToolRegistrationService)?;
            // The catalog starts empty. SDK registrations arrive only after
            // this component is mounted, so initial activation performs no
            // duplicate registration. Provider restart restores only
            // process-scoped tools; Claude session-scoped tools are recreated
            // by the native session.start hook.
            let descriptions = catalog.lock().await.values().cloned().collect::<Vec<_>>();
            for description in descriptions.into_iter().filter(|description| {
                description.get("sessionScoped").and_then(Value::as_bool) != Some(true)
            }) {
                let name = description
                    .pointer("/tools/0/name")
                    .and_then(Value::as_str)
                    .ok_or("direct-tool description has no tools[0].name")?
                    .to_owned();
                // Arm idempotent rollback before the external side effect. If
                // restoration fails, already-restored tools are withdrawn.
                let cleanup = standin.clone();
                ctx.defer_async(move |ctx| {
                    let standin = cleanup.clone();
                    Box::pin(async move {
                        let service = ctx
                            .get(DirectToolRegistrationService)?
                            .ok_or("direct tool registration is not assembled")?;
                        if let Err(error) = service.unregister(name).await {
                            match error.downcast::<InteropError>() {
                                Ok(error) => {
                                    if !revoked(&error) || !standin.provider_stopped().await {
                                        return Err(Box::new(error) as ComponentError);
                                    }
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        Ok(())
                    })
                });
                let service = ctx
                    .get(DirectToolRegistrationService)?
                    .ok_or("direct tool registration is not assembled")?;
                let _ = service.restore(description).await?;
            }
            Ok(())
        })
    })
}

struct ProviderState {
    handle: WorkerHandle,
    mounted: bool,
    cleanup_failed: bool,
}

struct ProviderShared {
    state: Mutex<ProviderState>,
    shutting_down: AtomicBool,
    withdrawal_fault: AtomicBool,
}

struct DirectToolRevocationListener {
    provider_id: String,
    shared: Weak<ProviderShared>,
    kernel: Weak<Kernel>,
    scope: String,
}

impl WorkerRevocationListener for DirectToolRevocationListener {
    fn worker_revoked(&self, revocation: WorkerRevocation) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        if shared.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let provider_id = self.provider_id.clone();
        let kernel = self.kernel.clone();
        let scope = self.scope.clone();
        tokio::spawn(async move {
            let mut provider = shared.state.lock().await;
            if shared.shutting_down.load(Ordering::Acquire) {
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
            let withdrawn = if shared.withdrawal_fault.load(Ordering::Acquire) {
                false
            } else {
                match kernel.upgrade() {
                    Some(kernel) => {
                        match kernel.set_target_async(&scope, Target::default()).await {
                            Ok(report) => ensure_mounted(&report).is_ok(),
                            Err(_) => false,
                        }
                    }
                    None => false,
                }
            };
            provider.cleanup_failed = !withdrawn;
        });
    }
}

/// Owns one direct-tool plugin process, one official DSH provider process, and
/// the Kernel registration that joins them.
pub struct DirectToolHost {
    interop: Arc<Interop>,
    kernel: Arc<Kernel>,
    scope: String,
    plugin: WorkerHandle,
    // Node deployment bootstrap and post-Kernel-withdrawal native draining.
    // Plugin-facing registration and Kernel-managed restoration use the
    // backend-independent DirectToolControl service seam instead.
    standin: DirectToolStandin,
    provider: Arc<ProviderShared>,
    registration: &'static ContractDescriptor,
    registration_payload: Value,
    catalog: RegistrationCatalog,
    plugin_mounted: bool,
    timeout: Duration,
    _revocation_listener: Arc<DirectToolRevocationListener>,
}

impl DirectToolHost {
    pub async fn start(
        root: impl AsRef<Path>,
        plugin_spec: WorkerSpec,
        provider_spec: WorkerSpec,
        registration: &'static ContractDescriptor,
        plugin_payload: Value,
    ) -> DshResult<Self> {
        let interop = Arc::new(Interop::new(root.as_ref())?);
        let timeout = DEFAULT_CALL_TIMEOUT;
        let started = Self::assemble(
            interop.clone(),
            plugin_spec,
            provider_spec,
            registration,
            plugin_payload,
            DEFAULT_SCOPE.into(),
            timeout,
        )
        .await;
        match started {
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
        registration: &'static ContractDescriptor,
        plugin_payload: Value,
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
        interop.bind_remote(
            provider_id.clone(),
            provider_id.clone(),
            Contract::new(
                "adapter.dsh.standin",
                "1",
                vec![Method::new("describe", false)],
            ),
        )?;
        interop.bind_remote(
            provider_id.clone(),
            provider_id.clone(),
            web_agent_test_contract(),
        )?;
        let catalog = RegistrationCatalog::default();
        let standin = DirectToolStandin {
            interop: interop.clone(),
            consumer: plugin_id.clone(),
            provider: provider_id.clone(),
            descriptor: registration,
        };
        let mut builder = host::builder();
        register_standin(&mut builder, standin.clone())?;
        register_binding(&mut builder, standin.clone(), catalog.clone())?;
        let kernel = Arc::new(builder.build());
        let control = DirectToolControl {
            kernel: kernel.clone(),
            scope: scope.clone(),
        };
        interop.bind(
            plugin_id,
            provider_id,
            crate::standin::interop_contract(registration),
            Arc::new(DirectToolInvoker {
                control: control.clone(),
                descriptor: registration,
                catalog: catalog.clone(),
            }),
        )?;
        // Core SDK services must be live before the original plugin's
        // register(api) runs. api.registerTool can therefore synchronously
        // reach B's native registry instead of being collected for later.
        let report = kernel
            .set_target_async(
                &scope,
                Target::from_ids(&[DIRECT_TOOL_STANDIN_COMPONENT, DIRECT_TOOL_MOUNT_COMPONENT]),
            )
            .await?;
        ensure_mounted(&report)?;
        let registration_payload = plugin
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                WORKER_MOUNT_METHOD,
                plugin_payload,
                CallOptions {
                    timeout: Some(timeout),
                    parent_request_id: None,
                },
            )
            .await?;
        if has_hook_description(&registration_payload) {
            control.configure(registration_payload.clone()).await?;
        }
        let provider_id = provider.id().to_owned();
        let provider_shared = Arc::new(ProviderShared {
            state: Mutex::new(ProviderState {
                handle: provider,
                mounted: true,
                cleanup_failed: false,
            }),
            shutting_down: AtomicBool::new(false),
            withdrawal_fault: AtomicBool::new(false),
        });
        let listener = Arc::new(DirectToolRevocationListener {
            provider_id,
            shared: Arc::downgrade(&provider_shared),
            kernel: Arc::downgrade(&kernel),
            scope: scope.clone(),
        });
        interop.on_worker_revoked(listener.clone());
        Ok(Self {
            interop,
            kernel,
            scope,
            plugin,
            standin,
            provider: provider_shared,
            registration,
            registration_payload,
            catalog,
            plugin_mounted: true,
            timeout,
            _revocation_listener: listener,
        })
    }

    pub fn plugin_worker(&self) -> WorkerSnapshot {
        WorkerSnapshot::from(&self.plugin)
    }

    pub fn kernel(&self) -> &Kernel {
        &self.kernel
    }

    pub fn scope(&self) -> &str {
        &self.scope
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

    /// Test-only fault switch for Kernel target withdrawal.
    #[doc(hidden)]
    pub fn set_provider_withdrawal_fault_for_test(&self, enabled: bool) {
        self.provider
            .withdrawal_fault
            .store(enabled, Ordering::Release);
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

    pub async fn provider_handle(&self) -> WorkerHandle {
        self.provider.state.lock().await.handle.clone()
    }

    pub fn plugin_handle(&self) -> WorkerHandle {
        self.plugin.clone()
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

    pub async fn describe_provider(&self) -> DshResult<Value> {
        let provider = self.provider.state.lock().await;
        Ok(provider
            .handle
            .call(
                "adapter.dsh.standin",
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

    /// Withdraw every currently registered native tool, including tools added
    /// later by a session-scoped SDK hook.
    async fn withdraw_catalog(&self) -> DshResult<()> {
        let names = self
            .catalog
            .lock()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for name in names {
            if let Err(error) = self.standin.unregister(name).await {
                match error.downcast::<InteropError>() {
                    Ok(error) => {
                        if !revoked(&error) || !self.standin.provider_stopped().await {
                            return Err(Box::new(error));
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    async fn unconfigure_hooks(&self) -> DshResult<()> {
        if !has_hook_description(&self.registration_payload)
            || !self
                .registration
                .methods
                .iter()
                .any(|method| method.name == "unconfigure")
        {
            return Ok(());
        }
        if let Err(error) = self.standin.unconfigure().await {
            match error.downcast::<InteropError>() {
                Ok(error) => {
                    if !revoked(&error) || !self.standin.provider_stopped().await {
                        return Err(Box::new(error));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Withdraw native B hooks/registrations first, then dispose A's plugin.
    pub async fn unmount_plugin(&mut self) -> DshResult<()> {
        if !self.plugin_mounted {
            return Ok(());
        }
        let report = self
            .kernel
            .set_target_async(&self.scope, Target::default())
            .await?;
        ensure_mounted(&report)?;
        self.withdraw_catalog().await?;
        self.unconfigure_hooks().await?;
        self.plugin
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                WORKER_UNMOUNT_METHOD,
                json!({}),
                CallOptions {
                    timeout: Some(self.timeout),
                    parent_request_id: None,
                },
            )
            .await?;
        self.plugin_mounted = false;
        self.catalog.lock().await.clear();
        Ok(())
    }

    /// Withdraw the Kernel target that owns B's translated registration.
    async fn withdraw_provider_target(&self) -> DshResult<()> {
        if self.provider.withdrawal_fault.load(Ordering::Acquire) {
            return Err(Box::new(InteropError::new(
                "internal",
                "injected provider target withdrawal failure",
            )));
        }
        let report = self
            .kernel
            .set_target_async(&self.scope, Target::default())
            .await?;
        ensure_mounted(&report)?;
        Ok(())
    }

    /// Stop B without disposing A. A's callbacks remain valid for a later epoch.
    pub async fn stop_provider(&self) -> DshResult<()> {
        let mut provider = self.provider.state.lock().await;
        if !provider.mounted && !provider.cleanup_failed {
            return Ok(());
        }
        if provider.mounted {
            self.interop.stop(provider.handle.id()).await?;
            provider.mounted = false;
        }
        match self.withdraw_provider_target().await {
            Ok(()) => {
                provider.cleanup_failed = false;
                Ok(())
            }
            Err(error) => {
                provider.cleanup_failed = true;
                Err(error)
            }
        }
    }

    pub async fn restart_provider(&self) -> DshResult<WorkerSnapshot> {
        let mut provider = self.provider.state.lock().await;
        if provider.mounted {
            return Err("provider is already mounted".into());
        }
        if !self.plugin_mounted {
            return Err("cannot restart the provider after the plugin was unmounted".into());
        }
        // Never restart over a failed crash/stop withdrawal; retry it first
        // while holding the same provider lock that serializes callbacks.
        if provider.cleanup_failed {
            self.withdraw_provider_target().await?;
            provider.cleanup_failed = false;
        }
        let next = self.interop.restart(provider.handle.id()).await?;
        let snapshot = WorkerSnapshot::from(&next);
        provider.handle = next;
        // Once spawn succeeds, the new process must remain stoppable even if
        // hook configuration or target assembly fails below. `mounted` tracks
        // that live provider responsibility, not merely completed activation.
        provider.mounted = true;
        if has_hook_description(&self.registration_payload) {
            // Bootstrap the newly spawned Node backend before its Kernel
            // provider is mounted. This is deployment setup, not the
            // plugin-facing registration control path.
            self.standin
                .configure(self.registration_payload.clone())
                .await?;
        }
        let report = self
            .kernel
            .set_target_async(
                &self.scope,
                Target::from_ids(&[DIRECT_TOOL_STANDIN_COMPONENT, DIRECT_TOOL_MOUNT_COMPONENT]),
            )
            .await?;
        ensure_mounted(&report)?;
        Ok(snapshot)
    }

    pub fn reference_stats(&self) -> unified_adapter_interop::ReferenceStats {
        self.interop.reference_stats()
    }

    pub fn registration_descriptor(&self) -> &'static ContractDescriptor {
        self.registration
    }

    pub fn registration_payload(&self) -> &Value {
        &self.registration_payload
    }

    pub async fn shutdown(mut self) -> DshResult<()> {
        self.provider.shutting_down.store(true, Ordering::Release);
        let _provider_guard = self.provider.state.lock().await;
        let mut failure: Option<ComponentError> = match self
            .kernel
            .set_target_async(&self.scope, Target::default())
            .await
        {
            Ok(report) => ensure_mounted(&report).err(),
            Err(error) => Some(Box::new(error) as ComponentError),
        };
        if let Err(error) = self.withdraw_catalog().await
            && failure.is_none()
        {
            failure = Some(error);
        }
        if let Err(error) = self.unconfigure_hooks().await
            && failure.is_none()
        {
            failure = Some(error);
        }
        if self.plugin_mounted
            && let Err(error) = self
                .plugin
                .call(
                    WORKER_MOUNT_CONTRACT,
                    "1",
                    WORKER_UNMOUNT_METHOD,
                    json!({}),
                    CallOptions {
                        timeout: Some(self.timeout),
                        parent_request_id: None,
                    },
                )
                .await
        {
            self.plugin_mounted = false;
            if failure.is_none() {
                failure = Some(Box::new(error) as ComponentError);
            }
        }
        self.kernel.collect_retired_async().await;
        if let Err(error) = self.interop.shutdown().await
            && failure.is_none()
        {
            failure = Some(Box::new(error) as ComponentError);
        }
        if let Some(error) = failure {
            Err(error)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::MethodDescriptor;

    const TEST_BACKEND_COMPONENT: &str = "adapter.dsh.direct-tool.test-backend";
    const TEST_REGISTRATION_METHODS: &[MethodDescriptor] = &[
        MethodDescriptor {
            name: "register",
            sync: false,
        },
        MethodDescriptor {
            name: "unregister",
            sync: false,
        },
    ];
    const TEST_REGISTRATION: ContractDescriptor = ContractDescriptor {
        service: "test.directTool",
        version: 1,
        methods: TEST_REGISTRATION_METHODS,
    };

    #[derive(Clone, Default)]
    struct MemoryRegistrationBackend {
        tools: Arc<Mutex<BTreeMap<String, Value>>>,
        restored: Arc<Mutex<Vec<String>>>,
    }

    impl MemoryRegistrationBackend {
        async fn install(&self, description: Value, restore: bool) -> Result<Value> {
            let name = description
                .pointer("/tools/0/name")
                .and_then(Value::as_str)
                .ok_or("missing test tool name")?
                .to_owned();
            self.tools.lock().await.insert(name.clone(), description);
            if restore {
                self.restored.lock().await.push(name.clone());
            }
            Ok(json!({ "name": name }))
        }
    }

    impl DirectToolRegistration for MemoryRegistrationBackend {
        async fn configure(&self, _description: Value) -> Result<Value> {
            Ok(Value::Null)
        }

        async fn unconfigure(&self) -> Result<Value> {
            Ok(Value::Null)
        }

        async fn register(&self, description: Value) -> Result<Value> {
            self.install(description, false).await
        }

        async fn restore(&self, description: Value) -> Result<Value> {
            self.install(description, true).await
        }

        async fn unregister(&self, name: String) -> Result<Value> {
            self.tools.lock().await.remove(&name);
            Ok(json!({ "name": name, "registered": false }))
        }

        async fn continue_hook(&self, _token: String, event: Value) -> Result<Value> {
            Ok(event)
        }
    }

    #[test]
    fn revoked_cleanup_is_limited_to_dead_provider_outcomes() {
        assert!(revoked(&InteropError::new(
            "dependency_unavailable",
            "gone"
        )));
        assert!(revoked(&InteropError::new("binding_retired", "old")));
        assert!(revoked(&InteropError::new("outcome_unknown", "unknown")));
        assert!(!revoked(&InteropError::new("internal", "cleanup failed")));
    }

    #[tokio::test]
    async fn control_plane_accepts_a_non_node_registration_backend() -> DshResult<()> {
        let backend = MemoryRegistrationBackend::default();
        let mut builder = host::builder();
        let manifest =
            Manifest::new(TEST_BACKEND_COMPONENT).provide::<DirectToolRegistrationService>(0);
        host::register(&mut builder, manifest, {
            let backend = backend.clone();
            move |ctx| ctx.provide::<DirectToolRegistrationService>(backend.clone())
        })?;
        let kernel = Arc::new(builder.build());
        let scope = "direct-tool-control-test".to_owned();
        let report = kernel
            .set_target_async(&scope, Target::from_ids(&[TEST_BACKEND_COMPONENT]))
            .await?;
        ensure_mounted(&report)?;

        let control = DirectToolControl {
            kernel: kernel.clone(),
            scope: scope.clone(),
        };
        let catalog = RegistrationCatalog::default();
        let invoker = DirectToolInvoker {
            control: control.clone(),
            descriptor: &TEST_REGISTRATION,
            catalog: catalog.clone(),
        };
        let description = json!({
            "tools": [{
                "name": "memory_tool",
                "description": "proves the backend seam without implementing Rust DSH",
                "parameters": { "type": "object" }
            }]
        });
        let call = |method: &str, payload: Value| RoutedCall {
            consumer: "original-plugin".into(),
            provider: "memory-backend".into(),
            contract: crate::standin::interop_contract(&TEST_REGISTRATION),
            method: method.into(),
            payload,
            parent: None,
            deadline: None,
        };

        invoker
            .call(call(
                "register",
                json!({ "description": description.clone() }),
            ))
            .await?;
        assert!(catalog.lock().await.contains_key("memory_tool"));
        assert!(backend.tools.lock().await.contains_key("memory_tool"));

        let service = control.service()?;
        DirectToolRegistrationService::bind(&service)
            .restore(description)
            .await
            .map_err(registration_error)?;
        assert_eq!(backend.restored.lock().await.as_slice(), &["memory_tool"]);

        invoker
            .call(call("unregister", json!({ "name": "memory_tool" })))
            .await?;
        assert!(catalog.lock().await.is_empty());
        assert!(backend.tools.lock().await.is_empty());

        let report = kernel.set_target_async(&scope, Target::default()).await?;
        ensure_mounted(&report)?;
        kernel.collect_retired_async().await;
        Ok(())
    }
}
