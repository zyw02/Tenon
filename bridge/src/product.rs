//! Configuration is local authority. A peer may choose a registered alias
//! and validated configuration, never a program, a path or a service grant.
use super::*;
use crate::policy::Allowed;
use kernel::ServiceKey;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
mod connectors;
#[cfg(feature = "process")]
mod spawn;
#[cfg(all(feature = "tls", feature = "process"))]
mod worker;
#[cfg(feature = "tls")]
pub(crate) use connectors::Carrier;
use connectors::Planned;
#[cfg(all(feature = "tls", feature = "process"))]
pub use worker::Worker;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub disabled: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    #[serde(default = "one")]
    pub format: u8,
    pub id: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub isolate: Vec<String>,
    pub rows: Vec<Row>,
    #[serde(skip)]
    directory: PathBuf,
}
fn one() -> u8 {
    1
}
fn yes() -> bool {
    true
}
fn name(s: &str) -> bool {
    valid(s)
        && !s.contains([':', '/', '\\'])
        && !s.starts_with("@br.")
        && !s.chars().any(char::is_whitespace)
}
impl NodeConfig {
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() > 1 << 20 {
            return Err("configuration exceeds 1 MiB".into());
        }
        let mut config: Self = serde_json::from_str(text)?;
        config.directory = std::env::current_dir()?;
        config.check()?;
        Ok(config)
    }
    pub fn read(file: impl AsRef<Path>) -> Result<Self> {
        let path = file.as_ref().canonicalize()?;
        let mut text = String::new();
        use std::io::Read;
        std::fs::File::open(&path)?
            .take((1 << 20) + 1)
            .read_to_string(&mut text)?;
        let mut config = Self::parse(&text)?;
        config.directory = path
            .parent()
            .ok_or("no configuration directory")?
            .to_owned();
        Ok(config)
    }
    pub fn scope(&self) -> &str {
        self.scope.as_deref().unwrap_or(&self.id)
    }
    fn check(&self) -> Result<()> {
        if self.format != 1 || !name(&self.id) || !valid(self.scope()) || self.rows.len() > 4096 {
            return Err("invalid node, format or row count".into());
        }
        let mut ids = BTreeSet::new();
        for row in &self.rows {
            if !name(&row.id) || !valid(&row.name) || !ids.insert(&row.id) {
                return Err(format!("invalid or duplicate row {}", row.id).into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ConnectionSettings {
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    uid: Option<u32>,
    #[serde(default)]
    deferred: bool,
    #[serde(default)]
    tls: Option<connectors::Certificates>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default = "yes")]
    discover: bool,
    #[serde(default)]
    transit: bool,
    #[serde(default)]
    takeover: bool,
    #[serde(default)]
    private: Vec<String>,
    #[serde(default)]
    driver: Value,
}
struct Inventory {
    links: BTreeMap<String, Row>,
    deferred: BTreeSet<String>,
    factories: BTreeMap<Id, Allowed>,
    keys: BTreeSet<ServiceKey>,
    private: BTreeSet<Id>,
    directory: PathBuf,
}

type Selection = (Value, ComponentSelection<'static>);
#[derive(Default)]
struct Plan {
    local: BTreeMap<Id, Selection>,
    isolated: BTreeSet<ServiceKey>,
    remote: BTreeMap<String, Desired>,
    suspended: BTreeSet<String>,
}
impl Plan {
    fn target(&self) -> Target {
        let roots: Vec<_> = self.local.values().map(|(_, s)| s.clone()).collect();
        self.isolated
            .iter()
            .fold(Target::new(&roots), |t, &key| t.isolate_key(key))
    }
}

impl Inventory {
    fn plan(&self, c: &NodeConfig, old: Option<&Plan>) -> Result<Plan> {
        c.check()?;
        let links: BTreeMap<_, _> = c.rows.iter().map(|r| (&r.id, r)).collect();
        if c.directory != self.directory
            || self.links.iter().any(|(id, old)| {
                links
                    .get(id)
                    .is_none_or(|new| new.name != old.name || new.config != old.config)
            })
        {
            return Err(
                "changing connection identities or credentials requires a new product".into(),
            );
        }
        let mut plan = Plan::default();
        for key in &c.isolate {
            let mut found = false;
            for &local in &self.keys {
                if local.service.name == key {
                    found = true;
                    plan.isolated.insert(local);
                }
            }
            if !found {
                return Err(format!("unknown private service {key}").into());
            }
        }
        for id in self.links.keys() {
            if !self.deferred.contains(id) {
                plan.remote.insert(id.clone(), Desired::new());
            }
            if links[id].disabled {
                plan.suspended.insert(id.clone());
            }
        }
        for row in c.rows.iter().filter(|r| !r.disabled) {
            if self.links.contains_key(&row.id) {
                continue;
            }
            if let Some((peer, alias)) = row.name.split_once(':') {
                let entries = plan
                    .remote
                    .get_mut(peer)
                    .ok_or_else(|| format!("{}: unknown peer {peer}", row.id))?;
                if !valid(alias)
                    || entries
                        .insert(alias.to_owned(), row.config.clone())
                        .is_some()
                {
                    return Err(format!("{}: invalid or duplicate remote plugin", row.id).into());
                }
                continue;
            }
            let factory = self
                .factories
                .get(row.name.as_str())
                .ok_or_else(|| format!("{}: unknown local plugin {}", row.id, row.name))?;
            if self.private.contains(&factory.id) || plan.local.contains_key(factory.id) {
                return Err(format!("{}: already assigned to another row or peer", row.id).into());
            }
            let selection = match old.and_then(|o| o.local.get(factory.id)) {
                Some((value, selection)) if *value == row.config => selection.clone(),
                _ => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (factory.configure)(&row.config)
                }))
                .map_err(|_| "local configuration decoder panicked")??,
            };
            plan.local
                .insert(factory.id, (row.config.clone(), selection));
        }
        Ok(plan)
    }
}

type Driver = Box<dyn Fn(Node, String, &Value, &Path) -> Result<Supervisor> + Send + Sync>;
type PeerAuthorization = Box<dyn FnOnce(&mut Peer) -> Result<()> + Send + Sync>;

/// The host registers normal SDK plugin factories. Typed configurations
/// require one decoder. Neither side lists service imports or exports.
pub struct ProductBuilder {
    kernel: KernelBuilder,
    limits: Limits,
    configured: BTreeMap<Id, Allowed>,
    drivers: BTreeMap<String, Driver>,
    authorizations: BTreeMap<String, PeerAuthorization>,
    #[cfg(feature = "tls")]
    sessions: BTreeMap<String, Arc<crate::sessions::Grant>>,
}
/// Local profile selections for adapters registered by the host.
pub struct ProductSelections<'a> {
    configured: &'a mut BTreeMap<Id, Allowed>,
}
impl ProductSelections<'_> {
    /// Decode one selected component and its local dependency bindings.
    /// The selection must belong to the factory named by the profile row.
    pub fn selection(
        &mut self,
        id: Id,
        configure: impl Fn(&Value) -> Result<ComponentSelection<'static>> + Send + Sync + 'static,
    ) -> Result<()> {
        if self.configured.contains_key(id) {
            return Err("duplicate configuration decoder".into());
        }
        self.configured.insert(
            id,
            Allowed {
                companions: Vec::new(),
                id,
                configure: Arc::new(move |value| {
                    let selection = configure(value)?;
                    if selection.id() != id {
                        return Err("selection changed the registered plugin id".into());
                    }
                    Ok(selection)
                }),
            },
        );
        Ok(())
    }
}
impl Default for ProductBuilder {
    fn default() -> Self {
        Self::new()
    }
}
impl ProductBuilder {
    pub fn new() -> Self {
        Self::from_kernel(plugin_sdk::host::builder())
    }
    pub fn from_kernel(kernel: KernelBuilder) -> Self {
        Self {
            kernel,
            limits: Limits::default(),
            configured: Default::default(),
            drivers: Default::default(),
            authorizations: Default::default(),
            #[cfg(feature = "tls")]
            sessions: Default::default(),
        }
    }
    pub fn kernel(&mut self) -> &mut KernelBuilder {
        &mut self.kernel
    }
    pub fn limits(&mut self, limits: Limits) -> &mut Self {
        self.limits = limits;
        self
    }
    pub fn configured<C: Send + Sync + 'static>(
        &mut self,
        id: Id,
        decode: impl Fn(&Value) -> Result<C> + Send + Sync + 'static,
    ) -> Result<&mut Self> {
        ProductSelections {
            configured: &mut self.configured,
        }
        .selection(id, move |value| {
            Ok(ComponentSelection::configured(id, decode(value)?))
        })?;
        Ok(self)
    }

    /// Optional transports are compiled into the host. Their settings can
    /// only come from a local connection row's driver field.
    pub fn driver(
        &mut self,
        id: &str,
        start: impl Fn(Node, String, &Value, &Path) -> Result<Supervisor> + Send + Sync + 'static,
    ) -> Result<&mut Self> {
        if !valid(id)
            || id.contains(':')
            || id.starts_with("bridge/")
            || self.drivers.contains_key(id)
        {
            return Err("invalid or duplicate connection driver".into());
        }
        self.drivers.insert(id.to_string(), Box::new(start));
        Ok(self)
    }

    /// Install explicit local policy on a configured connection. This runs
    /// after the row's policy has been parsed and before the peer is added.
    /// Reload cannot transfer this authorization to a different peer.
    pub fn authorize_peer(
        &mut self,
        id: &str,
        authorize: impl FnOnce(&mut Peer) -> Result<()> + Send + Sync + 'static,
    ) -> Result<&mut Self> {
        if !valid(id) || self.authorizations.contains_key(id) {
            return Err("invalid or duplicate bridge peer authorization".into());
        }
        self.authorizations.insert(id.into(), Box::new(authorize));
        Ok(self)
    }

    /// Register a normal named service and grant its wire methods to one
    /// configured requester. The provider must be selected in NodeConfig.
    /// Targets must be distinct deferred TLS dial rows without remote rows.
    #[cfg(feature = "tls")]
    pub fn grant_sessions(
        &mut self,
        requester: &str,
        component: Id,
        name: Id,
        plans: BTreeMap<String, crate::sessions::SessionPlan>,
    ) -> Result<&mut Self> {
        let assigned: BTreeSet<_> = self
            .sessions
            .values()
            .flat_map(|grant| grant.peers())
            .collect();
        if self.sessions.contains_key(requester)
            || plans
                .values()
                .any(|plan| assigned.contains(plan.peer.as_str()))
        {
            return Err("session requester or target already has a grant".into());
        }
        let grant =
            crate::sessions::Grant::register(self.kernel(), requester, component, name, plans)?;
        self.sessions.insert(requester.into(), grant);
        Ok(self)
    }

    pub async fn start(self, config: NodeConfig) -> Result<Product> {
        self.start_with(config, |_, _| Ok(())).await
    }

    /// Install deployment-owned node adapters before selecting the profile.
    /// Use the node builder to register routing pools and discovery sources.
    /// Selection decoders can route named dependencies for those factories.
    pub async fn start_with(
        mut self,
        config: NodeConfig,
        install: impl FnOnce(&mut NodeBuilder, &mut ProductSelections<'_>) -> Result<()>,
    ) -> Result<Product> {
        config.check()?;
        self.limits.validate()?;
        let mut builder = NodeBuilder::from_builder(&config.id, config.scope(), self.kernel);
        builder.limits(self.limits);
        install(
            &mut builder,
            &mut ProductSelections {
                configured: &mut self.configured,
            },
        )?;
        let mut inventory = Inventory {
            factories: BTreeMap::new(),
            links: Default::default(),
            deferred: Default::default(),
            keys: Default::default(),
            private: Default::default(),
            directory: config.directory.clone(),
        };
        for m in builder.kernel().manifests() {
            let id = m.id;
            let factory = self.configured.remove(id).unwrap_or_else(|| Allowed {
                companions: Vec::new(),
                id,
                configure: Arc::new(move |v| {
                    if !v.is_null() {
                        return Err(format!("{id}: this plugin takes no configuration").into());
                    }
                    Ok(ComponentSelection::new(id))
                }),
            });
            inventory.factories.insert(id, factory);
            inventory.keys.extend(m.exports.iter().map(|e| e.key()));
            inventory.keys.extend(m.imports.iter().map(|e| e.key()));
        }
        if !self.configured.is_empty() {
            return Err("decoder without matching factory".into());
        }
        let mut connections = Vec::new();
        for row in &config.rows {
            let external = self.drivers.get(&row.name);
            if !row.name.starts_with("bridge/") && external.is_none() {
                continue;
            }
            if row.id == config.id {
                return Err("a node cannot connect to itself".into());
            }
            let settings: ConnectionSettings = serde_json::from_value(row.config.clone())?;
            if settings.deferred {
                inventory.deferred.insert(row.id.clone());
            }
            let mut peer = Peer::new(&row.id);
            if settings.takeover {
                peer.takeover();
            }
            if settings.discover {
                peer.discover();
            }
            if settings.transit {
                if !settings.discover {
                    return Err("transit requires discovery".into());
                }
                peer.transit();
            }
            if let Some(s) = &settings.scope {
                peer.expect_scope(s)?;
            }
            for k in &settings.private {
                peer.private(k)?;
            }
            for plugin in &settings.allow {
                let allowed = inventory
                    .factories
                    .get(plugin.as_str())
                    .ok_or_else(|| format!("{}: unknown plugin {plugin}", row.id))?;
                if !inventory.private.insert(allowed.id) {
                    return Err("a factory slot may have only one remote owner".into());
                }
                peer.plugins.insert(allowed.id, allowed.clone());
            }
            if let Some(authorize) = self.authorizations.remove(&row.id) {
                authorize(&mut peer)?;
            }
            #[cfg(feature = "tls")]
            if let Some(grant) = self.sessions.get(&row.id) {
                if settings.deferred {
                    return Err("a session requester requires a standing connection".into());
                }
                grant.export(&mut peer)?;
            }
            builder.add_peer(peer)?;
            Planned::add(
                &mut connections,
                row,
                &settings,
                &config.directory,
                external,
            )
            .await?;
            inventory.links.insert(row.id.clone(), row.clone());
        }
        if let Some(id) = self.authorizations.keys().next() {
            return Err(format!("bridge authorization requires a connection row: {id}").into());
        }
        #[cfg(feature = "tls")]
        {
            for (requester, grant) in &self.sessions {
                if !inventory.links.contains_key(requester)
                    || grant.peers().any(|peer| !inventory.deferred.contains(peer))
                {
                    return Err(
                        "session grant requires one configured requester and deferred targets"
                            .into(),
                    );
                }
            }
            let mut immediate = Vec::new();
            for connection in connections {
                match connection {
                    Planned::Deferred(peer, dial) => {
                        let owner = self
                            .sessions
                            .values()
                            .find(|grant| grant.peers().any(|target| target == peer))
                            .ok_or("deferred connection has no session grant")?;
                        owner.prepare(&peer, dial)?;
                    }
                    running => immediate.push(running),
                }
            }
            connections = immediate;
        }
        let plan = inventory.plan(&config, None)?;
        for (id, selected) in &plan.remote {
            builder.peer(id).desired.clone_from(selected);
        }
        let node = builder.start(plan.target()).await?;
        #[cfg(feature = "tls")]
        for grant in self.sessions.values() {
            grant.bind_node(&node)?;
        }
        for id in &plan.suspended {
            node.set_peer_enabled(id, false).await?;
        }
        let mut result = Product {
            node,
            inventory,
            plan,
            links: Vec::new(),
            #[cfg(feature = "tls")]
            sessions: self.sessions.into_values().collect(),
        };
        if let Some(report) = result.node.kernel().target_report(result.node.scope())
            && !report.startup_failures.is_empty()
        {
            result.close().await?;
            return Err(
                format!("local startup failed: {:?}", report.startup_failures.keys()).into(),
            );
        }
        for connection in connections {
            match connection.open(&result.node) {
                Ok(link) => result.links.push(link),
                Err(error) => {
                    result.close().await?;
                    return Err(error);
                }
            }
        }
        Ok(result)
    }
}

/// One reconciliation report. Each node commits its own rows. No distributed
/// transaction or automatic replay of application calls is implied.
#[derive(Debug, Default)]
pub struct Rollout {
    pub ready: Vec<String>,
    pub deferred: Vec<String>,
    /// Explicitly disabled connections are distinct from missing peers.
    pub suspended: Vec<String>,
    pub errors: BTreeMap<String, String>,
    pub local: TargetReport,
}
#[must_use = "keep the product alive to supervise configured links"]
pub struct Product {
    node: Node,
    inventory: Inventory,
    plan: Plan,
    links: Vec<connectors::Running>,
    #[cfg(feature = "tls")]
    sessions: Vec<Arc<crate::sessions::Grant>>,
}
impl Product {
    /// The actual bound endpoints of the built-in TLS listeners, including
    /// ephemeral ports. A group of pinned peers can share one listener.
    #[cfg(feature = "tls")]
    pub fn listeners(&self) -> impl Iterator<Item = std::net::SocketAddr> + '_ {
        self.links.iter().filter_map(|l| l.address)
    }
    pub fn node(&self) -> &Node {
        &self.node
    }
    pub async fn reload(&mut self, path: impl AsRef<Path>) -> Result<Rollout> {
        self.apply(NodeConfig::read(path)?).await
    }
    pub async fn apply(&mut self, config: NodeConfig) -> Result<Rollout> {
        if config.id != self.node.id() || config.scope() != self.node.scope() {
            return Err("cannot change node identity during a reload".into());
        }
        let mut plan = self.inventory.plan(&config, Some(&self.plan))?;
        for desired in plan.remote.values() {
            if serde_json::to_vec(desired)?.len() + protocol::HEADER > self.node.limits().max_frame
            {
                return Err("remote selection exceeds frame limit".into());
            }
        }
        // Revoke first, before a local edit can make a newly public service
        // visible on a link being disabled in this same reload.
        let mut resume = Vec::new();
        let staging = async {
            for id in &plan.suspended {
                if !self.node.status(id)?.suspended {
                    resume.push(id.as_str());
                }
                self.node.set_peer_enabled(id, false).await?;
            }
            let report = self.node.set_target(plan.target()).await?;
            if !report.startup_failures.is_empty() {
                self.node.set_target(self.plan.target()).await?;
                return Err(
                    format!("local startup failed: {:?}", report.startup_failures.keys()).into(),
                );
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(report)
        }
        .await;
        let local = match staging {
            Ok(report) => report,
            Err(error) => {
                for id in resume {
                    self.node.set_peer_enabled(id, true).await?;
                }
                return Err(error);
            }
        };
        let mut result = Rollout {
            local,
            ..Default::default()
        };
        for peer in &self.inventory.deferred {
            if plan.suspended.contains(peer) {
                result.suspended.push(peer.clone());
            } else {
                self.node.set_peer_enabled(peer, true).await?;
            }
        }
        for (peer, desired) in &mut plan.remote {
            if self.node.status(peer)?.suspended {
                // Stage the new target while admission is still closed.
                // A returning peer must never see the previous selection.
                self.node.configure_remote(peer, desired.clone()).await?;
                if plan.suspended.contains(peer) {
                    result.suspended.push(peer.clone());
                } else {
                    self.node.set_peer_enabled(peer, true).await?;
                    result.deferred.push(peer.clone());
                }
                continue;
            }
            if !self.node.status(peer)?.rejected && *desired == self.node.remote_target(peer)? {
                let s = self.node.status(peer)?;
                if s.ready && s.waiting.is_empty() && s.unavailable.is_empty() {
                    result.ready.push(peer.clone());
                } else {
                    result.deferred.push(peer.clone());
                }
                continue;
            }
            match self.node.configure_remote(peer, desired.clone()).await {
                Ok(Some(s)) if s.waiting.is_empty() && s.unavailable.is_empty() => {
                    result.ready.push(peer.clone())
                }
                Ok(_) => result.deferred.push(peer.clone()),
                Err(e) => {
                    result.errors.insert(peer.clone(), e.to_string());
                    *desired = self.node.remote_target(peer)?;
                }
            }
        }
        // A service brought up by a remote edit can satisfy a previously
        // suspended local plugin before the deployment receipt arrives.
        if let Some(now) = self.node.kernel().target_report(self.node.scope()) {
            result.local = now;
        }
        self.plan = plan;
        Ok(result)
    }
    pub async fn close(mut self) -> Result<()> {
        let mut error = None;
        #[cfg(feature = "tls")]
        for grant in &self.sessions {
            if let Err(e) = grant.close().await {
                error.get_or_insert(e);
            }
        }
        for link in self.links.drain(..) {
            if let Err(e) = link.close().await {
                error.get_or_insert(e);
            }
        }
        self.node.kernel().close_scope(self.node.scope());
        error.map_or(Ok(()), Err)
    }
}
impl Drop for Product {
    fn drop(&mut self) {
        #[cfg(feature = "tls")]
        for grant in &self.sessions {
            grant.stop();
        }
        self.links.clear();
        self.node.kernel().close_scope(self.node.scope());
    }
}
