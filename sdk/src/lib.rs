#![forbid(unsafe_code)]
//! One author API for resident and independently built Rust plugins.
//! The product build selects the backend. Service, event and Hook declarations
//! and the plugin entrypoint stay in the same source file.
//!
//! The caller's client cannot be saved for a later activation.
//! ```compile_fail
//! use plugin_sdk::prelude::*;
//! #[service(key = "memory", version = "1.0", accessor = "memory")]
//! pub trait Memory {
//!     fn search(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String>;
//! }
//! fn leak(ctx: &Ctx<'_, Call>) -> MemoryClient<'static> {
//!     ctx.memory()
//! }
//! ```

#[cfg(any(plugin_image, feature = "wire"))]
extern crate self as plugin_sdk;
#[cfg(any(plugin_image, feature = "wire"))]
mod infrastructure;

// The dylib build intentionally has no dependency on the kernel. The build
// driver links the pinned ABI privately while the plugin imports plugin_sdk.
#[cfg(plugin_image)]
include!("image.rs");
#[cfg(not(plugin_image))]
include!("resident.rs");

#[cfg(all(not(plugin_image), feature = "wire"))]
mod affinity_rules;
#[cfg(all(not(plugin_image), feature = "wire"))]
mod affinity_values;
#[cfg(all(not(plugin_image), feature = "wire"))]
mod routing_values;

mod lookup;
pub use lookup::Get;

#[doc(hidden)]
pub mod compat {
    #[cfg(not(plugin_image))]
    pub use crate::ctx::TypedGet as Get;
    #[cfg(plugin_image)]
    pub use plugin_abi::services::TypedGet as Get;
}

#[cfg(any(plugin_image, feature = "wire"))]
pub mod discovery;

/// Import the same plugin vocabulary in either build mode. Keep the portable
/// surface here, so neither backend can grow a second author-facing prelude.
pub mod prelude {
    #[cfg(not(plugin_image))]
    pub use crate::plugin;
    pub use crate::{
        Accessor, Cleanup, LogLevel, Logging, Scheduled, ServicePolicy, Setting, Timer, accessor,
    };
    pub use crate::{
        Call, Concurrency, Ctx, EffectDisposer, EventOptions, Execution, Fiber, FiberState,
        ListenerOptions, PluginConfig, Replication, Result, Scheduling, ScopeLabel, ServiceFuture,
        Setup, StartResult, Update, event, service,
    };
    #[cfg(not(plugin_image))]
    pub use crate::{CallError, EmitError, Manifest, Plugin, ScheduleError, export_plugin};
    pub use crate::{
        ChildSlot, EffectGroup, EffectInfo, Get, Provision, ProvisionState, TaskScope, TaskSignal,
    };
    #[cfg(all(not(plugin_image), feature = "wire"))]
    pub use crate::{ManifestExt, Scope};
    #[cfg(all(not(plugin_image), feature = "wire"))]
    pub use crate::{RoutingExt, routing::Classify};
}

#[cfg(not(plugin_image))]
/// Export one Rust plugin module. The default form uses the plugin's default
/// configuration. The typed form accepts a configuration from the host.
/// No dynamic-library symbols or unsafe entrypoints are generated.
#[macro_export]
macro_rules! export_plugin {
    ($manifest:path, $factory:expr $(,)?) => {
        pub fn plugin_manifest() -> $crate::Manifest {
            $manifest()
        }
        pub fn register(
            builder: &mut impl $crate::host::PluginRegistry,
        ) -> ::core::result::Result<(), $crate::host::AssemblyError> {
            $crate::host::register_plugin(
                builder,
                plugin_manifest(),
                $factory,
                ::core::default::Default::default(),
            )
        }
    };
    ($manifest:path, $factory:expr, config = $config:ty $(,)?) => {
        pub fn plugin_manifest() -> $crate::Manifest {
            $manifest()
        }
        pub fn register(
            builder: &mut impl $crate::host::PluginRegistry,
            config: $config,
        ) -> ::core::result::Result<(), $crate::host::AssemblyError> {
            $crate::host::register_plugin(builder, plugin_manifest(), $factory, config)
        }
    };
}
