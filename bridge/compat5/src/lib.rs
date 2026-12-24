#![recursion_limit = "256"]
#![forbid(unsafe_code)]
//! Optional service-level Protocol 5 adapter. Neither host nor developer
//! plugins link any foreign plugin framework or load a dynamic library.
pub use aios_bridge as bridge;
use bridge::{Node, ProductBuilder, Result, Supervisor, protocol::*};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
mod session;
mod transport;
mod values;

pub const DIAL: &str = "aios-compat5/dial";
pub const LISTEN: &str = "aios-compat5/listen";

/// Add only to hosts with a trusted Protocol 5 boundary. The connection
/// remains subject to the bridge's local peer grants and typed contracts.
pub fn register(b: &mut ProductBuilder) -> Result<&mut ProductBuilder> {
    b.driver(DIAL, |n, id, v, path| {
        transport::start(n, id, v, path, false)
    })?
    .driver(LISTEN, |n, id, v, path| {
        transport::start(n, id, v, path, true)
    })
}

fn valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
