#![forbid(unsafe_code)]
// With ctx and async turns enabled together, checking Send + Sync on the
// session ledger follows managed service registrations and deferred effects.
#![recursion_limit = "256"]

pub mod adapter;
#[cfg(feature = "scheduling")]
pub mod channel_policy;
#[cfg(feature = "code-update")]
pub mod code_update;
pub mod composition;
mod context;
mod control;
mod delegation;
mod entry;
mod gateway_lifecycle;
mod model_completion;
mod ports;
mod session_archive;

pub use context::*;
pub use control::*;
pub use delegation::{Delegation, DelegationRuntime};
pub use entry::*;
pub use model_completion::*;
pub use ports::*;
pub use session_archive::*;

macro_rules! slot {
    ($name:ident, $id:literal, $api:ty) => {
        pub struct $name;
        impl aios_kernel::Service for $name {
            const ID: aios_kernel::ServiceId = aios_kernel::ServiceId {
                name: $id,
                major: 1,
            };
            type Api = $api;
        }
    };
}
use slot;

pub type Failure = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Failure>;

#[cfg(unix)]
pub mod gateway;

#[cfg(feature = "provider-http")]
pub mod http_model;
