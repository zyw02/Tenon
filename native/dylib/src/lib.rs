//! In-process loader for trusted Rust plugin images. The executable lives in
//! `host/`. See README.md for the trust, ABI and build requirements.
#![deny(unsafe_op_in_unsafe_fn)]
#[cfg(not(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    target_endian = "little"
)))]
compile_error!("requires 64-bit little-endian GNU/Linux and procfs");

mod gate;
mod host;
mod image;
#[path = "../../shared/unload.rs"]
mod native_rules;
mod owner;
#[cfg(feature = "services")]
pub mod services;
#[cfg(feature = "shared-runtime")]
mod shared;
mod supervisor;

#[cfg(test)]
extern crate self as plugin_dylib_host;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

use kernel::{AssemblyError, KernelBuilder, Manifest, Service, ServiceId};
use owner::Op;
use std::{path::PathBuf, sync::Arc};

/// The in-process loader. `Host` remains available for existing library users.
pub use host::Host as DylibLoader;
pub use host::{Host, ImageStage, ImageTimeout, ImageTimeouts, Mapping, Report};
#[cfg(feature = "services")]
#[doc(hidden)]
pub use image::describe_local_build;
pub use plugin_abi::{Reply, Request, Result};

/// Deployment configuration. Two equal selections preserve the live instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    input: ImageInput,
    #[cfg(feature = "services")]
    name_grants_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ImageInput {
    path: PathBuf,
    sha256: [u8; 32],
    config: String,
    #[cfg(feature = "services")]
    config_format: plugin_abi::services::ConfigFormat,
    #[cfg(feature = "shared-runtime")]
    shared: bool,
}
impl Artifact {
    /// # Safety
    /// The digest must identify a reviewed plugin built by the same compiler
    /// with the same SDK, target, ABI-affecting flags, shared std, allocator
    /// and unwinding policy. Control the search path for transitive libraries.
    /// Code including all initializers, destructors and dependencies must not
    /// leave hidden work or references (threads, TLS on other threads, globals,
    /// process hooks, raw callbacks, signal handlers, etc.). Use Context for
    /// jobs and hooks. Finalizers must not retain resources or start work.
    pub unsafe fn approved(path: PathBuf, sha256: [u8; 32], config: String) -> Self {
        Self {
            input: ImageInput {
                path,
                sha256,
                config,
                #[cfg(feature = "services")]
                config_format: plugin_abi::services::ConfigFormat::Text,
                #[cfg(feature = "shared-runtime")]
                shared: false,
            },
            #[cfg(feature = "services")]
            name_grants_only: false,
        }
    }

    /// A legacy approval grants name lookup but cannot authorize additional
    /// typed clients. Explicit imports and exports are always verified.
    #[cfg(feature = "services")]
    pub fn name_grants_only(mut self) -> Self {
        self.name_grants_only = true;
        self
    }

    /// Compare runtime inputs after checking that the effective client
    /// bindings match. Adding approval metadata alone need not restart a slot.
    #[cfg(feature = "services")]
    pub fn same_input(&self, other: &Self) -> bool {
        self.input == other.input
    }

    /// Select a profile against the original approved default. Legacy readers
    /// see unquoted strings and retain the default for explicit JSON null.
    /// Typed readers can distinguish null from an omitted override.
    ///
    /// # Safety
    /// The caller must satisfy the same image requirements as [Self::approved].
    #[cfg(feature = "services")]
    pub unsafe fn approved_with_profile(
        path: PathBuf,
        sha256: [u8; 32],
        default: &str,
        profile: Option<&serde_json::Value>,
    ) -> Self {
        use plugin_abi::services::ConfigFormat;
        use serde_json::Value;
        let (text, format) = match profile {
            Some(Value::String(text)) => (text.clone(), ConfigFormat::JsonString),
            Some(Value::Null) => (default.to_owned(), ConfigFormat::JsonNull),
            Some(value) => (value.to_string(), ConfigFormat::Text),
            None => (default.to_owned(), ConfigFormat::Text),
        };
        // SAFETY: the caller supplies the approval for this exact image.
        let mut image = unsafe { Self::approved(path, sha256, text) };
        image.input.config_format = format;
        image
    }

    /// Opt this exact digest in to a shared owner thread. An ordinary
    /// approval always keeps the private OS thread, including its TLS join.
    ///
    /// # Safety
    /// In addition to the approved build contract, the entire image must be
    /// cooperative and must never use thread-local plugin state, register
    /// thread-exit callbacks, retain wakers externally, or launch background
    /// work. The host rejects detectable violations before running the image.
    #[cfg(feature = "shared-runtime")]
    pub unsafe fn allow_shared(mut self) -> Self {
        self.input.shared = true;
        self
    }

    fn shared(&self) -> bool {
        #[cfg(feature = "shared-runtime")]
        return self.input.shared;
        #[cfg(not(feature = "shared-runtime"))]
        false
    }
}

pub struct Tool;
impl Service for Tool {
    const ID: ServiceId = ServiceId {
        name: "experimental.rust.tool",
        major: 1,
    };
    type Api = ToolPort;
}
pub struct After;
impl Service for After {
    const ID: ServiceId = ServiceId {
        name: "experimental.rust.after",
        major: 1,
    };
    type Api = HookPort;
}

/// Only host-compiled proxies are published. No raw plugin state escapes.
pub struct ToolPort(Arc<host::Instance>);
impl ToolPort {
    /// Bounded, non-blocking handoff. Queueing policy remains in the service channel.
    #[cfg(feature = "shared-runtime")]
    pub async fn call_async(&self, request: Request) -> Result<Reply> {
        self.0
            .dispatch_async(Op::Call(request))
            .await?
            .ok_or_else(|| "missing reply".into())
    }
    pub fn call(&self, request: Request) -> Result<Reply> {
        self.call_cancellable(request, &|| false)
    }
    pub fn call_cancellable(
        &self,
        request: Request,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Reply> {
        self.0
            .dispatch(Op::Call(request), cancelled)?
            .ok_or_else(|| "missing reply".into())
    }
}
pub struct HookPort(Arc<host::Instance>);
impl HookPort {
    #[cfg(feature = "shared-runtime")]
    pub async fn after_async(&self, reply: Reply) -> Result<Reply> {
        self.0
            .dispatch_async(Op::After(reply))
            .await?
            .ok_or_else(|| "missing hook output".into())
    }
    pub fn after(&self, reply: Reply) -> Result<Reply> {
        self.0
            .dispatch(Op::After(reply), &|| false)?
            .ok_or_else(|| "missing hook output".into())
    }
}

impl Host {
    fn prepare(
        &self,
        ctx: &mut kernel::StartContext<'_>,
        binary: &Artifact,
        after: bool,
    ) -> std::result::Result<Arc<host::Instance>, kernel::ComponentError> {
        let (instance, declared) = self.load(ctx.plugin().component(), binary)?;
        let cleanup = instance.clone();
        ctx.defer(move |_| Ok(cleanup.shutdown()?));
        #[cfg(feature = "services")]
        if declared.services.is_some() {
            return Err("cannot bind a service image as a text tool".into());
        }
        if after != declared.hooks {
            return Err("hook declaration mismatch".into());
        }
        if declared.jobs {
            let activation = instance.clone();
            ctx.spawn_critical_on_activation("activate Rust plugin jobs", move |_| {
                activation.activate()?;
                Ok(())
            })?;
        }
        Ok(instance)
    }

    /// The kernel owns admission, dependency snapshots, activation and cleanup.
    /// Only the selected configuration consumes a mapping and owner thread.
    pub fn register(
        &self,
        builder: &mut KernelBuilder,
        name: &'static str,
        after: bool,
    ) -> std::result::Result<(), AssemblyError> {
        let mut m = Manifest::new(name).provides_named::<Tool>(name, 0);
        if after {
            m = m.provides_named::<After>(name, 0);
        }
        self.register_with_ports(builder, m, after, move |ctx, tool, hook| {
            ctx.publish_named::<Tool>(name, Box::new(tool))?;
            if let Some(hook) = hook {
                ctx.publish_named::<After>(name, Box::new(hook))?;
            }
            Ok(())
        })
    }

    /// Bind the legacy text ABI to an application's own service contracts.
    /// The loader keeps ownership of the image and installs its cleanup before
    /// calling the publisher. No library handle or plugin object escapes.
    /// New SDK plugins register their own services through the services module.
    pub fn register_with_ports(
        &self,
        builder: &mut KernelBuilder,
        manifest: Manifest,
        after: bool,
        publish: impl Fn(
            &mut kernel::StartContext<'_>,
            ToolPort,
            Option<HookPort>,
        ) -> kernel::StartResult
        + Send
        + Sync
        + 'static,
    ) -> std::result::Result<(), AssemblyError> {
        let host = self.clone();
        builder.register_configured::<Artifact>(manifest, move |ctx, binary| {
            let instance = host.prepare(ctx, binary, after)?;
            let hook = after.then(|| HookPort(instance.clone()));
            publish(ctx, ToolPort(instance), hook)
        })
    }
}
