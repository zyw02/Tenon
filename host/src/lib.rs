//! Run the same profile-driven host inside an existing Tokio application.
//!
//! This library neither creates an application runtime nor takes ownership of
//! standard I/O or process signals. Keep the Tokio runtime (including timers)
//! running until shutdown completes. Use the matching SDK build for dylibs.
//!
//! ```no_run,standalone_crate
//! use plugin_host::{Host, Result};
//!
//! #[tokio::main(flavor = "current_thread")]
//! async fn main() -> Result<()> {
//!     let mut host = Host::start(None).await?;
//!     assert!(host.status().selected.is_empty());
//!     host.shutdown().await
//! }
//! ```
#![deny(unsafe_op_in_unsafe_fn)]
#![recursion_limit = "256"]

mod runtime;

pub use dylib_loader::services::{Contracts, Shape as ServiceDescription};
pub use plugin_sdk::Result;
pub use runtime::{
    Host, HostStartup, HostStatus, LoadResult, ProfileAssembly,
    profile::PluginSource,
    receipts::{CallReceipt, RejectedUpdate, UpdateIssue, UpdateReceipt, UpdateStage},
    timeouts::{CallCleanupError, HostTimeout, TimeoutStage},
    updates::{ImageVersion, Inspection, LoadPlan, PublishedLoadError, RestartRequired, StalePlan},
};
