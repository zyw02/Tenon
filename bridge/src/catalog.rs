//! Offer leases bind to an actual provider instance, not to the last
//! revision of its scope. An unrelated commit does not restart a consumer.
use super::*;
use crate::{
    channel::{Outgoing, Wire},
    protocol::{Catalog, Key, ListenerRoute, Offer, Topic},
};
use kernel::{Context, RegistrySnapshot, ServiceKey};
pub(crate) use plugin_sdk::channel::Inbound;
use plugin_sdk::channel::{Endpoint, Identity, ProxyBinding, Remote, ServiceCodec, WireService};

impl Key {
    pub fn local(key: ServiceKey) -> Self {
        Self {
            service: key.service.name.into(),
            major: key.service.major,
            name: key.name.map(Into::into),
        }
    }
}
impl Offer {
    fn contract<S: WireService>(name: Option<Id>, methods: &[Id]) -> Result<Self> {
        let mut signatures = BTreeMap::new();
        if methods.is_empty() || name.is_some_and(|n| !valid(n)) || !valid(S::ID.name) {
            return Err("invalid bridge service declaration".into());
        }
        for &method in methods {
            let arity = S::ARITIES
                .iter()
                .find(|(m, _)| *m == method)
                .ok_or("unknown wire method")?
                .1;
            if !valid(method) || signatures.insert(method.into(), arity).is_some() {
                return Err("invalid or duplicate method".into());
            }
        }
        Ok(Self {
            key: Key::local(ServiceKey {
                service: S::ID,
                name,
            }),
            minor: S::MINOR,
            methods: signatures,
            lease: 0,
            path: vec![],
        })
    }
    pub fn satisfies(&self, required: &Offer) -> bool {
        self.key == required.key
            && self.minor >= required.minor
            && required
                .methods
                .iter()
                .all(|(k, a)| self.methods.get(k) == Some(a))
    }
}
impl Catalog {
    pub fn validate(&self, from: &str, local: &str) -> Result<()> {
        let mut names = BTreeSet::new();
        let mut leases = BTreeSet::new();
        for s in &self.services {
            let distinct = s.path.iter().collect::<BTreeSet<_>>();
            if !valid(&s.key.service)
                || s.key.name.as_deref().is_some_and(|n| !valid(n))
                || !names.insert(&s.key)
                || !leases.insert(s.lease)
                || s.lease == 0
                || s.lease == events::INBOX
                || s.methods.is_empty()
                || s.methods.keys().any(|n| !valid(n))
                || s.path.last().map(String::as_str) != Some(from)
                || s.path.len() > protocol::MAX_HOPS
                || distinct.len() != s.path.len()
                || s.path.iter().any(|n| n == local || !valid(n))
            {
                return Err("invalid service advertisement".into());
            }
        }
        if self.plugins.iter().any(|n| !valid(n))
            || self.plugins.iter().collect::<BTreeSet<_>>().len() != self.plugins.len()
            || self.topics.iter().collect::<BTreeSet<_>>().len() != self.topics.len()
            || self.listeners.len() > 4096
            || (!self.listeners.is_empty() && !self.topics.contains(&events::marker()))
            || self.topics.iter().any(|t| {
                (t.name == "bridge.paths" && *t != events::marker())
                    || !matches!(
                        t.mode.as_str(),
                        "emit" | "parallel" | "serial" | "bail" | "waterfall"
                    )
            })
            || self.listeners.iter().any(|e| !e.valid_for(from, local))
            || self.listeners.iter().collect::<BTreeSet<_>>().len() != self.listeners.len()
            || self
                .topics
                .iter()
                .any(|n| !valid(&n.name) || !valid(&n.mode))
        {
            return Err("invalid catalog".into());
        }
        Ok(())
    }
}

type Bind = Box<
    dyn Fn(&Kernel, &RegistrySnapshot, &Identity, &Identity) -> Result<Arc<dyn Inbound>>
        + Send
        + Sync,
>;
pub(crate) struct Export {
    pub shape: Offer,
    relay: bool,
    discovered: bool,
    bind: Bind,
}
impl Export {
    pub fn new<S: WireService>(name: Option<Id>, methods: &[Id], relay: bool) -> Result<Self> {
        let shape = Offer::contract::<S>(name, methods)?;
        let methods = methods.to_vec();
        Ok(Self {
            shape,
            relay,
            discovered: false,
            bind: Box::new(move |k, s, local, remote| {
                let h = match name {
                    None => k.service_at::<S>(s)?,
                    Some(n) => k.service_named_at::<S>(s, n)?,
                }
                .ok_or("service no longer available")?;
                Ok(Arc::new(Endpoint::bind(
                    h,
                    local.clone(),
                    remote.clone(),
                    &methods,
                )?))
            }),
        })
    }
}

pub(crate) struct Import {
    pub component: Id,
    pub local: ServiceKey,
    pub shape: Offer,
    codec: ServiceCodec,
    methods: Arc<BTreeSet<String>>,
}
impl Import {
    pub fn new<S: WireService>(
        component: Id,
        remote: Option<Id>,
        name: Option<Id>,
        methods: &[Id],
    ) -> Result<Self>
    where
        Box<S::Api>: From<Remote<S>>,
    {
        if !valid(component) || name.is_some_and(|name| !valid(name)) {
            return Err("invalid proxy name".into());
        }
        Ok(Self {
            component,
            local: ServiceKey {
                service: S::ID,
                name,
            },
            shape: Offer::contract::<S>(remote, methods)?,
            codec: ServiceCodec::of::<S>(),
            methods: Arc::new(methods.iter().map(|s| (*s).to_string()).collect()),
        })
    }
    pub fn register(&self, b: &mut KernelBuilder, limits: Limits) -> Result<()> {
        (self.codec.register)(b, self.component, self.local.name, limits.schedule()?)
    }
    pub fn bind(&self, wire: &Arc<Wire>, lease: u64) -> Result<ProxyBinding> {
        Ok(ProxyBinding {
            local: wire.local.identity()?,
            peer: wire.peer.identity()?,
            remote_name: self.shape.key.name.clone(),
            transport: Arc::new(Outgoing {
                wire: wire.clone(),
                lease,
                methods: self.methods.clone(),
            }),
        })
    }
}

impl Peer {
    /// Discover only the wire contracts compiled into the local product.
    /// Explicit grants take precedence, including narrow method lists.
    pub(crate) fn prepare_discovery(
        &mut self,
        codecs: &BTreeMap<ServiceKey, ServiceCodec>,
        next: &mut usize,
    ) -> Result<()> {
        for (&local, &codec) in codecs {
            let key = Key::local(local);
            if matches!(
                key.service.as_str(),
                "bridge.inbox"
                    | "aios.admission"
                    | "bridge.routing"
                    | "bridge.references"
                    | "bridge.sessions"
                    | "ctx.node-source"
                    | "ctx.binding-store"
                    | "ctx.binding-handoff"
                    | "ctx.binding-recovery"
            ) || self.private.contains(&key.service)
            {
                continue;
            }
            let methods: BTreeMap<_, _> = codec
                .arities
                .iter()
                .map(|&(name, n)| (name.to_owned(), n))
                .collect();
            if methods.is_empty()
                || methods.len() != codec.methods.len()
                || !valid(&key.service)
                || methods.keys().any(|m| !valid(m))
                || key.name.as_deref().is_some_and(|n| !valid(n))
            {
                return Err("invalid contract for discovery".into());
            }
            let shape = Offer {
                key: key.clone(),
                minor: codec.minor,
                methods,
                lease: 0,
                path: vec![],
            };
            if let std::collections::btree_map::Entry::Vacant(v) = self.imports.entry(key.clone()) {
                v.insert(Import {
                    component: slot(*next)?,
                    local,
                    shape: shape.clone(),
                    codec,
                    methods: Arc::new(codec.methods.iter().map(|s| (*s).to_string()).collect()),
                });
                *next += 1;
            }
            self.exports.entry(key).or_insert_with(|| Export {
                shape,
                relay: self.transit,
                discovered: true,
                bind: Box::new(move |k, s, near, far| {
                    (codec.bind)(k, s, local.name, near.clone(), far.clone(), codec.methods)
                }),
            });
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq)]
enum Provider {
    Local(Context),
    Transit(u64, u64),
}
#[derive(Clone)]
pub(crate) struct Published {
    origin: Provider,
    pub offer: Offer,
    pub endpoint: Arc<dyn Inbound>,
    #[cfg(feature = "references")]
    relay_grants: Option<Arc<crate::relay::grants::Ledger>>,
}

pub(crate) struct Publisher {
    previous: BTreeMap<Key, Published>,
    #[cfg(feature = "routing")]
    draining: BTreeSet<Key>,
    events: (Vec<Topic>, Vec<ListenerRoute>),
    serial: u64,
    lease: u64,
}
impl Publisher {
    pub fn new() -> Self {
        Self {
            previous: BTreeMap::new(),
            #[cfg(feature = "routing")]
            draining: BTreeSet::new(),
            events: Default::default(),
            serial: 0,
            lease: 0,
        }
    }
    /// The caller holds the node's configuration lock. Acquire handles from
    /// exactly the inspected revision or retry on the next registry wakeup.
    pub fn publish(
        &mut self,
        node: &assembly::Core,
        wire: &Wire,
        peer: &Peer,
        snapshot: &RegistrySnapshot,
        routes: &BTreeMap<Id, Offer>,
        base: &Target,
    ) -> Result<()> {
        let mut offers = BTreeMap::new();
        for svc in &snapshot.services {
            if !svc.available
                || svc.origin.scope() != snapshot.scope()
                || base.is_service_isolated(svc.binding.key())
            {
                continue;
            }
            let key = Key::local(svc.binding.key());
            let Some(export) = peer.exports.get(&key) else {
                continue;
            };
            let mut offer = export.shape.clone();
            if svc.binding.offered_minor < offer.minor {
                continue;
            }
            if node.proxy_ids.contains(svc.binding.provider) {
                let Some(imported) = routes.get(svc.binding.provider) else {
                    continue;
                };
                let ingress = imported.path.last().and_then(|id| node.peers.get(id));
                let permitted = rules::relay_granted(
                    export.relay,
                    export.discovered,
                    ingress.is_some_and(|p| p.policy.transit),
                );
                if !rules::forward(
                    permitted,
                    imported.path.iter().any(|id| id == &peer.id),
                    imported.path.len(),
                    protocol::MAX_HOPS,
                ) || !imported.satisfies(&offer)
                {
                    continue;
                }
                offer.path.clone_from(&imported.path);
            }
            offer.path.push(node.id.to_owned());
            if let Some(old) = self.previous.get(&key)
                && matches!(&old.origin, Provider::Local(c) if c.same_instance(&svc.origin))
                && old.endpoint.current()
                && old.offer.path == offer.path
            {
                offers.insert(key, old.clone());
                continue;
            }
            let endpoint = (export.bind)(
                &node.kernel,
                snapshot,
                &wire.local.identity()?,
                &wire.peer.identity()?,
            )?;
            #[cfg(feature = "references")]
            let endpoint = match peer.references.as_ref() {
                Some(scope)
                    if key.service == crate::references::ReferencesService::KEY
                        && key.major == 1
                        && key.name.as_deref() == scope.name()
                        && offer.path.len() == 1 =>
                {
                    if let Some(maintenance) = scope.maintenance(wire, endpoint.clone()) {
                        offer
                            .methods
                            .insert(crate::references::REAP_RESERVATION.into(), 1);
                        maintenance
                    } else {
                        endpoint
                    }
                }
                _ => endpoint,
            };
            self.lease = self
                .lease
                .checked_add(1)
                .filter(|n| *n != events::INBOX)
                .ok_or("lease counter exhausted")?;
            offer.lease = self.lease;
            offers.insert(
                key,
                Published {
                    origin: Provider::Local(svc.origin.clone()),
                    offer,
                    endpoint,
                    #[cfg(feature = "references")]
                    relay_grants: None,
                },
            );
        }
        if let Some(bus) = &node.bus
            && peer.transit
        {
            for (upstream, epoch) in bus.relay_offers(&peer.id) {
                let key = upstream.key.clone();
                if offers.contains_key(&key)
                    || !peer.permits_relay(&key.service)
                    || peer.private.contains(&key.service)
                    || snapshot
                        .services
                        .iter()
                        .any(|s| Key::local(s.binding.key()) == key)
                {
                    continue;
                }
                let origin = Provider::Transit(epoch, upstream.lease);
                if let Some(previous) = self.previous.get(&key)
                    && previous.origin == origin
                    && previous.endpoint.current()
                {
                    offers.insert(key, previous.clone());
                    continue;
                }
                let mut offer = upstream;
                #[cfg(feature = "references")]
                if offer.key.service == crate::references::ReferencesService::KEY
                    && offer.key.major == 1
                    && offer.methods.get("release") != Some(&1)
                {
                    // The relay must have authority to retire each child.
                    offer.methods.remove("retain");
                    offer.methods.remove("reserve");
                    if offer.methods.is_empty() {
                        continue;
                    }
                }
                let endpoint = Arc::new(crate::relay::Granted::bind(
                    node,
                    wire,
                    snapshot,
                    offer.clone(),
                    epoch,
                )?);
                self.lease = self
                    .lease
                    .checked_add(1)
                    .filter(|n| *n != events::INBOX)
                    .ok_or("lease counter exhausted")?;
                offer.lease = self.lease;
                offer.path.push(node.id.clone());
                offers.insert(
                    key,
                    Published {
                        origin,
                        offer,
                        #[cfg(feature = "references")]
                        relay_grants: endpoint.grants.clone(),
                        endpoint,
                    },
                );
            }
        }
        let events = match &node.bus {
            Some(bus) => bus.catalog(node, peer, snapshot)?,
            None => Default::default(),
        };
        // A gateway can stop accepting new bindings without being replaced.
        // Republish its authorized catalog once, preserving each lease and
        // endpoint. Old peers can ignore this hint and continue to inspect.
        #[cfg(feature = "routing")]
        let refreshed = {
            let draining = offers
                .keys()
                .filter(|key| node.members.draining(key))
                .cloned()
                .collect();
            let changed = self.draining != draining;
            self.draining = draining;
            changed
        };
        #[cfg(not(feature = "routing"))]
        let refreshed = false;
        if self.serial != 0
            && !refreshed
            && events == self.events
            && offers.len() == self.previous.len()
            && offers.iter().all(|(key, value)| {
                self.previous
                    .get(key)
                    .is_some_and(|p| value.offer == p.offer)
            })
        {
            return Ok(());
        }
        self.events = events;
        let catalog = Catalog {
            services: offers.values().map(|e| e.offer.clone()).collect(),
            plugins: peer.plugins.keys().map(|id| (*id).to_string()).collect(),
            topics: self.events.0.clone(),
            listeners: self.events.1.clone(),
        };
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or("catalog version exhausted")?;
        // Activate the new handles before making them visible on the wire.
        *lock(&wire.exports) = offers
            .values()
            .map(|v| (v.offer.lease, v.endpoint.clone()))
            .collect();
        #[cfg(feature = "references")]
        for (key, retired) in &self.previous {
            if let Some(grants) = &retired.relay_grants
                && offers
                    .get(key)
                    .is_none_or(|offer| offer.offer.lease != retired.offer.lease)
            {
                grants.close();
            }
        }
        self.previous = offers;
        wire.control(protocol::Tag::Catalog, self.serial, &catalog)
    }
}
