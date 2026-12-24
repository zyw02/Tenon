//! The only process entry point. Applications may instead link plugin_host.
#![recursion_limit = "256"]

mod console;
mod process;

fn main() -> plugin_host::Result<()> {
    process::run()
}
