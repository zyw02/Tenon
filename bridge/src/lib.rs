#![forbid(unsafe_code)]
#![recursion_limit = "256"]
//! Optional host-side composition of AIOS plugins across authenticated streams.
//! Only the host enables links. Plugins still use their existing service clients.

mod assembly;
mod catalog;
mod channel;
mod events;
mod link;
mod policy;
mod product;
#[cfg(not(feature = "frame-codec"))]
mod protocol;
#[cfg(feature = "frame-codec")]
pub mod protocol;
#[cfg(feature = "references")]
pub mod references;
mod relay;
#[cfg(feature = "routing")]
pub mod routing;
mod rules;
#[cfg(feature = "tls")]
pub mod sessions;
mod transport;

pub use assembly::{Node, NodeBuilder};
pub use channel::{LinkLoad, OutcomeUnknown};
pub use link::{Connection, RemoteListener, RemoteService, Status};
pub use policy::{Limits, Peer};
#[cfg(all(feature = "tls", feature = "process"))]
pub use product::Worker;
pub use product::{NodeConfig, Product, ProductBuilder, ProductSelections, Rollout, Row};
#[cfg(feature = "tls")]
pub use transport::Tls;
pub use transport::{DialFailureKind, ReconnectPolicy, Supervisor, messages};

pub use plugin_sdk as sdk;
pub use plugin_sdk::Result;
use plugin_sdk::host::{ComponentSelection, Kernel, KernelBuilder, Target, TargetReport};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

type Id = &'static str;
type Roots = Vec<ComponentSelection<'static>>;
type Desired = BTreeMap<String, Value>;
fn valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 192
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().expect("bridge state")
}

/// Synchronous foreign methods must keep the transport and nested callbacks
/// moving. Poll them on the caller's stack without parking an I/O worker.
/// Neither a borrowed continuation nor a plugin context escapes the call.
pub fn drive_sync<T>(
    driver: &tokio::runtime::Handle,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    use std::cell::Cell;
    use tokio::runtime::{Handle, RuntimeFlavor};
    if !matches!(driver.runtime_flavor(), RuntimeFlavor::MultiThread)
        || Handle::try_current()
            .is_ok_and(|h| !matches!(h.runtime_flavor(), RuntimeFlavor::MultiThread))
    {
        return Err("synchronous remote calls require a multithread Tokio runtime".into());
    }
    thread_local!(static NESTED: Cell<usize> = const { Cell::new(0) });
    struct Depth;
    impl Drop for Depth {
        fn drop(&mut self) {
            NESTED.set(NESTED.get() - 1);
        }
    }
    if NESTED.get() >= 16 {
        return Err("synchronous callback nesting limit reached".into());
    }
    NESTED.set(NESTED.get() + 1);
    let _depth = Depth;
    tokio::task::block_in_place(|| driver.block_on(work))
}

// Kernel keys are static. Only the ordinal is static here: identities and
// addresses parsed from configuration remain owned and are freed on shutdown.
// In particular no remote string is interned or leaked.
fn slot(index: usize) -> Result<Id> {
    static KEYS: [[u8; 8]; 4096] = {
        let mut keys = [*b"@br.0000"; 4096];
        let mut i = 0;
        while i < keys.len() {
            let mut n = i;
            let mut pos = 8;
            while pos > 4 {
                pos -= 1;
                keys[i][pos] += (n % 10) as u8;
                n /= 10;
            }
            i += 1;
        }
        keys
    };
    Ok(std::str::from_utf8(
        KEYS.get(index).ok_or("too many bridge slots")?,
    )?)
}
