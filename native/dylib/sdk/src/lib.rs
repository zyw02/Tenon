//! Internal dylib ABI shared by the loader and the plugin-sdk build driver.
//! Plugin source should import `plugin_sdk::prelude::*` in both build modes.
//! Only owned values with known destructors can leave an invocation.
use std::future::Future;
use std::pin::Pin;
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod child;
#[cfg(feature = "services")]
pub use child::{ChildReport, ChildSlot};
#[cfg(feature = "services")]
mod accessor;
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod task;
#[cfg(feature = "services")]
pub use task::{Load, TaskContext, TaskScope, TaskScopeStatus, TaskSignal};
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod alarm;
#[cfg(feature = "services")]
pub use accessor::{Accessor, AccessorClient, Property, Writable};
#[cfg(feature = "services")]
mod cleanup;
#[cfg(feature = "services")]
pub use cleanup::Cleanup;
#[cfg(feature = "services")]
#[doc(hidden)]
pub use cleanup::Deferred;
#[cfg(feature = "services")]
pub(crate) type LogContext = InstanceId;
#[cfg(feature = "services")]
#[path = "../../../../sdk/src/logging.rs"]
mod logging;
#[cfg(feature = "services")]
pub use logging::{LogLevel, LogRecord, Logger, Logging};
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod config;
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod view;
#[cfg(feature = "services")]
pub use view::{InstanceId, Mixin, ServicePolicy, Setting};
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod provision;
#[cfg(feature = "services")]
pub use config::{PluginConfig, Update};
#[cfg(feature = "services")]
pub use provision::{Provision, ProvisionState};
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod effects;
#[cfg(feature = "services")]
pub use effects::{EffectGroup, EffectInfo};
#[cfg(feature = "services")]
#[path = "../../../../sdk/src/affinity_rules.rs"]
mod affinity_rules;
#[cfg(feature = "services")]
#[path = "../../../../sdk/src/affinity_values.rs"]
mod affinity_values;
#[cfg(feature = "services")]
pub mod events;
#[cfg(feature = "services")]
mod receipt;
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod routing;
#[cfg(feature = "services")]
#[path = "../../../../sdk/src/routing_values.rs"]
mod routing_values;
#[cfg(feature = "services")]
#[doc(hidden)]
pub mod scope;
#[cfg(feature = "services")]
pub mod services;
#[cfg(feature = "services")]
pub use events::{
    Event, EventOptions, ListenerDisposer, ListenerOptions, MessageSubscription, ServiceFuture,
};
// Low-level fixtures import this crate directly. In a prepared kit only
// the compiler facade should depend on the entry macro's Rust metadata.
#[cfg(all(feature = "services", not(plugin_sdk_runtime)))]
pub use plugin_entry::image_plugin as plugin;
#[cfg(feature = "services")]
#[doc(hidden)]
pub use plugin_macros::image_shared_service as __shared_service;
#[cfg(feature = "services")]
pub use plugin_macros::{
    image_accessor as accessor, image_event as event, image_service as service,
};
#[cfg(feature = "services")]
pub use scope::{Dependencies, EffectDisposer, Fiber, FiberState, Registry, ScopeLabel};
#[cfg(feature = "services")]
pub use serde;
#[cfg(feature = "services")]
pub use services::{
    Call, Concurrency, Ctx, Execution, Replication, Scheduling, Setup, StartResult,
};
#[cfg(feature = "services")]
pub mod prelude {
    #[cfg(not(plugin_sdk_runtime))]
    pub use crate::plugin;
    pub use crate::services::TypedGet;
    pub use crate::{Accessor, Cleanup, EffectGroup, EffectInfo, LogLevel, Logging, accessor};
    pub use crate::{
        Call, Concurrency, Ctx, EffectDisposer, EventOptions, Execution, Fiber, FiberState,
        ListenerOptions, PluginConfig, Replication, Result, Scheduling, ScopeLabel, ServiceFuture,
        Setup, StartResult, Update, event, service,
    };
    pub use crate::{Provision, ProvisionState};
}
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub text: String,
    pub call_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub text: String,
    pub call_id: String,
}

#[derive(Clone)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    #[doc(hidden)]
    pub fn new(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
}

pub trait Plugin: Sized + 'static {
    fn start(ctx: &mut Context<'_>, config: String) -> Result<Self>;
    fn call(&mut self, request: Request) -> impl Future<Output = Result<Reply>>;
    fn stop(&mut self) -> Result<()> {
        Ok(())
    }
}

pub struct Context<'a>(&'a mut dyn bridge::Registrar);

/// A timer owned by the host. No second copy of Tokio, worker, background
/// job or thread-local runtime is required inside the plugin image.
#[derive(Clone, Copy)]
pub struct Timer(bridge::Sleep);

impl Timer {
    /// Poll on the same shared owner that supplied this timer. Dropping the
    /// wait cancels it without leaving a callback in the plugin image.
    pub async fn sleep(&self, delay: std::time::Duration) {
        (self.0)(delay).await
    }
}

impl<'a> Context<'a> {
    #[doc(hidden)]
    pub fn new(registrar: &'a mut dyn bridge::Registrar) -> Self {
        Self(registrar)
    }
    pub fn after(&mut self, hook: impl FnMut(&mut Reply) -> Result<()> + 'static) {
        self.0.after(Box::new(hook))
    }
    /// Available on shared cooperative owners. A dedicated owner returns None.
    pub fn timer(&self) -> Option<Timer> {
        self.0.timer().map(Timer)
    }
    /// Work is staged until the kernel commits this component.
    pub fn spawn(&mut self, task: impl FnOnce(Stop) -> Result<()> + Send + 'static) {
        self.0.spawn(Box::new(task))
    }
}

#[doc(hidden)]
pub mod bridge {
    use super::*;
    pub const ID: &str = env!("SDK_ID");
    pub const STD: &str = env!("SDK_STD");
    #[inline(never)]
    pub fn runtime_id() -> &'static str {
        ID
    }
    pub type Hook = Box<dyn FnMut(&mut Reply) -> Result<()>>;
    pub type Job = Box<dyn FnOnce(Stop) -> Result<()> + Send>;
    pub type Sleep = fn(std::time::Duration) -> Pin<Box<dyn Future<Output = ()>>>;
    pub trait Registrar {
        #[cfg(feature = "services")]
        fn cleanup_status(&self) -> crate::scope::CleanupStatus;
        fn after(&mut self, hook: Hook);
        fn spawn(&mut self, job: Job);
        fn timer(&self) -> Option<Sleep> {
            None
        }
        #[cfg(feature = "services")]
        fn check_description(&self, _: &crate::services::Description) -> Result<()> {
            Ok(())
        }
    }
    pub type Pending<'a> = Pin<Box<dyn Future<Output = Result<Reply>> + 'a>>;
    /// These objects never leave the generation's owner thread.
    pub trait Local {
        fn call(&mut self, request: Request) -> Pending<'_>;
        fn stop(&mut self) -> Result<()>;
        /// The loader owns this future and never publishes a partial table.
        #[cfg(feature = "services")]
        fn initialize(&mut self) -> Option<crate::ServiceFuture<'_, Result<()>>> {
            None
        }
        #[cfg(feature = "services")]
        fn services(&self) -> Option<&crate::services::Table> {
            None
        }
    }
    impl<T: Plugin> Local for T {
        fn call(&mut self, req: Request) -> Pending<'_> {
            Box::pin(Plugin::call(self, req))
        }
        fn stop(&mut self) -> Result<()> {
            Plugin::stop(self)
        }
    }
    pub type Factory = fn(&mut Context<'_>, String) -> Result<Box<dyn Local>>;
    pub fn build<P: Plugin>(ctx: &mut Context<'_>, config: String) -> Result<Box<dyn Local>> {
        Ok(Box::new(P::start(ctx, config)?))
    }
}

/// No C calling convention, request frame or per-method conversion.
#[macro_export]
macro_rules! export {
    ($ty:ty) => {
        #[used]
        #[unsafe(link_section = ".aios.rustabi")]
        #[unsafe(no_mangle)]
        pub static AIOS_RUST_BUILD: [u8; 64] = {
            let mut tag = [0; 64];
            tag.copy_from_slice($crate::bridge::ID.as_bytes());
            tag
        };
        #[unsafe(no_mangle)]
        pub fn aios_rust_factory(
            ctx: &mut $crate::Context<'_>,
            config: String,
        ) -> $crate::Result<Box<dyn $crate::bridge::Local>> {
            if $crate::bridge::runtime_id() != $crate::bridge::ID {
                return Err("unexpected Rust SDK".into());
            }
            $crate::bridge::build::<$ty>(ctx, config)
        }
        const _: $crate::bridge::Factory = aios_rust_factory;
    };
}
