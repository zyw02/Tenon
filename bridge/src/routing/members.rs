//! Full snapshots authorized by local policy. The optional source plugin supplies
//! observations only. Remote strings never become grants or credentials.
use super::{
    idle::{Demand, Hold},
    source::Binding,
    *,
};
use crate::{Peer, link::Port};
use tokio::sync::{Mutex as AsyncMutex, watch};

/// Host-side grants for one authenticated node incarnation. Imports and
/// exports are relative to this host. The host maps workload identity to
/// allowed aliases. Never build this list from a service advertisement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: String,
    pub scope: String,
    pub incarnation: String,
    pub draining: bool,
    retain_bound_calls: bool,
    pub imports: BTreeSet<Id>,
    pub exports: BTreeSet<Id>,
    #[cfg(feature = "tls")]
    pub(super) tls: Option<super::network::PeerTls>,
}

/// Local observations for one authorized dynamic peer. The incarnation
/// comes from the approved membership, not the remote service catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberLink {
    pub id: String,
    pub incarnation: String,
    pub draining: bool,
    pub status: crate::Status,
}

impl Member {
    pub fn new(id: &str, scope: &str, incarnation: &str) -> Self {
        Self {
            id: id.into(),
            scope: scope.into(),
            incarnation: incarnation.into(),
            draining: false,
            retain_bound_calls: false,
            imports: BTreeSet::new(),
            exports: BTreeSet::new(),
            #[cfg(feature = "tls")]
            tls: None,
        }
    }

    pub fn import(mut self, pool: Id) -> Self {
        self.imports.insert(pool);
        self
    }

    pub fn export(mut self, pool: Id) -> Self {
        self.exports.insert(pool);
        self
    }

    /// Let the export decide whether to accept existing bindings during
    /// membership drain. New claims and unbound calls are still rejected.
    /// A withdrawn member or an export that closed admissions stays closed.
    pub fn retain_bound_calls_during_drain(mut self) -> Self {
        self.retain_bound_calls = true;
        self
    }

    fn demand(&self) -> Option<Demand> {
        #[cfg(feature = "tls")]
        if self.tls.as_ref()?.idle.is_some() {
            return Some(Demand::new());
        }
        None
    }

    fn same_grants(&self, other: &Self) -> bool {
        #[cfg(feature = "tls")]
        if self.tls != other.tls {
            return false;
        }
        self.incarnation == other.incarnation
            && self.scope == other.scope
            && self.imports == other.imports
            && self.exports == other.exports
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct AdmissionMode {
    pub(super) draining: bool,
    pub(super) retain_bound_calls: bool,
}

// Created only by a local pool registration. A catalog cannot allocate
// subscriptions or select a peer outside the caller's configured pool.
pub(super) struct Interest {
    pub name: Id,
    pub peers: Arc<BTreeSet<String>>,
    pub changes: watch::Sender<()>,
}

#[derive(Default)]
pub(crate) struct Profiles {
    // An activation-local binding table cannot be used for a remote pool.
    pub(crate) local_only: bool,
    pub(crate) capacity: usize,
    pub(super) imports: BTreeSet<Id>,
    pub(super) exports: BTreeMap<Id, &'static [Id]>,
    pub(super) interests: Vec<Interest>,
    pub(super) gates: BTreeMap<Id, Drain>,
    pub(crate) protected: BTreeSet<ServiceKey>,
    // A peer group has a fixed upper bound. Individually approved peers
    // instead get their own slot and direction-specific grants.
    group_events: Option<Peer>,
    pub(crate) named: BTreeMap<String, Peer>,
    group_slots: Vec<Id>,
}

fn copy_events(from: &Peer, to: &mut Peer) {
    to.inbox = from.inbox;
    to.send.clone_from(&from.send);
    to.receive.clone_from(&from.receive);
    to.topics.clone_from(&from.topics);
}

impl Profiles {
    pub(crate) fn event_policies(&mut self, mut index: usize) -> Result<Vec<Peer>> {
        let mut out = Vec::new();
        if self.group_events.is_none() && self.named.is_empty() {
            return Ok(out);
        }
        if self.capacity == 0 || self.named.len() > self.capacity {
            return Err("invalid routing event capacity".into());
        }
        let count = self.group_events.as_ref().map_or_else(
            || {
                self.named
                    .values()
                    .map(|peer| peer.topics.len())
                    .sum::<usize>()
            },
            |peer| peer.topics.len().saturating_mul(self.capacity),
        );
        if count > 65_536 {
            return Err("routing event grant capacity exceeded".into());
        }
        let mut allocate = |template: &Peer| -> Result<Id> {
            let mut policy = Peer::new("");
            copy_events(template, &mut policy);
            let slot = crate::slot(index)?;
            index += 1;
            policy.inbox = slot;
            out.push(policy);
            Ok(slot)
        };
        if let Some(group) = &self.group_events {
            for _ in 0..self.capacity {
                self.group_slots.push(allocate(group)?);
            }
        }
        for peer in self.named.values_mut().filter(|p| !p.topics.is_empty()) {
            peer.inbox = allocate(peer)?;
        }
        Ok(out)
    }
}

impl NodeBuilder {
    fn named_member(&mut self, id: &str) -> Result<&mut Peer> {
        if !valid(id) || self.profiles.group_events.is_some() {
            return Err("invalid or mixed member policy".into());
        }
        Ok(self
            .profiles
            .named
            .entry(id.into())
            .or_insert_with(|| Peer::new(id)))
    }

    /// A specific authenticated member may request this exact preconfigured
    /// local row. No paths, binaries or configuration cross this boundary.
    pub fn allow_member_plugin(
        &mut self,
        peer: &str,
        selection: host::ComponentSelection<'static>,
        companions: Vec<host::ComponentSelection<'static>>,
    ) -> Result<&mut Self> {
        let grant = self.named_member(peer)?;
        let alias = selection.id();
        grant.permit(alias, alias, move |value| {
            if !value.is_null() {
                return Err("member plugin configuration stays local".into());
            }
            Ok(selection.clone())
        })?;
        grant
            .plugins
            .get_mut(alias)
            .expect("checked member plugin")
            .companions = companions;
        Ok(self)
    }

    /// Persist the desired local alias on a named peer across reconnections.
    pub fn request_member_plugin(&mut self, peer: &str, alias: &str) -> Result<&mut Self> {
        self.named_member(peer)?.request(alias, Value::Null)?;
        Ok(self)
    }

    /// Forward an already approved resident event. An explicit peer and a
    /// uniform group policy cannot be combined. No grant comes from a link.
    pub fn routing_event(
        &mut self,
        peer: Option<&str>,
        wire_name: &str,
        codec: plugin_sdk::channel::events::NamedEventCodec,
        send: bool,
    ) -> Result<&mut Self> {
        let grants = match peer {
            Some(id) => self.named_member(id)?,
            None if self.profiles.named.is_empty() => self
                .profiles
                .group_events
                .get_or_insert_with(|| Peer::new("")),
            _ => return Err("invalid or mixed routing event policy".into()),
        };
        grants.event(crate::events::Definition::named(wire_name, codec), send)?;
        Ok(self)
    }

    /// Enable runtime routing peers, separate from ordinary static assembly
    /// peers. Only pools registered with an empty fixed peer list opt in.
    pub fn routing_capacity(&mut self, capacity: usize) -> Result<&mut Self> {
        if !(1..=4096).contains(&capacity) {
            return Err("invalid routing peer capacity".into());
        }
        self.profiles.capacity = capacity;
        Ok(self)
    }
}

/// Identifies the exact grant behind a dynamic socket, without retaining
/// the node or its directory. A reused node name does not revive old work.
pub(crate) struct MemberPermit {
    core: Weak<Core>,
    port: Weak<Port>,
}

impl MemberPermit {
    pub(crate) fn new(node: &Node, port: &Arc<Port>) -> Self {
        Self {
            core: Arc::downgrade(&node.0),
            port: Arc::downgrade(port),
        }
    }

    pub(crate) fn current(&self, id: &str) -> bool {
        let Some(core) = self.core.upgrade() else {
            return false;
        };
        let table = lock(&core.members.table);
        table.authorized()
            && table.entries.get(id).is_some_and(|entry| {
                !entry.retiring && std::ptr::eq(Arc::as_ptr(&entry.port), self.port.as_ptr())
            })
    }
}

struct Entry {
    member: Member,
    port: Arc<Port>,
    demand: Option<Demand>,
    retiring: bool,
}

type Snapshot = BTreeMap<String, Member>;

#[derive(Default)]
struct Table {
    revision: u64,
    source: Option<Arc<Binding>>,
    entries: BTreeMap<String, Entry>,
    // Preserve the high-water mark across a cancelled/failed retirement.
    pending: Option<(u64, Snapshot)>,
}

impl Table {
    fn authorized(&self) -> bool {
        self.source.as_ref().is_none_or(|s| s.current())
    }
}

/// Diagnostics aggregated over all routing components on a node. No
/// tenant, key, address or other unbounded label is retained.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct RoutingStats {
    pub probes: u64,
    pub failed_probes: u64,
    /// The shared round budget expired before sending a probe.
    pub deferred_probes: u64,
    pub retained_locators: u64,
    pub sample_hits: u64,
    /// Simultaneous misses answered by an overlapping inconclusive search.
    pub joined_searches: u64,
    pub locator_hits: u64,
    pub locator_misses: u64,
}

pub(crate) struct Members {
    pub(super) stats: Mutex<RoutingStats>,
    profiles: Profiles,
    // Manual writers still serialize through changes. Following a plugin
    // exclusively owns the same table, including its final withdrawal.
    pub(super) writers: Arc<tokio::sync::RwLock<()>>,
    changes: AsyncMutex<()>,
    table: Mutex<Table>,
}

impl Members {
    pub(crate) fn new(profiles: Profiles) -> Self {
        Self {
            profiles,
            writers: Default::default(),
            stats: Default::default(),
            changes: Default::default(),
            table: Default::default(),
        }
    }

    // Only wake consumers of a gateway on this authenticated link. Drop
    // all guards before notifying. A wake is never a route or an admission.
    pub(crate) fn link_changed(
        &self,
        wire: &Wire,
        previous: Option<&BTreeMap<String, GatewayOffer>>,
    ) {
        let peer = &wire.peer.id;
        // Connection opening and closing change coverage even when a peer
        // has no matching export. Updates to an open catalog are per pool.
        let relevant = |name: &str| {
            previous.is_none_or(|m| m.contains_key(name) || lock(&wire.routes).contains_key(name))
        };
        for interest in &self.profiles.interests {
            if interest.changes.receiver_count() == 0 || !relevant(interest.name) {
                continue;
            }
            let matches = if interest.peers.is_empty() {
                lock(&self.table)
                    .entries
                    .get(peer)
                    .is_some_and(|e| e.member.imports.contains(interest.name))
            } else {
                interest.peers.contains(peer)
            };
            if matches {
                interest.changes.send_replace(());
            }
        }
    }

    fn imports_changed(&self, pools: &BTreeSet<Id>) {
        for interest in &self.profiles.interests {
            if interest.peers.is_empty() && pools.contains(interest.name) {
                interest.changes.send_replace(());
            }
        }
    }

    pub(crate) fn draining(&self, key: &crate::protocol::Key) -> bool {
        key.service == GatewayService::ID.name
            && key.major == GatewayService::ID.major
            && key
                .name
                .as_deref()
                .and_then(|name| self.profiles.gates.get(name))
                .is_some_and(|gate| !gate.accepting_bindings())
    }

    pub(crate) fn isolated(&self, target: &host::Target) -> BTreeSet<ServiceKey> {
        self.profiles
            .protected
            .iter()
            .copied()
            .filter(|key| target.is_service_isolated(*key))
            .collect()
    }

    pub(super) fn next_revision(&self) -> Result<u64> {
        let table = lock(&self.table);
        let last = table.pending.as_ref().map_or(table.revision, |(n, _)| *n);
        last.checked_add(1)
            .ok_or("routing revisions exhausted".into())
    }

    pub(super) fn empty(&self) -> bool {
        let table = lock(&self.table);
        table.pending.is_none() && table.entries.is_empty() && table.source.is_none()
    }

    pub(super) fn capacity(&self) -> usize {
        self.profiles.capacity
    }

    #[cfg(feature = "tls")]
    pub(super) fn current(&self, m: &Member) -> Result<(Arc<Port>, Option<Demand>)> {
        lock(&self.table)
            .entries
            .get(&m.id)
            .filter(|e| !e.retiring && e.member.same_grants(m))
            .map(|e| (e.port.clone(), e.demand.clone()))
            .ok_or(RouteError::Unavailable.into())
    }

    // Cleanup still needs to find the old port until withdrawal completes.
    pub(crate) fn port(&self, id: &str) -> Option<Arc<Port>> {
        lock(&self.table).entries.get(id).map(|e| e.port.clone())
    }

    pub(crate) fn admitting(&self, id: &str) -> bool {
        let table = lock(&self.table);
        table
            .entries
            .get(id)
            .is_none_or(|e| !e.retiring && table.authorized())
    }

    pub(super) fn providers(&self, pool: Id) -> Vec<String> {
        let table = lock(&self.table);
        if !table.authorized() {
            return vec![];
        }
        table
            .entries
            .values()
            .filter(|e| !e.retiring && e.member.imports.contains(pool))
            .map(|e| e.member.id.clone())
            .collect()
    }

    pub(super) fn wake(&self, pool: Id, focus: Option<&str>) -> Vec<(Arc<Port>, Hold)> {
        let table = lock(&self.table);
        if !table.authorized() {
            return vec![];
        }
        table
            .entries
            .values()
            .filter(|e| !e.retiring && e.member.imports.contains(pool))
            .filter(|e| focus.is_none_or(|peer| peer == e.member.id))
            .filter_map(|e| Some((e.port.clone(), e.demand.as_ref()?.hold())))
            .collect()
    }

    // Select both the authorization and its exact port under the same lock.
    pub(super) fn provider(
        &self,
        pool: Id,
        peer: &str,
    ) -> Result<(Arc<Port>, AdmissionMode, Option<Hold>)> {
        let table = lock(&self.table);
        if !table.authorized() {
            return Err(RouteError::Denied.into());
        }
        let e = table
            .entries
            .get(peer)
            .filter(|e| !e.retiring && e.member.imports.contains(pool))
            .ok_or(RouteError::Unavailable)?;
        let pin = e.demand.as_ref().map(Demand::hold);
        Ok((
            e.port.clone(),
            AdmissionMode {
                draining: e.member.draining,
                retain_bound_calls: e.member.retain_bound_calls,
            },
            pin,
        ))
    }

    fn policy(&self, m: &Member) -> Result<Peer> {
        let policy = self
            .profiles
            .group_events
            .as_ref()
            .or_else(|| self.profiles.named.get(&m.id));
        if !valid(&m.id)
            || !valid(&m.incarnation)
            || (m.imports.is_empty() && m.exports.is_empty() && policy.is_none())
            || !m.imports.is_subset(&self.profiles.imports)
        {
            return Err("invalid routing member or undeclared grant".into());
        }
        let mut peer = Peer::new(&m.id);
        if let Some(template) = policy {
            copy_events(template, &mut peer);
            peer.plugins.clone_from(&template.plugins);
            peer.desired.clone_from(&template.desired);
        }
        // A faster reconnect can reach this side before the old EOF.
        // Only a newer authenticated hello on this exact port can replace it.
        peer.expect_scope(m.scope.clone())?.takeover();
        for &name in &m.exports {
            let methods = self
                .profiles
                .exports
                .get(name)
                .ok_or("invalid routing member or undeclared grant")?;
            export_gateway(&mut peer, name, methods)?;
        }
        Ok(peer)
    }
}

impl Node {
    pub fn routing_stats(&self) -> RoutingStats {
        *lock(&self.0.members.stats)
    }

    fn read_members<T>(&self, read: impl Fn(&Entry) -> T) -> (u64, Vec<T>) {
        let table = lock(&self.0.members.table);
        if !table.authorized() {
            return (table.revision, vec![]);
        }
        let active = table.entries.values().filter(|e| !e.retiring);
        (table.revision, active.map(read).collect())
    }

    /// Return the applied revision and usable membership, excluding any
    /// authorities already revoked by an unfinished update.
    pub fn routing_members(&self) -> (u64, Vec<Member>) {
        self.read_members(|e| e.member.clone())
    }

    /// Sample links for one membership revision without copying credentials.
    /// Each status belongs to the captured port, even if its id is reused.
    /// Links can change independently. A diagnostic sample is never a grant.
    pub fn routing_links(&self) -> (u64, Vec<MemberLink>) {
        let (revision, ports) = self.read_members(|e| {
            let m = &e.member;
            (
                m.id.clone(),
                m.incarnation.clone(),
                m.draining,
                e.port.clone(),
            )
        });
        // Read potentially large catalogs outside the membership lock.
        let links = ports
            .into_iter()
            .map(|(id, incarnation, draining, port)| MemberLink {
                id,
                incarnation,
                draining,
                status: port.snapshot(),
            })
            .collect();
        (revision, links)
    }

    /// Replace the dynamic membership. The adapter is responsible for
    /// re-listing on a gap in its own source and authenticating each stream.
    /// A skipped revision is safe here because updates are full snapshots.
    pub async fn set_routing_members(&self, revision: u64, members: Vec<Member>) -> Result<()> {
        let _manual = self
            .0
            .members
            .writers
            .try_read()
            .map_err(|_| "membership is plugin-managed")?;
        self.replace_members(revision, members, None).await
    }

    pub(super) async fn replace_members(
        &self,
        revision: u64,
        members: Vec<Member>,
        source: Option<Arc<Binding>>,
    ) -> Result<()> {
        let registry = &self.0.members;
        let _edit = registry.changes.lock().await;
        if registry.profiles.capacity == 0 || members.len() > registry.profiles.capacity {
            return Err("routing member capacity exceeded".into());
        }
        let mut snapshot = Snapshot::new();
        let mut ports = BTreeMap::new();
        for member in members {
            let id = member.id.clone();
            if id == self.id() || self.0.peers.contains_key(&id) || snapshot.contains_key(&id) {
                return Err("invalid or duplicate routing member".into());
            }
            ports.insert(id.clone(), Arc::new(Port::new(registry.policy(&member)?)));
            snapshot.insert(id, member);
        }
        let mut changed = BTreeSet::new();
        let retire = {
            let mut table = lock(&registry.table);
            let (pending, same) = table.pending.as_ref().map_or((0, false), |(n, last)| {
                (*n, *n == revision && last == &snapshot)
            });
            if !rules::membership_update(table.revision, pending, revision, same) {
                return Err("stale routing snapshot".into());
            }
            if source.as_ref().is_some_and(|s| !s.current()) {
                return Err(RouteError::Denied.into());
            }
            table.pending = Some((revision, snapshot.clone()));
            let mut retire = Vec::new();
            for (id, entry) in &mut table.entries {
                if entry.retiring
                    || !snapshot
                        .get(id)
                        .is_some_and(|m| m.same_grants(&entry.member))
                {
                    changed.extend(&entry.member.imports);
                    entry.retiring = true;
                    entry.port.revoke();
                    retire.push(id.clone());
                }
            }
            retire
        };
        // Revocation precedes potentially slow link cleanup. A cancelled
        // replacement may never reach the commit notification.
        registry.imports_changed(&changed);
        // Serialize against handshakes. Do not free or reuse an id until
        // the previous session and all of its catalog leases are retired.
        futures_util::future::try_join_all(retire.iter().map(|id| self.toggle_peer(id, false)))
            .await?;
        let mut table = lock(&registry.table);
        // Retirement can yield through a provider replacement. Never
        // attach grants to a result that lost its issuing activation.
        if source.as_ref().is_some_and(|s| !s.current()) {
            return Err(RouteError::Denied.into());
        }
        table.source = source;
        let mut previous = std::mem::take(&mut table.entries);
        // Retirement has completed before a slot can change hands. Preserve
        // the slots of unchanged ports, even when the snapshot is reordered.
        let mut free: BTreeSet<_> = registry.profiles.group_slots.iter().copied().collect();
        if !free.is_empty() {
            for entry in previous.values().filter(|e| !e.retiring) {
                free.remove(entry.port.policy.inbox);
            }
        }
        for (id, member) in snapshot {
            let (port, demand) = match previous.remove(&id).filter(|e| !e.retiring) {
                Some(e) => {
                    if e.member != member {
                        changed.extend(&member.imports);
                    }
                    (e.port, e.demand)
                }
                None => {
                    changed.extend(&member.imports);
                    let mut port = ports.remove(&id).expect("validated port");
                    if registry.profiles.group_events.is_some() {
                        Arc::get_mut(&mut port)
                            .expect("unpublished port")
                            .policy
                            .inbox = free.pop_first().expect("snapshot within capacity");
                    }
                    (port, member.demand())
                }
            };
            table.entries.insert(
                id,
                Entry {
                    member,
                    port,
                    demand,
                    retiring: false,
                },
            );
        }
        table.pending = None;
        table.revision = revision;
        drop(table);
        registry.imports_changed(&changed);
        Ok(())
    }
}
