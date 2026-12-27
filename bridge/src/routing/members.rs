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
    pub(super) capacity: usize,
    pub(super) imports: BTreeSet<Id>,
    pub(super) exports: BTreeMap<Id, &'static [Id]>,
    pub(super) interests: Vec<Interest>,
    pub(super) gates: BTreeMap<Id, Drain>,
    pub(crate) protected: BTreeSet<ServiceKey>,
}

impl NodeBuilder {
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
        if !valid(&m.id)
            || !valid(&m.incarnation)
            || (m.imports.is_empty() && m.exports.is_empty())
            || !m.imports.is_subset(&self.profiles.imports)
        {
            return Err("invalid routing member or undeclared grant".into());
        }
        let mut peer = Peer::new(&m.id);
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
                    (ports.remove(&id).expect("validated port"), member.demand())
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
