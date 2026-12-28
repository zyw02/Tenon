//! Service instance discovery and explicit one-hop calls.
//! The calling plugin chooses the target. Locators carry no authority.
pub use crate::routing_values::*;
use crate::{Call, Ctx, Result, service};

pub use crate::infrastructure::NodeSourceHandle;
pub use crate::infrastructure::{NodeSource, NodeSourceClient, NodeSourceExt, NodeSourceService};

/// A named local dependency granted by the host. A policy plugin may
/// receive discovery alone without acquiring authority to invoke S.
#[service(key = "ctx.instances", accessor = "discovery", version = "1.0")]
pub trait Discovery {
    async fn snapshot(&self, ctx: &Ctx<'_, Call>) -> Result<Snapshot>;
    async fn watch(&self, ctx: &Ctx<'_, Call>, previous: Snapshot) -> Result<Snapshot>;
}

/// Service discovery and explicit selection for resident async wire clients.
/// Imported by `plugin_sdk::prelude::*` when `wire` is enabled.
pub trait RoutingExt {
    /// List the instances visible to this invocation, including draining ones.
    fn instances(&self, pool: &'static str) -> impl Future<Output = Result<Snapshot>> + Send;

    /// Wait for membership, drain state or probe status to change.
    /// Supply the most recent full view. The caller's budget bounds the wait.
    /// Dropping this future cancels the subscription.
    fn watch_instances(
        &self,
        pool: &'static str,
        previous: Snapshot,
    ) -> impl Future<Output = Result<Snapshot>> + Send;

    /// Borrow the generated client for exactly this instance. Both named imports
    /// must resolve to the same proxy. No implicit selection, fallback or replay.
    fn at<S: crate::Contract>(
        &self,
        pool: &'static str,
        instance: &InstanceId,
    ) -> Result<S::Client<'_>>;
}

impl RoutingExt for Ctx<'_, Call> {
    async fn instances(&self, pool: &'static str) -> Result<Snapshot> {
        self.get_named::<DiscoveryService>(pool)?
            .ok_or(RouteError::Unavailable)?
            .snapshot()
            .await
    }

    async fn watch_instances(&self, pool: &'static str, previous: Snapshot) -> Result<Snapshot> {
        self.get_named::<DiscoveryService>(pool)?
            .ok_or(RouteError::Unavailable)?
            .watch(previous)
            .await
    }

    fn at<S: crate::Contract>(
        &self,
        pool: &'static str,
        instance: &InstanceId,
    ) -> Result<S::Client<'_>> {
        crate::affinity::routed_client::<S, DiscoveryService>(&self.0, pool, instance.clone())
    }
}

use crate::affinity::AffinityError;
#[path = "classify.rs"]
mod classify;

/// Opt in to the same failure categories as a dynamically loaded plugin.
/// Calling this consumes the original future and never repeats the request.
pub trait Classify<T>: Future<Output = Result<T>> + Send + Sized {
    fn classified(self) -> impl Future<Output = Classified<T>> + Send {
        async move { self.await.map_err(classify::classify) }
    }
}
impl<T, F: Future<Output = Result<T>> + Send> Classify<T> for F {}
