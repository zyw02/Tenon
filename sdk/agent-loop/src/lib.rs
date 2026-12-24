#![forbid(unsafe_code)]
//! Independently buildable public SDK example. Each plugin owns its logic.
//! The product assembles them and chooses the resource budget.
pub mod agent_loop;
pub mod contracts;
pub mod engine;
pub mod model;
pub mod product;
pub mod registry;
pub mod session;
pub mod stock;

use plugin_sdk::prelude::*;

/// No instance-wide mutable session state. Unlimited means reentrant;
/// actual capacity is always bounded by the host.
fn reentrant(name: &'static str) -> Manifest {
    Manifest::new(name).scheduling(Scheduling {
        concurrency: Concurrency::Unlimited,
        execution: Execution::Async,
        ..Default::default()
    })
}
