//! Optional single-hop routing for async wire contracts. The consumer plugin
//! chooses an instance. The bridge validates and dispatches that one hop.
//! See docs/ctx-sdk/distributed-routing.md for the deployment contract.
mod affinity;
mod bindings;
pub use bindings::BindingStorage;
#[cfg(feature = "etcd")]
pub use bindings::EtcdConfig;
mod consumer;
#[cfg(feature = "discovery")]
mod discovery;
#[cfg(feature = "discovery")]
pub use discovery::NodeDiscovery;
mod handoff;
mod idle;
mod locator;
mod members;
#[cfg(feature = "tls")]
mod network;
#[cfg(feature = "tls")]
pub use network::Network;
mod provider;
mod source;
pub use members::{Member, MemberLink, RoutingStats};
pub(crate) use members::{MemberPermit, Members, Profiles};
pub use source::{SourceState, Subscription};

use crate::{
    Id, Node, NodeBuilder, Result, assembly::Core, channel::Wire, lock, protocol::Catalog, rules,
    valid,
};
use kernel::{ComponentState, Service, ServiceKey};
use plugin_sdk::{
    Call, Contract as ServiceContract, Ctx, Manifest, ScheduleError,
    affinity::{AffinityError, Binding, BindingState, Principal, RecoveryRequest},
    channel::LocalService,
    discovery::IncrementalServiceService as Incremental,
    host, service,
};
pub use provider::{Drain, RetirementStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

pub use plugin_sdk::routing::{
    Candidate, Discovery, DiscoveryService, InstanceId, NodeRecord, NodeSnapshot, NodeSource,
    NodeSourceService, RouteError, Snapshot,
};

/// Authenticated metadata delivered to the immediate local implementation.
/// It does not flow into unrelated nested calls or the application payload.
pub struct Delivery {
    namespace: String,
    service: String,
    instance: InstanceId,
}

impl Delivery {
    pub fn current<'a>(ctx: &'a Ctx<'_, Call>) -> Option<&'a Self> {
        ctx.call_attachment::<Self>()
    }
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    pub fn service(&self) -> &str {
        &self.service
    }
    pub fn instance(&self) -> &InstanceId {
        &self.instance
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contract {
    namespace: String,
    service: String,
    minor: u16,
    // Only incremental contracts need an image ABI description. A typed
    // peer must never silently interpret the backing adapter as the service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema: Option<String>,
    // Determined from the local declaration. Never taken from the peer.
    #[serde(skip)]
    protected: BTreeSet<String>,
    methods: BTreeMap<String, u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    affinity_target: Option<String>,
    // A deployment grant, never a capability supplied by a peer.
    #[serde(skip)]
    handoff: bool,
    #[serde(skip)]
    recovery: Option<String>,
}

impl Contract {
    fn supports(&self, requested: &Self) -> bool {
        rules::route_contract(
            self.namespace == requested.namespace && self.service == requested.service,
            self.schema == requested.schema,
            self.issuer == requested.issuer,
            self.affinity_target == requested.affinity_target,
            self.minor,
            requested.minor,
            !requested.methods.is_empty()
                && requested
                    .methods
                    .iter()
                    .all(|(method, shape)| self.methods.get(method) == Some(shape)),
        )
    }
}

type Invoke = for<'a, 'c> fn(
    &'a Ctx<'c, Call>,
    &'a str,
    Value,
) -> plugin_sdk::ServiceFuture<'a, Result<Value>>;

#[derive(Clone, Copy)]
struct Endpoint {
    source: ServiceKey,
    invoke: Invoke,
    /// Local service address. Qualified incremental names reserve the same
    /// family as a regular named dependency in the SDK catalog.
    proxy: Id,
}

/// Describes the approved incremental service, not its private adapter type.
/// The host computes the fingerprint over canonical declarations including
/// the method signatures and any mandatory affinity annotations.
pub struct ImageContract {
    pub service: Id,
    pub major: u16,
    pub minor: u16,
    pub fingerprint: String,
    pub methods: BTreeMap<String, u8>,
    pub affinity: BTreeSet<String>,
}

/// Allowed idle recheck periods for a consuming pool. Publications wake
/// it earlier, and neither this range nor a long poll extends a deadline.
pub const WATCH_INTERVAL: std::ops::RangeInclusive<Duration> =
    Duration::from_millis(100)..=Duration::from_secs(1);

/// A trusted deployment profile for one namespace and one service address.
/// Multiple pools may coexist on a single host. Each has its own grant alias.
pub struct Pool<S> {
    name: Id,
    endpoint: Endpoint,
    contract: Contract,
    binding_store: Option<Id>,
    watch_interval: Duration,
    marker: PhantomData<fn() -> S>,
}

impl<S: LocalService> Pool<S> {
    pub fn new(name: Id, namespace: &str, methods: &[&str]) -> Result<Self> {
        if !valid(name)
            || !valid(namespace)
            || methods.is_empty()
            || !valid(S::ID.name)
            || S::ID.name.starts_with("bridge.")
        {
            return Err("invalid routing profile".into());
        }
        let mut allowed = BTreeMap::new();
        for &name in methods {
            let &(_, arity) = S::ARITIES
                .iter()
                .find(|(m, _)| *m == name)
                .ok_or("unknown routing method")?;
            if !valid(name) || allowed.insert(name.into(), arity).is_some() {
                return Err("invalid or duplicate routing method".into());
            }
        }
        Ok(Self {
            name,
            endpoint: Endpoint {
                source: ServiceKey::unnamed(S::ID),
                proxy: name,
                invoke: S::call_dependency,
            },
            contract: Contract {
                namespace: namespace.into(),
                service: S::ID.to_string(),
                minor: S::MINOR,
                schema: None,
                protected: S::AFFINITY_METHODS.iter().map(|m| (*m).into()).collect(),
                methods: allowed,
                issuer: None,
                affinity_target: None,
                handoff: false,
                recovery: None,
            },
            binding_store: None,
            watch_interval: *WATCH_INTERVAL.end(),
            marker: PhantomData,
        })
    }
}

impl Pool<Incremental> {
    /// The same gateway, admission checks, and on-wire discovery as a
    /// compiled service. The dependency remains a real kernel service.
    pub fn incremental(name: Id, namespace: &str, proxy: Id, image: ImageContract) -> Result<Self> {
        if !valid(name)
            || !valid(namespace)
            || !valid(image.service)
            || image.service.starts_with("bridge.")
            || image.service.contains('#')
            || proxy != format!("{}#{name}", image.service)
            || image.methods.is_empty()
            || image.methods.keys().any(|m| !valid(m))
            || image.fingerprint.len() != 64
            || !image.fingerprint.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err("invalid incremental routing profile".into());
        }
        Ok(Self {
            name,
            endpoint: Endpoint {
                source: ServiceKey::named(Incremental::ID, image.service),
                proxy,
                invoke: |ctx, method, payload| {
                    Box::pin(async move {
                        use plugin_sdk::Get;
                        let charge = plugin_sdk::discovery::request_charge(method, &payload)?;
                        ctx.with_payload_floor(charge)
                            .get(Incremental)?
                            .ok_or(RouteError::Unavailable)?
                            .request(method.to_owned(), payload)
                            .await
                    })
                },
            },
            contract: Contract {
                namespace: namespace.into(),
                service: format!("{}@{}", image.service, image.major),
                minor: image.minor,
                schema: Some(image.fingerprint),
                protected: image.affinity,
                methods: image.methods,
                issuer: None,
                affinity_target: None,
                handoff: false,
                recovery: None,
            },
            binding_store: None,
            watch_interval: *WATCH_INTERVAL.end(),
            marker: PhantomData,
        })
    }
}

impl<S: ServiceContract> Pool<S> {
    /// Trust this issuer within the pool namespace on both ends of its
    /// granted, authenticated link. Identity is required for this profile.
    pub fn principal_issuer(mut self, issuer: &str) -> Result<Self> {
        if !valid(issuer) {
            return Err("invalid principal issuer".into());
        }
        self.contract.issuer = Some(issuer.into());
        Ok(self)
    }

    /// Opt in to shared binding resolution. The store alias is local to
    /// each host. The canonical target and issuer agree across replicas.
    pub fn affinity(mut self, target: &str, store: Id, issuer: &str) -> Result<Self> {
        if !valid(target) || !valid(store) {
            return Err("invalid binding profile".into());
        }
        self = self.principal_issuer(issuer)?;
        self.contract.affinity_target = Some(target.into());
        self.binding_store = Some(store);
        Ok(self)
    }

    /// Grant this pool's approved callers or gateway the handoff protocol.
    /// A provider needs the optional extension on the same directory.
    pub fn allow_handoff(mut self) -> Result<Self> {
        if self.binding_store.is_none() {
            return Err("handoff requires affinity".into());
        }
        self.contract.handoff = true;
        Ok(self)
    }

    /// Both the consuming pool and the chosen provider must opt in to this
    /// same named recovery authority. Handoff supplies the shared seal rules.
    pub fn allow_recovery(mut self, authority: &str) -> Result<Self> {
        if !self.contract.handoff || !valid(authority) || authority.len() > 128 {
            return Err("recovery requires handoff and a configured authority".into());
        }
        self.contract.recovery = Some(authority.into());
        Ok(self)
    }

    fn profile_valid(&self) -> Result<()> {
        if self.binding_store.is_none()
            && self
                .contract
                .protected
                .iter()
                .any(|m| self.contract.methods.contains_key(m))
        {
            return Err("strongly bound methods require a binding provider".into());
        }
        Ok(())
    }
}

impl<S: LocalService> Pool<S> {
    /// Distinguish named implementations of the same service contract.
    /// Use the same address on all hosts and select the provider via
    /// provider_selection so the kernel binds the exact declared dependency.
    pub fn named_service(mut self, name: Id) -> Result<Self> {
        if !valid(name) || name.contains(['[', ']']) {
            return Err("invalid routing service name".into());
        }
        self.endpoint.source = ServiceKey::named(S::ID, name);
        self.contract.service = self.endpoint.source.to_string();
        Ok(self)
    }
}

impl<S: ServiceContract> Pool<S> {
    /// Cap the time to the next quiet recheck on this consumer. The
    /// interval starts after a completed sample, not at the start of a
    /// remote failure. It is local and never changes the wire contract.
    pub fn watch_interval(mut self, interval: Duration) -> Result<Self> {
        if !WATCH_INTERVAL.contains(&interval) {
            return Err("invalid routing watch interval".into());
        }
        self.watch_interval = interval;
        Ok(self)
    }

    pub fn provider_selection(&self, component: Id) -> host::ComponentSelection<'static> {
        host::ComponentSelection::new(component)
            .bind_dependency::<S>(None, self.endpoint.source.name)
    }

    fn peers(
        &self,
        builder: &mut NodeBuilder,
        peers: &[&str],
        export: bool,
    ) -> Result<BTreeSet<String>> {
        let mut ids = BTreeSet::new();
        for &id in peers {
            if !valid(id) || !ids.insert(id.to_owned()) {
                return Err("invalid or repeated routing peer".into());
            }
            builder.peer(id);
        }
        if ids.is_empty() && !builder.profiles.local_only {
            if builder.profiles.capacity == 0 {
                return Err("no fixed peers or dynamic routing capacity".into());
            }
            if export {
                builder
                    .profiles
                    .exports
                    .insert(self.name, self.contract.gateway_methods());
            } else {
                builder.profiles.imports.insert(self.name);
            }
        }
        builder.profiles.protected.insert(if export {
            self.endpoint.source
        } else {
            ServiceKey::named(S::ID, self.endpoint.proxy)
        });
        Ok(ids)
    }
}

// Explicit named service grants negotiate this capability using the existing
// catalog. No changes to Hello, frame tags, S3, or ordinary service resolution.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    contract: Contract,
    action: Action,
}

#[derive(Serialize, Deserialize)]
enum Action {
    Inspect,
    Deliver {
        instance: InstanceId,
        method: String,
        payload: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal: Option<Principal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<Binding>,
    },
    Claim {
        instance: InstanceId,
        key: String,
        principal: Principal,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Candidate(Candidate),
    Completed(Value),
    Claimed(BindingState),
    AffinityRejected(AffinityError),
    Rejected(RouteError),
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    contract: Contract,
    principal: Principal,
    expected: Binding,
    phase: Phase,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recover {
    contract: Contract,
    principal: Principal,
    request: RecoveryRequest,
}

#[derive(Serialize, Deserialize)]
enum Phase {
    Prepare,
    Commit(InstanceId),
}

// The request envelope carries the client's minor version. Always use the
// original shape for ordinary traffic, even when both peers support 2.1.
// Only the full Gateway is installed in the local registry.
#[service(
    key = "bridge.routing",
    accessor = "gateway_base",
    version = "2.0",
    wire
)]
trait GatewayBase {
    async fn exchange(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply>;
    async fn exchange_protected(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply>;
}

#[service(key = "bridge.routing", accessor = "gateway", version = "2.1", wire)]
trait Gateway {
    async fn exchange(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply>;
    async fn exchange_protected(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply>;
    async fn handoff(&self, ctx: &Ctx<'_, Call>, request: Transfer) -> Result<Reply>;
}

#[service(
    key = "bridge.routing",
    accessor = "recovery_gateway",
    version = "2.2",
    wire
)]
trait RecoveryGateway {
    async fn exchange(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply>;
    async fn exchange_protected(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply>;
    async fn handoff(&self, ctx: &Ctx<'_, Call>, request: Transfer) -> Result<Reply>;
    async fn recover(&self, ctx: &Ctx<'_, Call>, request: Recover) -> Result<Reply>;
}

impl Contract {
    fn gateway_methods(&self) -> &'static [Id] {
        if self.recovery.is_some() {
            RecoveryGatewayService::METHODS
        } else if self.handoff {
            GatewayService::METHODS
        } else {
            GatewayBaseService::METHODS
        }
    }
}

fn export_gateway(peer: &mut crate::Peer, name: Id, methods: &[Id]) -> Result<()> {
    // One Rust service marker owns every named pool in a local registry.
    // The authorized wire revision and method subset remain per pool.
    let minor = if methods.contains(&"recover") {
        RecoveryGatewayService::MINOR
    } else {
        GatewayService::MINOR
    };
    peer.export_methods_at_minor::<RecoveryGatewayService>(name, methods, minor)?;
    Ok(())
}

// Node membership and a named service advertisement have independent
// lifetimes. Remember incompatible offers without ever giving them a lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GatewayOffer {
    Incompatible,
    Grant {
        lease: u64,
        protected: bool,
        handoff: bool,
        recovery: bool,
    },
}

impl GatewayOffer {
    fn lease(self, needs_protection: bool) -> Option<u64> {
        match self {
            Self::Grant {
                lease, protected, ..
            } if !needs_protection || protected => Some(lease),
            _ => None,
        }
    }

    fn handoff(self, current: u64) -> bool {
        match self {
            Self::Grant {
                lease,
                protected,
                handoff,
                ..
            } => rules::matches_grant(current, lease, protected && handoff),
            Self::Incompatible => false,
        }
    }

    fn recovery(self, current: u64) -> bool {
        matches!(self, Self::Grant { recovery: true, .. }) && self.handoff(current)
    }
}

fn gateway_offers(catalog: &Catalog) -> BTreeMap<String, GatewayOffer> {
    let mut routes = BTreeMap::new();
    for offer in &catalog.services {
        let Some(name) = &offer.key.name else {
            continue;
        };
        if offer.key.service != GatewayService::ID.name {
            continue;
        }
        // A catalog can contain multiple majors. An incompatible one must
        // not hide a compatible direct export, regardless of input order.
        let slot = routes
            .entry(name.clone())
            .or_insert(GatewayOffer::Incompatible);
        if offer.key.major == GatewayService::ID.major
            && offer.path.len() == 1
            && offer.methods.get("exchange") == Some(&1)
        {
            *slot = GatewayOffer::Grant {
                lease: offer.lease,
                protected: offer.methods.get("exchange_protected") == Some(&1),
                handoff: offer.minor >= GatewayService::MINOR
                    && offer.methods.get("handoff") == Some(&1),
                recovery: offer.minor >= RecoveryGatewayService::MINOR
                    && offer.methods.get("recover") == Some(&1),
            };
        }
    }
    routes
}

pub(crate) fn update_grants(node: &Core, wire: &Wire, catalog: &Catalog, ready: bool) {
    let next = gateway_offers(catalog);
    let before = std::mem::replace(&mut *lock(&wire.routes), next);
    if ready {
        // A newer catalog can also signal a drain with the same lease.
        node.members.link_changed(wire, Some(&before));
    }
}

#[derive(Default, Clone)]
pub(crate) struct Host(Arc<OnceLock<Weak<Core>>>);

impl Host {
    pub(crate) fn attach(&self, node: &Node) -> Result<()> {
        self.0
            .set(Arc::downgrade(&node.0))
            .map_err(|_| "routing host already set".into())
    }
    fn node(&self) -> Result<Arc<Core>> {
        self.0
            .get()
            .and_then(Weak::upgrade)
            .ok_or(RouteError::Unavailable.into())
    }
}

// Cap probes as well as the final wire exchange. A nested
// call can only shorten the deadline supplied by its parent.
async fn within<T>(ctx: &Ctx<'_, Call>, work: impl Future<Output = Result<T>>) -> Result<T> {
    check_budget(ctx)?;
    let deadline = ctx.deadline().ok_or(ScheduleError::InvalidConfiguration)?;
    tokio::time::timeout_at(deadline.into(), work)
        .await
        .map_err(|_| ScheduleError::DeadlineExceeded.into())
        .and_then(|result| result)
}

fn check_budget(ctx: &Ctx<'_, Call>) -> Result<()> {
    if ctx.cancelled() {
        return Err(ScheduleError::Cancelled.into());
    }
    if ctx.deadline().is_some_and(|d| d <= Instant::now()) {
        return Err(ScheduleError::DeadlineExceeded.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Key, Offer};

    #[test]
    fn legacy_and_recovery_exports_share_a_registry_with_separate_wire_grants() -> Result<()> {
        let mut node = NodeBuilder::new("test", "scope");
        let pool = |name, service, proxy| {
            Pool::incremental(
                name,
                "scope",
                proxy,
                ImageContract {
                    service,
                    major: 1,
                    minor: 0,
                    methods: BTreeMap::from([("work".into(), 0)]),
                    affinity: BTreeSet::new(),
                    fingerprint: "0".repeat(64),
                },
            )
        };
        let legacy = pool("legacy", "app.legacy", "app.legacy#legacy")?
            .affinity("legacy", "store", "issuer")?
            .allow_handoff()?;
        let recovery = pool("recovery", "app.recovery", "app.recovery#recovery")?
            .affinity("recovery", "store", "issuer")?
            .allow_handoff()?
            .allow_recovery("authority")?;
        legacy.provide(&mut node, "legacy-gateway", &["caller"])?;
        recovery.provide(&mut node, "recovery-gateway", &["caller"])?;
        let policy = node.peer("caller");
        let legacy =
            &policy.exports[&Key::local(ServiceKey::named(GatewayService::ID, "legacy"))].shape;
        let recovery =
            &policy.exports[&Key::local(ServiceKey::named(GatewayService::ID, "recovery"))].shape;
        assert_eq!(legacy.minor, 1);
        assert_eq!(recovery.minor, 2);
        assert_eq!(legacy.methods.get("handoff"), Some(&1));
        assert!(!legacy.methods.contains_key("recover"));
        assert_eq!(recovery.methods.get("recover"), Some(&1));
        Ok(())
    }

    #[test]
    fn distinguish_absent_incompatible_and_protected_offers() {
        let offer = Offer {
            key: Key {
                service: GatewayService::ID.name.into(),
                major: GatewayService::ID.major,
                name: Some("jobs".into()),
            },
            minor: 0,
            methods: BTreeMap::from([("exchange".into(), 1)]),
            lease: 3,
            path: vec!["peer".into()],
        };
        let mut catalog = Catalog::default();
        assert!(gateway_offers(&catalog).is_empty());
        let mut incompatible = offer.clone();
        incompatible.key.major += 1;
        catalog.services.push(incompatible);
        assert_eq!(gateway_offers(&catalog)["jobs"], GatewayOffer::Incompatible);
        // Let a valid major coexist with a prior or newer major.
        catalog.services.push(offer.clone());
        for _ in 0..2 {
            let route = gateway_offers(&catalog)["jobs"];
            assert_eq!(route.lease(false), Some(3));
            assert_eq!(route.lease(true), None);
            catalog.services.reverse();
        }
        let mut secured = offer;
        secured.methods.insert("exchange_protected".into(), 1);
        catalog.services = vec![secured];
        assert_eq!(gateway_offers(&catalog)["jobs"].lease(true), Some(3));
        catalog.services[0].methods.insert("handoff".into(), 1);
        assert!(!gateway_offers(&catalog)["jobs"].handoff(3));
        catalog.services[0].minor = 1;
        assert!(gateway_offers(&catalog)["jobs"].handoff(3));
        assert!(!gateway_offers(&catalog)["jobs"].handoff(4));
        catalog.services[0].methods.insert("recover".into(), 1);
        assert!(!gateway_offers(&catalog)["jobs"].recovery(3));
        catalog.services[0].minor = 2;
        assert!(gateway_offers(&catalog)["jobs"].recovery(3));
        assert!(!gateway_offers(&catalog)["jobs"].recovery(4));
        assert!(gateway_offers(&catalog)["jobs"].handoff(3));
        assert_eq!(gateway_offers(&catalog)["jobs"].lease(false), Some(3));
        catalog.services[0].methods.insert("recover".into(), 2);
        assert!(!gateway_offers(&catalog)["jobs"].recovery(3));
        catalog.services[0].methods.insert("handoff".into(), 2);
        assert!(!gateway_offers(&catalog)["jobs"].handoff(3));
        catalog.services[0].path.push("relay".into());
        assert_eq!(gateway_offers(&catalog)["jobs"], GatewayOffer::Incompatible);
        catalog.services[0].path.pop();
        catalog.services[0].methods.insert("exchange".into(), 2);
        assert_eq!(gateway_offers(&catalog)["jobs"], GatewayOffer::Incompatible);
    }
}
