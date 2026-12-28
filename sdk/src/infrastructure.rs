//! Host-selected infrastructure contracts, shared by both SDK builds.
#[cfg(not(plugin_image))]
use crate::service;
use crate::{
    Call, Ctx, Result,
    affinity::{
        Binding, BindingKey, BindingState, HandoffResult, HandoffStep, RecoveryRequest,
        RecoveryResult, Retirement,
    },
    routing::{InstanceId, NodeSnapshot},
};
#[cfg(plugin_image)]
use plugin_abi::__shared_service as service;

/// An ordinary, local plugin service. Selected by the host.
/// The source chooses how to list, watch and recover gaps in its own data.
/// On `after == 0` list all nodes. Otherwise wait for a newer full view.
/// `Ok(None)` confirms the previous view is still valid without changing it.
/// Return an error if that view can no longer be trusted.
#[service(
    key = "ctx.node-source",
    accessor = "node_source",
    version = "1.0",
    wire
)]
pub trait NodeSource {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>>;
}

/// Trusted directory dependency of an adapter. Implementations implement
/// atomic first-claim and compare-and-close per key. Closed keys retain a
/// tombstone. A new logical execution uses a fresh key. An indeterminate or
/// unavailable authority must return an error, never absence.
#[service(
    key = "ctx.binding-store",
    accessor = "binding_store",
    version = "1.0",
    wire
)]
pub trait BindingStore {
    async fn lookup(&self, key: BindingKey) -> Result<BindingState>;
    async fn claim(&self, key: BindingKey, instance: InstanceId) -> Result<BindingState>;
    async fn close(&self, expected: Binding) -> Result<bool>;
}

/// Optional extension of the very same authority. Claim must reject a
/// sealed destination and preserve Draining/Ready. Close compares Active
/// only. All five operations must serialize together, including after a
/// restart. Never implement this extension as an independent side table.
#[service(
    key = "ctx.binding-handoff",
    accessor = "binding_handoff",
    version = "1.0",
    wire
)]
pub trait BindingHandoff {
    async fn advance(&self, expected: Binding, step: HandoffStep) -> Result<HandoffResult>;
    async fn seal(&self, instance: InstanceId) -> Result<Retirement>;
}

/// Optional recovery on the same authoritative transaction boundary as
/// lookup, claim, close, advance and seal. The configured authority must
/// independently verify continuity, the checkpoint and a durable fence
/// against old writes. Reject an empty, stale or indeterminate authority.
/// A negative inner result means the compare-and-set did not commit.
#[service(
    key = "ctx.binding-recovery",
    accessor = "binding_recovery",
    version = "1.0",
    wire
)]
pub trait BindingRecovery {
    async fn recover(
        &self,
        ctx: &Ctx<'_, Call>,
        request: RecoveryRequest,
    ) -> Result<RecoveryResult>;
}
