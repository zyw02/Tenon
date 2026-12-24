//! Optional native plugin runtime. The microkernel has no dependency on this
//! crate. Nothing in this API returns a library handle, symbol or plugin value.
//! Only audited, cooperative code is eligible for execution inside the host.
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod linux;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[path = "../shared/unload.rs"]
mod rules;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod runtime;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub use runtime::{Instance, Loader, Mapping, Report};

pub type Result<T> = std::result::Result<T, String>;
