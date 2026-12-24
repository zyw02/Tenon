//! The only process entry point. Applications may instead link plugin_host.
#![recursion_limit = "256"]

mod cli;
mod console;
mod control;
mod process;

fn main() {
    if let Err(error) = cli::run() {
        eprintln!("{}: {error}", env!("CARGO_BIN_NAME"));
        std::process::exit(1);
    }
}
