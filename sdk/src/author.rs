#![forbid(unsafe_code)]
//! The build driver exposes this facade as plugin_sdk to plugin sources.
//! The host and shared contract packages only link the underlying SDK.
pub use plugin_entry::image_plugin as plugin;
pub use plugin_sdk::*;

pub mod prelude {
    pub use crate::plugin;
    pub use plugin_sdk::prelude::*;
}
