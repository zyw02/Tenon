mod accessor;
pub use accessor::{Accessor, AccessorClient, Property, Writable};
mod ctx;
mod registration;
mod registry;
pub use registry::Registry;
pub(crate) type LogContext = kernel::Context;
mod logging;
mod mixin;
pub use logging::{LogLevel, LogRecord, Logger, Logging};
pub use mixin::Mixin;
mod timer;
pub use timer::{Scheduled, Ticks, Timer};
pub mod events;
pub use events::{Event, EventOptions};
#[cfg(feature = "wire")]
pub mod channel;
#[cfg(feature = "wire")]
pub mod envelope;
#[cfg(feature = "wire")]
mod manifest;
#[cfg(feature = "wire")]
pub mod policy;
#[cfg(feature = "wire")]
pub use manifest::{HookMode, ManifestExt, Scope, plugin_json};

/// The external names from the shared service contract. No Rust accessor
/// names or implementation types are used on the wire.
pub trait Contract: kernel::ClientService {
    const MINOR: u16;
    const METHODS: &'static [&'static str];
    /// Rust aliases that a provider may publish for this activation.
    /// Aliases never add methods to the wire contract.
    const SCOPED_MIXINS: &'static [&'static str] = &[];
}

/// An asynchronous native entrypoint. The host creates a fresh plugin on
/// each activation and the kernel owns all registrations made during apply.
pub trait Plugin: Send + Sync + 'static {
    type Config: Send + Sync + 'static;
    /// Validate the proposed value before installing any effects. An error
    /// rejects the candidate and keeps the current assembly unchanged.
    fn validate(_config: &Self::Config) -> StartResult {
        Ok(())
    }
    fn apply(
        &self,
        ctx: &mut Ctx<'_, Setup>,
        config: &Self::Config,
    ) -> impl Future<Output = StartResult> + Send;
}

pub use kernel::{
    CallError, ComponentError, Concurrency, EffectGroup, EffectInfo, EmitError, Execution, Fiber,
    FiberState, ListenerDisposer, ListenerOptions, Load, Manifest, MessageError,
    MessageSubscription, PluginConfig, Provision, ProvisionState, Replication, ScheduleError,
    Scheduling, ScopeLabel, ServiceFuture, ServicePolicy, Setting, StartResult, TaskContext,
    TaskScope, TaskScopeStatus, TaskSignal, Topic, Update,
};
pub use plugin_macros::{accessor, event, plugin, service};
pub use ctx::{Call, ChildSlot, Cleanup, Ctx, Dependencies, EffectDisposer, Setup};

/// Application failures and kernel errors retain their original error type.
pub type Result<T> = std::result::Result<T, ComponentError>;

/// The host supplies one kernel to all components. No SDK-local registry.
pub mod host {
    use super::{Ctx, Manifest, Plugin, Setup, StartResult};
    pub use crate::registration::{PluginBatch, PluginRegistry};
    pub use kernel::{
        AssemblyError, BlockingLimits, CallOptions, ChannelLimits, ComponentSelection,
        ExecutionLoad, ExecutionResources, Kernel, KernelBuilder, Load, QueueLimits,
        ReconcileError, RouteGrant, Service, ServiceHandle, ServiceSchedule, Target, TargetReport,
        UnregisterError,
    };

    /// Used by a resident image adapter. Never carried in the guest ABI.
    #[cfg(feature = "wire")]
    #[doc(hidden)]
    pub fn activation_control(ctx: &Ctx<'_, Setup>) -> kernel::PluginControl {
        ctx.0.control()
    }

    pub fn builder() -> KernelBuilder {
        KernelBuilder::with_service_channels()
    }

    // Apply adapter restrictions after the caller has finished declaring
    // imports, groups and exports, regardless of the order of builder calls.
    fn prepare(manifest: Manifest) -> Manifest {
        #[cfg(feature = "wire")]
        let manifest = crate::discovery::restrict(manifest);
        manifest.with_dynamic_lookups()
    }

    /// Configure a fresh plugin for each activation using the host's executor.
    pub fn register_plugin<P: Plugin>(
        builder: &mut impl PluginRegistry,
        manifest: Manifest,
        factory: impl Fn() -> P + Send + Sync + 'static,
        config: P::Config,
    ) -> Result<(), AssemblyError> {
        let config = std::sync::Arc::new(config);
        builder
            .plugin_batch()
            .register_async(prepare(manifest), move |raw| {
                let plugin = std::sync::Arc::new(factory());
                let owner = plugin.clone();
                // Register this first so all effects unwind before the owner drops.
                raw.defer(move |_| {
                    drop(owner);
                    Ok(())
                });
                let config = config.clone();
                Box::pin(async move {
                    P::validate(&config)?;
                    plugin
                        .apply(&mut Ctx(raw.with_plugin_config(config.clone())), &config)
                        .await
                })
            })
    }

    /// Use a per-target configuration instead of a fixed factory argument.
    /// Equal configured_value selections retain the current instance.
    pub fn register_configured<P: Plugin>(
        builder: &mut impl PluginRegistry,
        manifest: Manifest,
        factory: impl Fn() -> P + Send + Sync + 'static,
    ) -> Result<(), AssemblyError> {
        builder
            .plugin_batch()
            .register_configured_async::<P::Config>(
                prepare(manifest),
                move |raw, config| {
                    let plugin = std::sync::Arc::new(factory());
                    let owner = plugin.clone();
                    raw.defer(move |_| {
                        drop(owner);
                        Ok(())
                    });
                    Box::pin(async move {
                        P::validate(config)?;
                        plugin.apply(&mut Ctx(raw.reborrow()), config).await
                    })
                },
            )
    }

    /// Mount an SDK entrypoint through the existing kernel component factory.
    pub fn register(
        builder: &mut impl PluginRegistry,
        manifest: Manifest,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<(), AssemblyError> {
        builder
            .plugin_batch()
            .register(prepare(manifest), move |raw| {
                apply(&mut Ctx(raw.reborrow()))
            })
    }
    /// The setup view remains owned by this activation across awaits.
    pub fn register_async(
        builder: &mut impl PluginRegistry,
        manifest: Manifest,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> crate::ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), AssemblyError> {
        builder
            .plugin_batch()
            .register_async(prepare(manifest), move |raw| {
                apply(Ctx(raw.reborrow()))
            })
    }
    /// Synchronous setup with a host-selected, typed configuration.
    pub fn register_with<C: Send + Sync + 'static>(
        builder: &mut impl PluginRegistry,
        manifest: Manifest,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> std::result::Result<(), AssemblyError> {
        builder
            .plugin_batch()
            .register_configured(prepare(manifest), move |raw, config| {
                apply(&mut Ctx(raw.reborrow()), config)
            })
    }
    /// Configured asynchronous entrypoint. Publication remains part of the
    /// kernel's target transaction, including cancellation and rollback.
    pub fn register_with_async<C: Send + Sync + 'static>(
        builder: &mut impl PluginRegistry,
        manifest: Manifest,
        apply: impl for<'a> Fn(Ctx<'a, Setup>, &'a C) -> crate::ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), AssemblyError> {
        builder
            .plugin_batch()
            .register_configured_async(prepare(manifest), move |raw, config| {
                apply(Ctx(raw.reborrow()), config)
            })
    }
}

/// Derives for shared DTOs, also available when compiling an independent image.
#[cfg(feature = "wire")]
pub use serde;
#[cfg(feature = "wire")]
pub use serde_json::Value;

#[doc(hidden)]
pub mod __private {
    pub use crate::ctx::ClientSource;
    #[cfg(feature = "wire")]
    pub use crate::manifest::hook_contract;
    pub use crate::mixin::check_mixin;
    pub use kernel::{
        CallContext, ClientService, Service, ServiceFuture, ServiceId, ServiceProxy, TopicId,
    };
    #[cfg(feature = "wire")]
    pub use serde_json;
}
