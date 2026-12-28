//! Runtime-neutral Unix worker interoperability.
//!
//! The transport in this crate is adapter protocol 1. It is deliberately not
//! the AIOS node-to-node bridge protocol.

#![forbid(unsafe_code)]

mod error;
mod protocol;
mod reference;
mod runtime;
mod types;

pub use error::{InteropError, Result};
pub use reference::ReferenceStats;
pub use runtime::{
    Interop, WorkerHandle, WorkerRevocation, WorkerRevocationListener, current_request_id,
};
pub use types::{
    BoxFuture, CallOptions, Contract, ContractInvoker, Method, RoutedCall, WorkerSpec,
};
