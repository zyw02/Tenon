//! The single process entry point for the plugin runtime.
#![recursion_limit = "256"]

mod process;
mod runtime;

fn main() -> plugin_sdk::Result<()> {
    process::run()
}
