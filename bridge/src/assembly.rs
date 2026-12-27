//! The bridge owns one scope's desired target. All providers, including
//! remote proxies, enter the kernel via the same assembly and retirement path.
use super::*;
use crate::{
    catalog::Publisher,
    channel::Wire,
    link::Port,
    protocol::{Catalog, Key, Offer},
};
use kernel::{ComponentState, ReconcileError, RegistrySnapshot, ServiceKey};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, watch};

pub struct NodeBuilder {
    #[cfg(feature = "routing")]
    pub(crate) routing: routing::Host,
    #[cfg(feature = "routing")]
    pub(crate) profiles: routing::Profiles,
    id: String,
    scope: String,
    kernel: KernelBuilder,
    pub(crate) limits: Limits,
    deadline_clock_skew: Duration,
    peers: BTreeMap<String, Peer>,
    extra_codecs: BTreeMap<ServiceKey, plugin_sdk::channel::ServiceCodec>,
}
impl NodeBuilder {
    pub fn new(id: impl Into<String>, scope: impl Into<String>) -> Self {
        Self::from_builder(id, scope, plugin_sdk::host::builder())
    }
    pub fn from_builder(
        id: impl Into<String>,
        scope: impl Into<String>,
        mut kernel: KernelBuilder,
    ) -> Self {
        kernel.require_service_channels();
        Self {
            #[cfg(feature = "routing")]
            routing: Default::default(),
            #[cfg(feature = "routing")]
            profiles: Default::default(),
            id: id.into(),
            scope: scope.into(),
            kernel,
            limits: Limits::default(),
            deadline_clock_skew: Duration::ZERO,
            peers: BTreeMap::new(),
            extra_codecs: Default::default(),
        }
    }
    /// Add a typed contract to a pure relay with no local consumer.
    pub fn contract<S: plugin_sdk::channel::WireService>(
        &mut self,
        name: Option<Id>,
    ) -> Result<&mut Self>
    where
        Box<S::Api>: From<plugin_sdk::channel::Remote<S>>,
    {
        let key = ServiceKey {
            service: S::ID,
            name,
        };
        let codec = plugin_sdk::channel::ServiceCodec::of::<S>();
        if self
            .extra_codecs
            .get(&key)
            .is_some_and(|other| other.marker != codec.marker)
        {
            return Err("conflicting contract types".into());
        }
        self.extra_codecs.insert(key, codec);
        Ok(self)
    }
    pub fn kernel(&mut self) -> &mut KernelBuilder {
        &mut self.kernel
    }
    pub fn limits(&mut self, limits: Limits) -> &mut Self {
        self.limits = limits;
        self
    }
    /// Subtract the assumed maximum difference between peer wall clocks
    /// before converting a received deadline to this node's monotonic clock.
    pub fn deadline_clock_skew(&mut self, bound: Duration) -> &mut Self {
        self.deadline_clock_skew = bound;
        self
    }
    pub fn peer(&mut self, id: &str) -> &mut Peer {
        self.peers.entry(id.into()).or_insert_with(|| Peer::new(id))
    }
    pub fn add_peer(&mut self, peer: Peer) -> Result<&mut Self> {
        if self.peers.contains_key(&peer.id) {
            return Err("duplicate bridge peer".into());
        }
        self.peers.insert(peer.id.clone(), peer);
        Ok(self)
    }
    /// Bind one product scope to its base target. Use Node::set_target thereafter.
    pub async fn start(mut self, base: Target) -> Result<Node> {
        self.limits.validate()?;
        if !valid(&self.id) || !valid(&self.scope) {
            return Err("invalid local identity".into());
        }
        let mut ids = BTreeSet::new();
        let mut proxy_ids = BTreeSet::new();
        let mut next = self.peers.len();
        let automatic = self.peers.values().any(|p| p.discover);
        let mut codecs = if automatic {
            plugin_sdk::channel::ServiceCodec::collect(&self.kernel)?
        } else {
            BTreeMap::new()
        };
        for (key, codec) in self.extra_codecs {
            if codecs
                .insert(key, codec)
                .is_some_and(|old| old.marker != codec.marker)
            {
                return Err("conflicting discovery contract".into());
            }
        }
        #[cfg(feature = "routing")]
        for &key in &self.profiles.protected {
            // Protect only this address. Other named implementations and
            // other major versions retain their ordinary Bridge policies.
            codecs.remove(&key);
            let wire = Key::local(key);
            if self.peers.values().any(|p| {
                p.exports.contains_key(&wire) || p.imports.values().any(|i| i.local == key)
            }) {
                return Err("plain grant bypasses a routed service".into());
            }
        }
        for (index, (id, p)) in self.peers.iter_mut().enumerate() {
            p.inbox = crate::slot(index)?;
            if p.imports
                .keys()
                .chain(p.exports.keys())
                .any(|k| p.private.contains(&k.service))
                || p.imports
                    .values()
                    .any(|i| p.private.contains(i.local.service.name))
                || p.send
                    .iter()
                    .chain(&p.receive)
                    .any(|t| p.private.contains(&t.name))
            {
                return Err("explicit grant conflicts with private contract".into());
            }
            if p.discover {
                p.prepare_discovery(&codecs, &mut next)?;
                p.discover_events(&self.kernel)?;
            }
            if id == &self.id || !valid(id) {
                return Err("invalid peer identity".into());
            }
            for i in p.imports.values() {
                if !ids.insert(i.component) {
                    return Err("duplicate component grant".into());
                }
                proxy_ids.insert(i.component);
                i.register(&mut self.kernel, self.limits)?;
            }
            for row in p.plugins.values() {
                if !ids.insert(row.id) {
                    return Err("duplicate component grant".into());
                }
            }
            if serde_json::to_vec(&p.desired)?.len() + protocol::HEADER > self.limits.max_frame {
                return Err("initial plugin selection too large".into());
            }
        }
        let bus = events::Bus::install(&mut self.kernel, &self.peers, self.limits)?;
        if let Some(bus) = &bus {
            for &id in bus.senders.iter() {
                if !ids.insert(id) {
                    return Err("reserved event sender".into());
                }
            }
        }
        if bus.is_some() && !ids.insert(events::HUB) {
            return Err("reserved bridge component".into());
        }
        let kernel = self.kernel.build();
        for name in &ids {
            if kernel.catalog().manifest(name).is_none() {
                return Err("plugin factory not registered".into());
            }
        }
        let node = Node(Arc::new(Core {
            kernel: Arc::new(kernel),
            observer: Default::default(),
            id: self.id,
            scope: self.scope,
            limits: self.limits,
            deadline_clock_skew: self.deadline_clock_skew,
            peers: self
                .peers
                .into_iter()
                .map(|(id, p)| (id, Arc::new(Port::new(p))))
                .collect(),
            proxy_ids,
            reserved: ids,
            bus,
            #[cfg(feature = "routing")]
            members: routing::Members::new(self.profiles),
            #[cfg(feature = "routing")]
            isolated_routes: Mutex::default(),
            state: AsyncMutex::new(State::default()),
        }));
        #[cfg(feature = "routing")]
        self.routing.attach(&node)?;
        node.set_target(base).await?;
        Ok(node)
    }
}

#[derive(Clone)]
pub struct Node(pub(crate) Arc<Core>);
pub(crate) struct Core {
    pub kernel: Arc<Kernel>,
    observer: Mutex<Option<watch::Sender<()>>>,
    pub id: String,
    pub scope: String,
    pub limits: Limits,
    pub deadline_clock_skew: Duration,
    pub peers: BTreeMap<String, Arc<Port>>,
    #[cfg(feature = "routing")]
    pub members: routing::Members,
    #[cfg(feature = "routing")]
    isolated_routes: Mutex<BTreeSet<ServiceKey>>,
    pub proxy_ids: BTreeSet<Id>,
    pub bus: Option<events::Bus>,
    reserved: BTreeSet<Id>,
    state: AsyncMutex<State>,
}

#[derive(Clone)]
struct Imported {
    local: ServiceKey,
    offer: Offer,
    selection: ComponentSelection<'static>,
}
#[derive(Clone)]
struct Row {
    id: Id,
    value: Value,
    selection: ComponentSelection<'static>,
}
#[derive(Default, Clone)]
struct Extension {
    epoch: u64,
    sender: Option<Id>,
    topics: BTreeSet<protocol::Topic>,
    unsupported: Vec<String>,
    imports: BTreeMap<Id, Imported>,
    rows: BTreeMap<String, Row>,
}
#[derive(Default, Clone)]
struct State {
    base: Target,
    links: BTreeMap<String, Extension>,
    routes: BTreeMap<Id, Offer>,
    // The gate is already closed. A still-pinned earlier generation can
    // postpone publishing a target that omits the revoked entries.
    detach_pending: bool,
}

impl Node {
    pub fn kernel(&self) -> &Kernel {
        &self.0.kernel
    }
    /// For activation-bound grants. An installed factory may retain this
    /// reference without keeping the assembly alive after shutdown.
    pub fn weak_kernel(&self) -> std::sync::Weak<Kernel> {
        Arc::downgrade(&self.0.kernel)
    }
    pub fn id(&self) -> &str {
        &self.0.id
    }
    pub fn scope(&self) -> &str {
        &self.0.scope
    }
    pub fn limits(&self) -> Limits {
        self.0.limits
    }

    /// Change the local product selection without forgetting connected peers.
    pub async fn set_target(&self, base: Target) -> Result<TargetReport> {
        self.set_local_target(base, None).await
    }

    /// Change the local product selection only while the reviewed registry
    /// is current and the named components would keep their activations.
    pub async fn set_target_retaining_at(
        &self,
        base: Target,
        snapshot: &RegistrySnapshot,
        retain: &[&'static str],
    ) -> Result<TargetReport> {
        if snapshot.scope() != self.scope() {
            return Err("snapshot belongs to another bridge scope".into());
        }
        self.set_local_target(base, Some((snapshot, retain))).await
    }

    async fn set_local_target(
        &self,
        base: Target,
        constraint: Option<(&RegistrySnapshot, &[&'static str])>,
    ) -> Result<TargetReport> {
        if self.0.reserved.iter().any(|id| base.contains_component(id)) {
            return Err("a peer-owned slot cannot be selected as a local root".into());
        }
        let mut state = self.0.state.lock().await;
        let next = State {
            base,
            ..state.clone()
        };
        // Do not wait for assembly from a call which assembly may be draining.
        // Tighten isolation before publication and relax it only afterwards.
        // A cancelled waiter leaves a conservative union until the next edit.
        // Unrelated routes keep serving during the whole edit.
        #[cfg(feature = "routing")]
        lock(&self.0.isolated_routes).extend(self.0.members.isolated(&next.base));
        let result = self.0.commit_target(&mut state, next, constraint).await;
        #[cfg(feature = "routing")]
        {
            *lock(&self.0.isolated_routes) = self.0.members.isolated(&state.base);
        }
        result
    }
}

impl State {
    fn extend(&mut self, k: &Kernel, events: bool) -> Target {
        let mut extra = Roots::new();
        if events {
            extra.push(ComponentSelection::new(events::HUB));
        }
        let mut local = BTreeSet::new();
        for ext in self.links.values() {
            if let Some(id) = ext.sender
                && !ext.topics.is_empty()
            {
                extra.push(events::Bus::selection(id, ext.epoch, &ext.topics));
            }
            for row in ext.rows.values() {
                extra.push(row.selection.clone());
                local.insert(row.id);
            }
        }
        // Local declarations take precedence even when their provider has
        // failed. A remote must never become an accidental privilege fallback.
        let catalog = k.catalog();
        let mut occupied = BTreeSet::new();
        for m in catalog.manifests() {
            if self.base.contains_component(m.id) || local.contains(m.id) {
                occupied.extend(m.exports.iter().map(|e| Key::local(e.key())));
            }
        }
        self.routes.clear();
        let mut candidates = self
            .links
            .iter()
            .flat_map(|(peer, e)| {
                e.imports
                    .iter()
                    .map(move |(&id, v)| (v.offer.path.len(), peer, id, v))
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|&(hops, peer, id, _)| (hops, peer, id));
        for (_, _, id, i) in candidates {
            let key = Key::local(i.local);
            if rules::importable(
                self.base.is_service_isolated(i.local),
                occupied.contains(&key),
                i.offer.path.len(),
                protocol::MAX_HOPS,
            ) {
                occupied.insert(key);
                let mut route = i.offer.clone();
                route.key = Key::local(i.local);
                self.routes.insert(id, route);
                extra.push(i.selection.clone());
            }
        }
        self.base.clone().with_components(&extra)
    }

    fn declined(&self, peer: &str) -> Vec<String> {
        let ext = &self.links[peer];
        let mut ids = ext.unsupported.clone();
        ids.extend(
            ext.imports
                .keys()
                .filter(|name| !self.routes.contains_key(**name))
                .map(|name| name.to_string()),
        );
        ids.sort();
        ids
    }
    fn link(&mut self, wire: &Wire) -> Result<&mut Extension> {
        let ext = self.links.get_mut(&wire.peer.id).ok_or("no active link")?;
        if !rules::owns(ext.epoch, wire.local.epoch) || wire.stop.is_cancelled() {
            return Err("stale connection".into());
        }
        Ok(ext)
    }
}

impl Core {
    #[cfg(feature = "routing")]
    pub(crate) fn peer_owned(&self, id: Id) -> bool {
        self.reserved.contains(id)
    }

    #[cfg(feature = "routing")]
    pub(crate) fn route_visible(&self, key: ServiceKey) -> bool {
        !lock(&self.isolated_routes).contains(&key)
    }

    pub fn refresh_catalogs(&self) {
        if let Some(tx) = lock(&self.observer).as_ref() {
            tx.send_replace(());
        }
    }
    /// One kernel cursor per node, not one per device. Full snapshots let
    /// a slow publisher coalesce refreshes without missing a withdrawal.
    pub fn observe(self: &Arc<Self>) -> Result<watch::Receiver<()>> {
        let mut observer = lock(&self.observer);
        if let Some(sender) = observer.as_ref() {
            return Ok(sender.subscribe());
        }
        let (_, mut cursor) = self
            .kernel
            .subscribe_registry(&self.scope)
            .ok_or("scope unavailable")?;
        let (notify, rx) = watch::channel(());
        *observer = Some(notify.clone());
        let node = Arc::downgrade(self);
        let changes = self.bus.as_ref().map(|b| b.changes.clone());
        let kernel = self.kernel.clone();
        tokio::spawn(async move {
            loop {
                let failed = tokio::select! {
                    _ = notify.closed() => false,
                    _=async{
                        match &changes{
                            Some(signal)=>signal.0.notified().await,
                            None=>std::future::pending().await,
                        }
                    }=>{notify.send_replace(());continue;}
                    change = kernel.wait_events_async(&mut cursor) => {
                        if change.is_ok(){
                            notify.send_replace(());
                            continue;
                        }
                        true
                    }
                };
                let Some(core) = node.upgrade() else { break };
                let mut owner = lock(&core.observer);
                // A new subscriber may have arrived before we got the lock.
                if failed || notify.receiver_count() == 0 {
                    *owner = None;
                    break;
                }
            }
        });
        Ok(rx)
    }
    async fn commit(&self, current: &mut State, next: State) -> Result<TargetReport> {
        self.commit_target(current, next, None).await
    }

    async fn commit_target(
        &self,
        current: &mut State,
        mut next: State,
        constraint: Option<(&RegistrySnapshot, &[&'static str])>,
    ) -> Result<TargetReport> {
        let target = next.extend(&self.kernel, self.bus.is_some());
        let result = match constraint {
            Some((snapshot, retain)) => {
                self.kernel
                    .set_target_retaining_at(snapshot, target, retain)
                    .await
            }
            None => self.kernel.set_target_async(&self.scope, target).await,
        };
        // A child cleanup error may follow a successful parent publication.
        if matches!(
            result,
            Ok(_)
                | Err(ReconcileError::Descendant { .. }
                    | ReconcileError::Reclamation {
                        published: true,
                        ..
                    })
        ) {
            next.detach_pending = false;
            *current = next;
        }
        Ok(result?)
    }
    pub fn port(&self, name: &str) -> Result<Arc<Port>> {
        let port = self.peers.get(name).cloned();
        #[cfg(feature = "routing")]
        let port = port.or_else(|| self.members.port(name));
        port.ok_or_else(|| "unknown bridge peer".into())
    }

    pub async fn join(&self, wire: &Wire) -> Result<()> {
        let mut state = self.state.lock().await;
        if state.links.contains_key(&wire.peer.id) {
            return Err("peer already connected".into());
        }
        if state.detach_pending {
            let desired = state.clone();
            self.commit(&mut state, desired).await?;
        }
        state.links.insert(
            wire.peer.id.clone(),
            Extension {
                epoch: wire.local.epoch,
                sender: Some(self.port(&wire.peer.id)?.policy.inbox),
                ..Default::default()
            },
        );
        Ok(())
    }
    pub async fn withdraw(self: &Arc<Self>, wire: &Wire) -> Result<()> {
        let mut state = self.state.lock().await;
        let id = wire.peer.id.as_str();
        if !state
            .links
            .get(id)
            .is_some_and(|e| rules::owns(e.epoch, wire.local.epoch))
        {
            return Ok(());
        }
        // Use the complete local policy, even if an edit lost its waiter
        // immediately after publishing and before updating the shadow state.
        let policy = &self.port(id)?.policy;
        let mut roots: Vec<_> = policy
            .imports
            .values()
            .map(|p| p.component)
            .chain(policy.plugins.values().map(|r| r.id))
            .collect();
        if !policy.send.is_empty() {
            roots.push(policy.inbox);
        }
        // A routing-only connection has no assembly roots. Never infer
        // that from the current extension alone: an interrupted publication
        // could have installed work not yet reflected in the shadow state.
        let link = &state.links[id];
        if rules::forget_link(
            state.detach_pending,
            !roots.is_empty(),
            !link.imports.is_empty(),
            !link.rows.is_empty(),
            !link.topics.is_empty(),
        ) {
            state.links.remove(id);
            return Ok(());
        }
        let mut next = state.clone();
        next.links.remove(id);
        if !roots.is_empty() {
            loop {
                let Some(snapshot) = self.kernel.registry(&self.scope) else {
                    *state = next;
                    return Err("scope closed during disconnection".into());
                };
                match self.kernel.revoke_components_at(&snapshot, &roots) {
                    Ok(_) => break,
                    Err(kernel::AvailabilityError::StaleScope)
                        if snapshot.phase == kernel::ScopePhase::Open
                            && self
                                .kernel
                                .registry(&self.scope)
                                .is_some_and(|r| r.revision() != snapshot.revision()) =>
                    {
                        tokio::task::yield_now().await;
                    }
                    Err(e) => {
                        // A closed scope has no further grants. A scope that
                        // cannot advance its revision must not stay exposed.
                        let _ = self.kernel.close_scope_at(&snapshot);
                        *state = next;
                        return Err(e.into());
                    }
                }
            }
        }
        let result = self.commit(&mut state, next.clone()).await;
        if state.links.contains_key(id) {
            next.routes.retain(|id, _| !roots.contains(id));
            next.detach_pending = true;
            *state = next;
            if result.as_ref().is_err_and(|e| retirement_busy(e.as_ref())) {
                self.finish_detach();
                return Ok(());
            }
        }
        drop(state);
        result.map(|_| ())
    }

    // Do not hold the configuration lock or a reference to the node while
    // waiting for old calls to drain. Only the latest desired state can win.
    fn finish_detach(self: &Arc<Self>) {
        let node = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let (kernel, snapshot, max_wait) = {
                    let Some(core) = node.upgrade() else { break };
                    let Some(view) = core.kernel.registry(&core.scope) else {
                        break;
                    };
                    (core.kernel.clone(), view, core.limits.heartbeat)
                };
                let ready =
                    tokio::time::timeout(max_wait, kernel.wait_retired_work(&snapshot)).await;
                if !matches!(ready, Ok(Ok(()))) {
                    // The single registry watcher can occupy the last wait slot.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                {
                    let Some(core) = node.upgrade() else { break };
                    let mut state = core.state.lock().await;
                    if !state.detach_pending {
                        break;
                    }
                    let next = state.clone();
                    let result = core.commit(&mut state, next).await;
                    if !result.as_ref().is_err_and(|e| retirement_busy(e.as_ref())) {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
    }

    pub async fn advertise(&self, wire: &Wire, publisher: &mut Publisher) -> Result<()> {
        let state = self.state.lock().await;
        let policy = &self.port(&wire.peer.id)?.policy;
        for _ in 0..4 {
            let snapshot = self.kernel.registry(&self.scope).ok_or("scope closed")?;
            match publisher.publish(self, wire, policy, &snapshot, &state.routes, &state.base) {
                Err(e) if e.is::<kernel::StaleRegistry>() => continue,
                result => return result,
            }
        }
        Err("scope changed continuously".into())
    }

    pub async fn accept(&self, wire: &Arc<Wire>, catalog: &Catalog) -> Result<Vec<String>> {
        catalog.validate(&wire.peer.id, &self.id)?;
        let policy = &self.port(&wire.peer.id)?.policy;
        let mut state = self.state.lock().await;
        // Validate and diff against the live link under the original lock.
        // Empty routing-only catalogs must not clone every other peer.
        let ext = state.link(wire)?;
        let topics = events::Bus::select(policy, catalog);
        let mut changed = topics != ext.topics;
        let mut imported = BTreeMap::new();
        let mut refused = Vec::new();
        for offer in &catalog.services {
            let Some(declared) = policy.imports.get(&offer.key) else {
                continue;
            };
            if !offer.satisfies(&declared.shape) {
                refused.push(declared.component.to_string());
                continue;
            }
            let mut granted = offer.clone();
            granted.methods.clone_from(&declared.shape.methods);
            if let Some(previous) = ext.imports.get(&declared.component)
                && previous.offer == granted
            {
                imported.insert(declared.component, previous.clone());
            } else {
                changed = true;
                let binding = declared.bind(wire, granted.lease)?;
                imported.insert(
                    declared.component,
                    Imported {
                        local: declared.local,
                        offer: granted,
                        selection: ComponentSelection::configured(declared.component, binding),
                    },
                );
            }
        }
        if !changed && imported.len() == ext.imports.len() {
            state.link(wire)?.unsupported = refused;
            return Ok(state.declined(&wire.peer.id));
        }
        let mut next = state.clone();
        let ext = next.link(wire)?;
        ext.topics = topics;
        ext.imports = imported;
        ext.unsupported = refused;
        self.commit(&mut state, next).await?;
        Ok(state.declined(&wire.peer.id))
    }

    pub async fn deploy(&self, wire: &Wire, desired: Desired) -> Result<Vec<String>> {
        let granted = &self.port(&wire.peer.id)?.policy.plugins;
        let mut state = self.state.lock().await;
        let ext = state.link(wire)?;
        if ext.rows.len() == desired.len()
            && desired
                .iter()
                .all(|(alias, value)| ext.rows.get(alias).is_some_and(|r| r.value == *value))
        {
            return self.waiting(&state, &wire.peer.id);
        }
        let mut rows = BTreeMap::new();
        for (name, value) in desired {
            let grant = granted.get(name.as_str()).ok_or("unknown plugin")?;
            let selection = if let Some(old) = ext.rows.get(&name)
                && old.value == value
            {
                old.selection.clone()
            } else {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (grant.configure)(&value)))
                    .map_err(|_| "configuration rejected")??
            };
            rows.insert(
                name,
                Row {
                    id: grant.id,
                    value,
                    selection,
                },
            );
        }
        let mut next = state.clone();
        next.link(wire)?.rows = rows;
        let prior = state.clone();
        let result = self.commit(&mut state, next).await;
        let failed = match &result {
            Ok(report) => state.links[&wire.peer.id]
                .rows
                .values()
                .any(|row| report.startup_failures.contains_key(row.id)),
            Err(error) => matches!(
                error.downcast_ref::<ReconcileError>(),
                Some(
                    ReconcileError::Descendant { .. }
                        | ReconcileError::Reclamation {
                            published: true,
                            ..
                        }
                )
            ),
        };
        if failed {
            if self.commit(&mut state, prior).await.is_err() {
                wire.stop.cancel()
            }
            return Err("failed to publish remote plugin".into());
        }
        result?;
        self.waiting(&state, &wire.peer.id)
    }
    fn waiting(&self, state: &State, peer: &str) -> Result<Vec<String>> {
        let rows = &state.links[peer].rows;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let snapshot = self.kernel.registry(&self.scope).ok_or("scope closed")?;
        let active = snapshot
            .components
            .iter()
            .filter(|v| v.state == ComponentState::Active)
            .map(|v| v.component)
            .collect::<BTreeSet<_>>();
        Ok(rows
            .iter()
            .filter(|(_, row)| !active.contains(row.id))
            .map(|(name, _)| name.clone())
            .collect())
    }
    pub async fn changes(&self, wire: &Wire) -> Result<(Vec<String>, Vec<String>)> {
        let state = self.state.lock().await;
        Ok((
            state.declined(&wire.peer.id),
            self.waiting(&state, &wire.peer.id)?,
        ))
    }
}

fn retirement_busy(e: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    matches!(
        e.downcast_ref::<ReconcileError>(),
        Some(ReconcileError::Commit(
            kernel::CommitError::RetirementBacklog { .. }
        ))
    )
}
