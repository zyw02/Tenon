//! Operator policy. Nothing in a node snapshot grants a route, chooses
//! credentials, or supplies the service contract.
use super::*;
use serde::Deserialize;
use std::{net::SocketAddr, path::PathBuf};

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct Spec {
    pub(super) id: String,
    pub(super) scope: String,
    pub(super) tls: Option<Identity>,
    timeout_ms: Option<u64>,
    pub(super) deadline_clock_skew_ms: Option<u64>,
    liveness: Option<Liveness>,
    #[serde(default)]
    pub(super) transport: Transport,
    pub(super) listen: Option<SocketAddr>,
    pub(super) discovery: Option<NodeDiscovery>,
    // Compatibility with deployments using a custom local NodeSourceService.
    pub(super) source: Option<String>,
    #[serde(default)]
    pub(super) peers: Vec<Peer>,
    pub(super) peer_group: Option<PeerGroup>,
    #[serde(default)]
    pub(super) pools: Vec<PoolSpec>,
    #[serde(default)]
    pub(super) issuers: Vec<Issuer>,
    pub(super) bindings: Option<BindingStorage>,
    pub(super) directory: Option<Directory>,
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Transport {
    #[default]
    Tls,
    Wss,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    pub ca: PathBuf,
    pub certificate: PathBuf,
    pub key: PathBuf,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Peer {
    pub id: String,
    pub certificate: PathBuf,
    // Setting the server name selects the dialer. The discovery source
    // supplies the current address for this approved identity.
    pub server: Option<String>,
    // Only aliases of reviewed plugins travel over the wire.
    #[serde(default)]
    pub start_plugins: Vec<String>,
    #[serde(default)]
    pub allow_plugins: Vec<String>,
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub exports: Vec<String>,
    pub events: Option<Events>,
    #[serde(default)]
    pub retain_bound_calls: bool,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct PeerGroup {
    pub pins: PathBuf,
    pub capacity: usize,
    pub server_suffix: Option<String>,
    /// Every member can accept; the smaller peer id initiates each pair.
    #[serde(default)]
    pub mesh: bool,
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub exports: Vec<String>,
    pub events: Option<Events>,
    #[serde(default)]
    pub retain_bound_calls: bool,
}

/// Choose one initiator independently on both nodes. Neither endpoint
/// addresses nor deployment order participate in this decision.
pub(super) enum GroupLinks {
    Accept,
    Dial(String),
    Mesh { local: String, suffix: String },
}

impl GroupLinks {
    pub(super) fn dial_suffix(&self, peer: &str) -> Option<&str> {
        match self {
            Self::Dial(suffix) => Some(suffix),
            Self::Mesh { local, suffix } if local.as_str() < peer => Some(suffix),
            _ => None,
        }
    }
}

impl PeerGroup {
    pub(super) fn links(&self, local: &str) -> Result<GroupLinks> {
        match (self.mesh, &self.server_suffix) {
            (false, None) => Ok(GroupLinks::Accept),
            (false, Some(suffix)) => Ok(GroupLinks::Dial(suffix.clone())),
            (true, Some(suffix)) if label(local) => Ok(GroupLinks::Mesh {
                local: local.to_owned(),
                suffix: suffix.clone(),
            }),
            (true, _) => Err("mesh requires a local DNS label and a server suffix".into()),
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Events {
    #[serde(default)]
    pub send: Vec<String>,
    #[serde(default)]
    pub receive: Vec<String>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct PoolSpec {
    pub name: String,
    pub service: String,
    pub namespace: String,
    pub methods: Vec<String>,
    pub watch_interval_ms: Option<u64>,
    #[serde(default)]
    pub callers: Vec<String>,
    pub provider: Option<String>,
    pub issuer: Option<String>,
    pub target: Option<String>,
    #[serde(default)]
    pub handoff: bool,
    pub recovery: Option<String>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Issuer {
    pub plugin: String,
    pub service: String,
    pub issuer: String,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Client {
    pub id: String,
    pub certificate: PathBuf,
    #[serde(default)]
    pub handoff: bool,
    #[serde(default)]
    pub recovery: bool,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "lowercase")]
pub(super) enum Directory {
    Local {
        plugin: String,
    },
    Connect {
        id: String,
        address: SocketAddr,
        server: String,
        certificate: PathBuf,
    },
    Serve {
        plugin: String,
        listen: SocketAddr,
        clients: Vec<Client>,
    },
}

// Also a single safe filename component. Forbid the separator between
// node ID and incarnation, so two tuples can never select the same file.
pub(super) fn label(id: &str) -> bool {
    (1..=63).contains(&id.len())
        && !id.starts_with('-')
        && !id.ends_with('-')
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn identifier(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn unique(names: &[String]) -> bool {
    names.iter().all(|n| identifier(n))
        && names.iter().collect::<BTreeSet<_>>().len() == names.len()
}

/// An optional pair. Do not silently derive one half from a different clock.
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Liveness {
    heartbeat_ms: u64,
    idle_ms: u64,
}

impl Spec {
    pub(super) fn source_id(&self) -> Option<&str> {
        match &self.discovery {
            Some(_) => Some(NodeDiscovery::ID),
            None => self.source.as_deref(),
        }
    }

    pub(super) fn provides_handoff(&self) -> bool {
        self.pools.iter().any(|p| p.provider.is_some() && p.handoff)
    }

    pub(super) fn requires_local_handoff(&self) -> bool {
        match &self.directory {
            Some(Directory::Serve { clients, .. }) => clients.iter().any(|c| c.handoff),
            Some(Directory::Local { .. }) => self.provides_handoff(),
            _ => false,
        }
    }

    pub(super) fn provides_recovery(&self) -> bool {
        self.pools
            .iter()
            .any(|p| p.provider.is_some() && p.recovery.is_some())
    }

    pub(super) fn requires_local_recovery(&self) -> bool {
        match &self.directory {
            Some(Directory::Serve { clients, .. }) => clients.iter().any(|c| c.recovery),
            Some(Directory::Local { .. }) => self.provides_recovery(),
            _ => false,
        }
    }

    pub(super) fn limits(&self) -> Result<Limits> {
        if self
            .deadline_clock_skew_ms
            .is_some_and(|ms| ms > 86_400_000)
        {
            return Err("invalid bridge deadline_clock_skew_ms".into());
        }
        let mut limits = Limits::default();
        if let Some(ms) = self.timeout_ms {
            if !(100..=86_400_000).contains(&ms) {
                return Err("invalid bridge timeout_ms".into());
            }
            let timeout = Duration::from_millis(ms);
            limits.timeout = timeout;
            limits.handshake = timeout;
            // Retain the original Profile behavior, including fractional ms.
            limits.heartbeat = timeout / 4;
            limits.idle = (timeout * 3).min(Duration::from_secs(86400));
        }
        if let Some(link) = &self.liveness {
            limits.heartbeat = Duration::from_millis(link.heartbeat_ms);
            limits.idle = Duration::from_millis(link.idle_ms);
        }
        limits.validate()?;
        Ok(limits)
    }

    pub(in crate::runtime) fn activation_owner(&self, id: &str) -> Option<&str> {
        self.peers
            .iter()
            .find(|peer| peer.allow_plugins.iter().any(|alias| alias == id))
            .map(|peer| peer.id.as_str())
    }

    pub(super) fn event_grants(&self) -> impl Iterator<Item = (Option<&str>, &Events)> {
        self.peers
            .iter()
            .filter_map(|p| {
                p.events
                    .as_ref()
                    .map(|events| (Some(p.id.as_str()), events))
            })
            .chain(
                self.peer_group
                    .iter()
                    .filter_map(|g| g.events.as_ref().map(|events| (None, events))),
            )
    }

    pub(super) fn capacity(&self) -> usize {
        self.peer_group
            .as_ref()
            .map_or(self.peers.len(), |g| g.capacity)
    }

    pub(in crate::runtime) fn validate(&self, profile: &Profile) -> Result<()> {
        if let Some(discovery) = &self.discovery {
            if self.source.is_some() {
                return Err("bridge.discovery and bridge.source are mutually exclusive".into());
            }
            discovery.validate(&self.id)?;
            if discovery.requires_blocking_pool() && profile.execution.is_none() {
                return Err("Kubernetes discovery requires a Profile execution budget".into());
            }
        }
        let local = matches!(self.bindings, Some(BindingStorage::Memory {}));
        if local != self.tls.is_none() {
            return Err(
                "bridge.tls is required for networked profiles and excluded in memory mode".into(),
            );
        }
        if local
            && (self.peer_group.is_some()
                || !self.peers.is_empty()
                || self
                    .pools
                    .iter()
                    .any(|p| p.provider.is_none() || p.callers.is_empty()))
        {
            return Err("memory bindings require local plugins only".into());
        }
        if let Some(storage) = &self.bindings {
            if self.directory.is_some() {
                return Err("bridge.bindings and bridge.directory are mutually exclusive".into());
            }
            storage.validate()?;
            if matches!(storage, BindingStorage::SharedFile { .. })
                && (self.listen.is_some_and(|addr| !addr.ip().is_loopback())
                    || !self
                        .discovery
                        .as_ref()
                        .is_some_and(NodeDiscovery::loopback_only))
            {
                return Err(
                    "shared-file is a static loopback fixture; use etcd for remote hosts".into(),
                );
            }
            if !local && profile.execution.is_none() {
                return Err("shared binding storage requires a Profile execution budget".into());
            }
            if !self.pools.iter().any(|p| p.target.is_some()) {
                return Err("bridge.bindings requires a pool with a binding target".into());
            }
            // A store alone cannot attest that the previous writer was fenced.
            if self.pools.iter().any(|p| p.recovery.is_some()) {
                return Err("binding recovery requires a verified external authority".into());
            }
        }
        if self.transport == Transport::Wss && self.source_id().is_none() {
            return Err("WSS peer transport requires a discovery source".into());
        }
        let root = |id: &str| -> Result<()> {
            let row = profile
                .rows
                .get(id)
                .ok_or_else(|| format!("undefined profile component {id}"))?;
            if row.disabled || row.owner.is_some() {
                return Err(format!("bridge requires an enabled root: {id}").into());
            }
            Ok(())
        };
        self.limits()?;
        let network = self.peer_group.is_some() || !self.peers.is_empty();
        let mut allowed = BTreeSet::new();
        let mut has_plugins = false;
        for peer in &self.peers {
            if !unique(&peer.start_plugins)
                || !unique(&peer.allow_plugins)
                || peer.start_plugins.len() > 64
                || peer.allow_plugins.len() > 64
            {
                return Err("invalid member plugin selection".into());
            }
            has_plugins |= !peer.start_plugins.is_empty() || !peer.allow_plugins.is_empty();
            for id in &peer.allow_plugins {
                root(id)?;
                // Infrastructure and fenced exports have their own retirement
                // rules. A connection may not bypass those on disconnect.
                if !allowed.insert(id)
                    || self.source.as_ref() == Some(id)
                    || self.issuers.iter().any(|i| &i.plugin == id)
                    || self
                        .pools
                        .iter()
                        .any(|p| p.provider.as_ref() == Some(id) && p.target.is_some())
                    || matches!(&self.directory, Some(Directory::Local { plugin } | Directory::Serve { plugin, .. }) if plugin == id)
                    || profile
                        .rows
                        .values()
                        .any(|row| row.owner.as_ref() == Some(id))
                {
                    return Err("member plugin requires one owner and a detachable role".into());
                }
            }
        }
        let mut topics = BTreeSet::new();
        let mut grants = 0usize;
        for (peer, events) in self.event_grants() {
            if !unique(&events.send)
                || !unique(&events.receive)
                || (events.send.is_empty() && events.receive.is_empty())
            {
                return Err("invalid or duplicate event grant".into());
            }
            topics.extend(events.send.iter().chain(&events.receive));
            let peers = if peer.is_some() { 1 } else { self.capacity() };
            grants = grants
                .saturating_add(peers.saturating_mul(events.send.len() + events.receive.len()));
            if topics.len() > 64 || grants > 65_536 {
                return Err("bridge event capacity exceeded".into());
            }
        }
        let inbound = self
            .peer_group
            .as_ref()
            .is_some_and(|g| g.mesh || g.server_suffix.is_none())
            || self.peers.iter().any(|p| p.server.is_none());
        if !identifier(&self.id)
            || !identifier(&self.scope)
            || self.capacity() > 4096
            || self.pools.len() > 64
            || (network || local) == (self.pools.is_empty() && topics.is_empty() && !has_plugins)
            || (!network && !local && !matches!(self.directory, Some(Directory::Serve { .. })))
            || self.source_id().is_some() != network
            || self.listen.is_some() != inbound
            || profile.rows.keys().any(|id| id.starts_with("bridge."))
        {
            return Err(
                "invalid bridge identity, capacity, source or listener configuration".into(),
            );
        }
        if let Some(source) = &self.source {
            root(source)?;
        }
        let mut issuers = BTreeSet::new();
        for issuer in &self.issuers {
            root(&issuer.plugin)?;
            if !identifier(&issuer.issuer)
                || !identifier(&issuer.service)
                || !issuers.insert(&issuer.plugin)
                || issuer.service.contains('#')
            {
                return Err("invalid or duplicate identity grant".into());
            }
        }
        let mut imports = BTreeSet::new();
        let mut exports = BTreeSet::new();
        let mut required_exports = BTreeSet::new();
        for pool in &self.pools {
            if !identifier(&pool.name)
                || !identifier(&pool.service)
                || !identifier(&pool.namespace)
                || pool.name.contains('#')
                || pool.service.contains('#')
                || pool.name.len() + pool.service.len() + 1 > 128
                || pool.service.starts_with("bridge.")
                || pool.service.starts_with("ctx.")
                || pool.watch_interval_ms.is_some_and(|ms| {
                    pool.callers.is_empty()
                        || !bridge::routing::WATCH_INTERVAL.contains(&Duration::from_millis(ms))
                })
                || pool.methods.is_empty()
                || !unique(&pool.methods)
                || !unique(&pool.callers)
                || (pool.provider.is_none() && pool.callers.is_empty())
                || imports.contains(&pool.name)
                || exports.contains(&pool.name)
                || pool.issuer.as_ref().is_some_and(|v| !identifier(v))
                || pool.target.as_ref().is_some_and(|t| !identifier(t))
                || pool
                    .recovery
                    .as_ref()
                    .is_some_and(|authority| !pool.handoff || !identifier(authority))
                || !rules::affinity_profile(
                    pool.handoff,
                    pool.target.is_some(),
                    pool.issuer.is_some(),
                    self.bindings.is_some()
                        || matches!(
                            self.directory,
                            Some(Directory::Connect { .. } | Directory::Local { .. })
                        ),
                )
            {
                return Err(format!("invalid routing pool {}", pool.name).into());
            }
            if let Some(provider) = &pool.provider {
                root(provider)?;
                exports.insert(pool.name.clone());
                if pool.callers.is_empty() {
                    required_exports.insert(pool.name.clone());
                }
            }
            if !pool.callers.is_empty() {
                for id in &pool.callers {
                    root(id)?;
                }
                imports.insert(pool.name.clone());
            }
        }
        let mut identities = BTreeSet::from([self.id.as_str()]);
        let mut imported = BTreeSet::new();
        let mut exported = BTreeSet::new();
        if let Some(group) = &self.peer_group {
            if !self.peers.is_empty()
                || group.capacity == 0
                || group.pins.as_os_str().is_empty()
                || !unique(&group.imports)
                || !unique(&group.exports)
                || group
                    .server_suffix
                    .as_ref()
                    .is_some_and(|s| !identifier(s) || s.split('.').any(|part| !label(part)))
            {
                return Err("invalid peer group".into());
            }
            group.links(&self.id)?;
            imported.extend(group.imports.iter().cloned());
            exported.extend(group.exports.iter().cloned());
        }
        for peer in &self.peers {
            if !identifier(&peer.id)
                || !identities.insert(&peer.id)
                || peer.server.as_ref().is_some_and(|v| !identifier(v))
                || !unique(&peer.imports)
                || !unique(&peer.exports)
                || (peer.imports.is_empty()
                    && peer.exports.is_empty()
                    && peer.events.is_none()
                    && peer.allow_plugins.is_empty()
                    && peer.start_plugins.is_empty())
            {
                return Err("invalid or repeated bridge peer".into());
            }
            imported.extend(peer.imports.iter().cloned());
            exported.extend(peer.exports.iter().cloned());
        }
        if (!local && imports != imported)
            || !exported.is_subset(&exports)
            || !required_exports.is_subset(&exported)
        {
            return Err("peer grants do not match pool directions".into());
        }
        match &self.directory {
            Some(Directory::Local { plugin }) => root(plugin)?,
            Some(Directory::Serve {
                plugin, clients, ..
            }) => {
                root(plugin)?;
                if clients.is_empty()
                    || clients.iter().any(|client| {
                        !identifier(&client.id)
                            || !identities.insert(&client.id)
                            || (client.recovery && !client.handoff)
                    })
                {
                    return Err("invalid or repeated directory client".into());
                }
            }
            Some(Directory::Connect { id, server, .. })
                if !identifier(server) || !identifier(id) || identities.contains(id.as_str()) =>
            {
                return Err("invalid or conflicting directory peer".into());
            }
            None | Some(Directory::Connect { .. }) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Spec, label};
    use serde_json::{Value, json};

    fn parse(extra: Value) -> serde_json::Result<Spec> {
        let mut doc = json!({
            "id": "reader", "scope": "lab",
            "tls": {"ca":"ca", "certificate":"cert","key":"key"}
        });
        doc.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(doc)
    }

    #[test]
    fn absent_liveness_preserves_existing_clocks() {
        let default = parse(json!({})).unwrap().limits().unwrap();
        assert_eq!(default.timeout, Duration::from_secs(30));
        assert_eq!(default.handshake, Duration::from_secs(5));
        assert_eq!(default.heartbeat, Duration::from_secs(10));
        assert_eq!(default.idle, Duration::from_secs(35));
        for ms in [100, 101, 1800, 12000, 86_400_000] {
            let val = parse(json!({"timeout_ms":ms})).unwrap().limits().unwrap();
            let t = Duration::from_millis(ms);
            assert_eq!((val.timeout, val.handshake), (t, t));
            assert_eq!(val.heartbeat, t / 4);
            assert_eq!(val.idle, (t * 3).min(Duration::from_secs(86400)));
        }
    }

    #[test]
    fn clock_skew_margin_is_optional_and_bounded() {
        assert_eq!(parse(json!({})).unwrap().deadline_clock_skew_ms, None);
        let skew = parse(json!({"deadline_clock_skew_ms":25})).unwrap();
        assert_eq!(skew.deadline_clock_skew_ms, Some(25));
        assert_eq!(
            skew.limits().unwrap().timeout,
            super::Limits::default().timeout
        );
        assert!(
            parse(json!({"deadline_clock_skew_ms":86_400_001}))
                .unwrap()
                .limits()
                .is_err()
        );
    }

    #[test]
    fn liveness_does_not_change_the_handshake_or_request_deadline() {
        for base in [
            json!({}),
            json!({"timeout_ms":101}),
            json!({"timeout_ms":12000}),
        ] {
            let legacy = parse(base.clone()).unwrap().limits().unwrap();
            let mut doc = base;
            doc["liveness"] = json!({"heartbeat_ms":500,"idle_ms":4000});
            let tuned = parse(doc).unwrap().limits().unwrap();
            assert_eq!(tuned.timeout, legacy.timeout);
            assert_eq!(tuned.handshake, legacy.handshake);
            assert_eq!(tuned.heartbeat, Duration::from_millis(500));
            assert_eq!(tuned.idle, Duration::from_secs(4));
        }
    }

    #[test]
    fn malformed_link_timing_cannot_fall_back_to_defaults() {
        for value in [
            json!({}),
            json!({"heartbeat_ms":500}),
            json!({"idle_ms":4000}),
            json!({"heartbeat_ms":1,"idle_ms":2,"timeout_ms":4}),
            json!({"heartbeat_ms":-1,"idle_ms":4}),
            json!({"heartbeat_ms":1,"idle_ms":1.5}),
        ] {
            assert!(parse(json!({"liveness":value})).is_err());
        }
        for (beat, idle) in [
            (0u64, 5u64),
            (1, 1),
            (2, 1),
            (10, 86_400_001),
            (u64::MAX - 1, u64::MAX),
        ] {
            assert!(
                parse(json!({"liveness":{"heartbeat_ms":beat,"idle_ms":idle}}))
                    .unwrap()
                    .limits()
                    .is_err()
            );
        }
        for ms in [0, 99, 86_400_001, u64::MAX] {
            assert!(
                parse(json!({"timeout_ms":ms, "liveness":{"heartbeat_ms":1,"idle_ms":2}}))
                    .unwrap()
                    .limits()
                    .is_err()
            );
        }
    }

    #[test]
    fn pin_selectors_have_one_unambiguous_filename() {
        for value in [
            "", "..", ".", "a.b", "a/b", "a\\b", "a b", "-a", "a-", "A", "a\0", "α",
        ] {
            assert!(!label(value), "{value:?}");
        }
        assert!(label("worker-a"));
        assert!(label("7bd1440f-16b3-44d1-ad98-ca6b78ce8be4"));
        assert!(label(&"n".repeat(63)));
        assert!(!label(&"n".repeat(64)));
    }

    #[test]
    fn mesh_selects_one_initiator_even_when_every_node_exports_and_imports() {
        let group = parse(json!({
            "peer_group":{"capacity":8,"pins":"pins","server_suffix":"lab.test","mesh":true}
        }))
        .unwrap()
        .peer_group
        .unwrap();
        let names = ["a", "a-1", "a-10", "a-2", "b"];
        for u in names {
            for v in names {
                let left = group.links(u).unwrap().dial_suffix(v).is_some();
                let right = group.links(v).unwrap().dial_suffix(u).is_some();
                assert_eq!(left, u < v);
                assert_eq!(left ^ right, u != v);
            }
        }
        assert!(group.links("not.a.label").is_err());
        let mut single = group;
        single.server_suffix = None;
        assert!(single.links("a").is_err());
        single.mesh = false;
        assert_eq!(single.links("a").unwrap().dial_suffix("b"), None);
        single.server_suffix = Some("lab.test".into());
        assert_eq!(
            single.links("b").unwrap().dial_suffix("a"),
            Some("lab.test")
        );
    }
}
