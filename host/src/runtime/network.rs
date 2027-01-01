//! The standard host owns one Bridge node, one kernel and one Profile.
//! Bridge can own discovery and binding storage for the lifetime of the node.
//! Profiles may instead select approved adapters for either capability.
use super::*;
use bridge::{
    Limits, Node, NodeBuilder, Supervisor, Tls,
    routing::{
        BindingStorage, Drain, ImageContract, Member, Network, NodeDiscovery, NodeRecord, Pool,
        RetirementStatus, SourceState, Subscription,
    },
};
use plugin_sdk::{
    affinity::{BindingHandoffService, BindingRecoveryService, BindingStoreService},
    host::Service,
    routing::{InstanceId, NodeSourceService},
};
use serde_json::json;
use std::{
    collections::BTreeSet,
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};
use tokio::net::TcpListener;

mod config;
mod grants;
pub(super) use config::Spec;
use config::{Directory, Transport};
pub(super) use grants::Grants;

const STORE: &str = "bridge.directory";
const STORE_PROXY: &str = "bridge.directory.proxy";
const HANDOFF_PROXY: &str = "bridge.directory.handoff";
const RECOVERY_PROXY: &str = "bridge.directory.recovery";

#[derive(Default)]
struct Roots {
    imports: Vec<host::ComponentSelection<'static>>,
    exports: BTreeMap<&'static str, (String, host::ComponentSelection<'static>, Drain)>,
}

impl Roots {
    fn target(&self, images: &BTreeMap<&'static str, Selected>) -> Result<Target> {
        let mut roots = self.imports.clone();
        for (id, selection, _) in self.exports.values() {
            if images.contains_key(id.as_str()) {
                roots.push(selection.clone());
            }
        }
        selection_target(Target::new(&roots), images)
    }
}

enum StoreLink {
    Serve(TcpListener, Tls),
    Dial(String, String, String, Tls),
}

struct Listener {
    source: &'static str,
    transport: Transport,
    tls: Tls,
    socket: Option<TcpListener>,
    peers: BTreeMap<String, (Member, Option<String>, Vec<u8>)>,
    group: Option<Group>,
}

/// An operator-controlled, read-only trust directory, independent of the
/// discovery source. Files contain public leaf certificates only. Never
/// derive permissions from an observed node name or from a remote claim.
struct Group {
    pins: PathBuf,
    template: Member,
    links: config::GroupLinks,
    reserved: BTreeSet<Vec<u8>>,
}

fn credential(file: &Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Do not block startup or discovery on a mistaken FIFO mount.
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let input = options.open(file)?;
    if !input.metadata()?.is_file() {
        return Err(std::io::Error::other("expected regular DER file"));
    }
    input.take(65537).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > 65536 {
        return Err(std::io::Error::other("expected a bounded DER credential"));
    }
    Ok(bytes)
}

impl Group {
    fn approve(&self, row: &NodeRecord) -> Result<Option<Member>> {
        if !config::label(&row.id) || !config::label(&row.incarnation) {
            return Err("invalid credential selector".into());
        }
        let file = self
            .pins
            .join(format!("{}.{}.der", row.id, row.incarnation));
        let leaf = match credential(&file) {
            Ok(bytes) if !self.reserved.contains(&bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Ok(_) => return Err("reserved TLS identity".into()),
            Err(e) => return Err(e.into()),
        };
        let mut member = self.template.clone();
        member.id.clone_from(&row.id);
        member.incarnation.clone_from(&row.incarnation);
        Ok(Some(match self.links.dial_suffix(&row.id) {
            Some(suffix) => {
                let address = row.address.as_deref().ok_or("missing remote endpoint")?;
                address.parse::<std::net::SocketAddr>()?;
                member.dial_tls(address, &format!("{}.{suffix}", row.id), leaf)
            }
            None => member.accept_tls(leaf),
        }))
    }
}

impl Listener {
    fn follow(self, node: &Node) -> Result<Subscription> {
        let refresh = self.group.as_ref().map(|_| Duration::from_secs(1));
        let network = match self.transport {
            Transport::Tls => Network::new(node, self.tls, self.socket)?,
            Transport::Wss => Network::new_wss(node, self.tls, self.socket)?,
        };
        network.follow_plugin(self.source, refresh, move |record| {
            if let Some(group) = &self.group {
                return group.approve(record);
            }
            let Some((peer, server, pin)) = self.peers.get(&record.id) else {
                return Err("unapproved member in discovery snapshot".into());
            };
            let mut member = peer.clone();
            member.incarnation.clone_from(&record.incarnation);
            Ok(Some(match server {
                Some(server) => {
                    let address = record.address.as_deref().ok_or("missing remote endpoint")?;
                    member.dial_tls(address, server, pin.clone())
                }
                None => member.accept_tls(pin.clone()),
            }))
        })
    }
}

fn member(
    id: &str,
    scope: &str,
    imports: &[String],
    exports: &[String],
    retain: bool,
) -> Result<Member> {
    let mut grant = Member::new(id, scope, "");
    for name in imports {
        grant = grant.import(profile::slot(name)?);
    }
    for name in exports {
        grant = grant.export(profile::slot(name)?);
    }
    if retain {
        grant = grant.retain_bound_calls_during_drain();
    }
    Ok(grant)
}

// Bind ports and read local credentials before activating any image.
// A peer ID, TLS identity or permission is never read from the plugin's
// address, the command payload, or a remote service advertisement.
async fn prepare_links(
    builder: &mut NodeBuilder,
    spec: &Spec,
    root: &Path,
) -> Result<(Option<Listener>, Option<StoreLink>)> {
    if matches!(spec.bindings, Some(BindingStorage::Memory {})) {
        return Ok((None, None));
    }
    let identity = spec.tls.as_ref().ok_or("missing Bridge TLS identity")?;
    let read = |path: &Path| credential(&root.join(path));
    let leaf = read(&identity.certificate)?;
    let mut identities = BTreeSet::from([leaf.clone()]);
    let tls = Tls::new(read(&identity.ca)?, vec![leaf], read(&identity.key)?)?;
    let mut pin = |file: &Path| -> Result<Vec<u8>> {
        let cert = read(file)?;
        if !identities.insert(cert.clone()) {
            return Err("one TLS leaf cannot identify multiple nodes".into());
        }
        Ok(cert)
    };
    let mut listener = if let Some(source) = spec.source_id() {
        let mut peers = BTreeMap::new();
        for peer in &spec.peers {
            let grant = member(
                &peer.id,
                &spec.scope,
                &peer.imports,
                &peer.exports,
                peer.retain_bound_calls,
            )?;
            peers.insert(
                peer.id.clone(),
                (grant, peer.server.clone(), pin(&peer.certificate)?),
            );
        }
        let socket = match spec.listen {
            Some(address) => Some(TcpListener::bind(address).await?),
            None => None,
        };
        Some(Listener {
            source: profile::slot(source)?,
            transport: spec.transport,
            tls: tls.clone(),
            socket,
            peers,
            group: None,
        })
    } else {
        None
    };
    let link = match &spec.directory {
        Some(Directory::Serve {
            listen, clients, ..
        }) => {
            let mut approved = tls;
            for client in clients {
                approved = approved.trust(&client.id, pin(&client.certificate)?)?;
                builder
                    .peer(&client.id)
                    .expect_scope(&spec.scope)?
                    .export::<BindingStoreService>()?;
                if client.handoff {
                    builder.peer(&client.id).export::<BindingHandoffService>()?;
                }
                if client.recovery {
                    builder
                        .peer(&client.id)
                        .export::<BindingRecoveryService>()?;
                }
            }
            Some(StoreLink::Serve(TcpListener::bind(listen).await?, approved))
        }
        Some(Directory::Connect {
            id,
            address,
            server,
            certificate,
        }) => {
            builder
                .peer(id)
                .expect_scope(&spec.scope)?
                .import_as::<BindingStoreService>(
                    STORE_PROXY,
                    None,
                    Some(STORE),
                    BindingStoreService::METHODS,
                )?;
            if spec.provides_handoff() {
                builder.peer(id).import_as::<BindingHandoffService>(
                    HANDOFF_PROXY,
                    None,
                    Some(STORE),
                    BindingHandoffService::METHODS,
                )?;
            }
            if spec.provides_recovery() {
                builder.peer(id).import_as::<BindingRecoveryService>(
                    RECOVERY_PROXY,
                    None,
                    Some(STORE),
                    BindingRecoveryService::METHODS,
                )?;
            }
            Some(StoreLink::Dial(
                id.clone(),
                address.to_string(),
                server.clone(),
                tls.trust(id, pin(certificate)?)?,
            ))
        }
        None | Some(Directory::Local { .. }) => None,
    };
    if let (Some(group), Some(listener)) = (&spec.peer_group, &mut listener) {
        let pins = root.join(&group.pins);
        if !pins.is_dir() {
            return Err("missing trusted peer directory".into());
        }
        listener.group = Some(Group {
            pins,
            template: member(
                "",
                &spec.scope,
                &group.imports,
                &group.exports,
                group.retain_bound_calls,
            )?,
            links: group.links(&spec.id)?,
            reserved: identities,
        });
    }
    Ok((listener, link))
}

pub(super) struct Running {
    pub(super) node: Node,
    pub(super) grants: Grants,
    roots: Roots,
    source: Option<Subscription>,
    directory: Option<Supervisor>,
}

#[derive(serde::Serialize)]
struct PlannedRetirement<'a> {
    pool: &'static str,
    plugin: &'a str,
    #[serde(flatten)]
    activation: RetirementStatus,
    reason: Option<&'static str>,
}

impl PlannedRetirement<'_> {
    fn reason(status: &RetirementStatus) -> Option<&'static str> {
        if !status.retiring {
            Some("retirement_required")
        } else if status.seal.is_none() {
            Some("seal_unconfirmed")
        } else if !status.admission_closed {
            Some("bindings_remain")
        } else if status.bound_calls != 0 {
            Some("bound_calls_remain")
        } else {
            None
        }
    }
}

impl Running {
    pub(super) fn protects_exports(&self) -> bool {
        self.grants.spec.provides_handoff()
    }

    /// The local stop signal survives a lost seal receipt. An operator may
    /// repeat this command for the exact same activation to reconcile it.
    pub(super) async fn retire(&self, pool: &str, id: &str) -> Result<Value> {
        let (_, _, drain) = self.roots.exports.get(pool).ok_or("unknown export")?;
        let instance = InstanceId::from_host(id.to_owned());
        drain.retire(&instance)?;
        let kernel = self.node.kernel();
        let handle = if matches!(self.grants.spec.directory, Some(Directory::Local { .. })) {
            kernel.service::<BindingHandoffService>(self.node.scope())
        } else {
            kernel.service_named::<BindingHandoffService>(self.node.scope(), STORE)
        }
        .ok_or("local gate closed, retirement authority unavailable")?;
        let report = tokio::time::timeout(
            self.node.limits().timeout,
            BindingHandoffService::bind(&handle).seal(instance.clone()),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|r| r.instance == instance)
        .ok_or("local gate closed, retirement seal unconfirmed")?;
        let calls = drain.confirm_retirement(&report)?;
        Ok(json!({"pool":pool, "retirement":report, "bound_calls":calls}))
    }

    pub(super) async fn apply(
        &self,
        next: &BTreeMap<&'static str, Selected>,
    ) -> Result<host::TargetReport> {
        self.node.set_target(self.roots.target(next)?).await
    }

    fn planned_retirements(&self) -> impl Iterator<Item = PlannedRetirement<'_>> {
        self.roots
            .exports
            .iter()
            .flat_map(|(&pool, (id, _, drain))| {
                drain
                    .retirement_status()
                    .into_iter()
                    .map(move |activation| {
                        let reason = PlannedRetirement::reason(&activation);
                        PlannedRetirement {
                            pool,
                            plugin: id,
                            activation,
                            reason,
                        }
                    })
            })
    }

    fn blocked<'a>(
        rows: impl IntoIterator<Item = PlannedRetirement<'a>>,
    ) -> plugin_sdk::ComponentError {
        let rows: Vec<_> = rows.into_iter().collect();
        format!("planned plugin change blocked: {}", json!(rows)).into()
    }

    pub(super) async fn apply_planned(
        &self,
        next: &BTreeMap<&'static str, Selected>,
    ) -> Result<host::TargetReport> {
        if !self.protects_exports() {
            return self.apply(next).await;
        }
        let kernel = self.node.kernel();
        // Capture the registry before reading the activation ledgers. The
        // edit cannot later consume a receipt against another generation.
        let view = kernel
            .registry(self.node.scope())
            .ok_or("bridge scope unavailable")?;
        let blocked: Vec<_> = self
            .planned_retirements()
            .filter(|row| row.reason.is_some())
            .collect();
        let mut retain = BTreeSet::new();
        for row in &blocked {
            let (_, component, _) = &self.roots.exports[row.pool];
            let component = component.id();
            if let Some(live) = view.components.iter().find(|entry| {
                entry.component == component && entry.state == host::ComponentState::Active
            }) {
                retain.insert(live.component);
            }
        }
        let local_authority = match &self.grants.spec.directory {
            Some(Directory::Local { plugin } | Directory::Serve { plugin, .. })
                if !blocked.is_empty() =>
            {
                view.services
                    .iter()
                    .find(|entry| {
                        entry.available
                            && entry.binding.key().service == BindingHandoffService::ID
                            && entry.origin.component() == plugin
                    })
                    .map(|entry| entry.origin.component())
            }
            _ => None,
        };
        retain.extend(local_authority);
        let target = self.roots.target(next)?;
        let result = self
            .node
            .set_target_retaining_at(target, &view, &retain.into_iter().collect::<Vec<_>>())
            .await;
        if let Err(error) = &result
            && let Some(host::ReconcileError::Prepare(host::PrepareError::RetentionRequired(
                component,
            ))) = error.downcast_ref::<host::ReconcileError>()
        {
            return Err(Self::blocked(blocked.into_iter().filter(|row| {
                local_authority == Some(*component)
                    || self.roots.exports[row.pool].1.id() == *component
            })));
        }
        result
    }

    pub(super) fn check_planned_stop(&self) -> Result<()> {
        let blocked: Vec<_> = self
            .planned_retirements()
            .filter(|row| row.reason.is_some())
            .collect();
        if blocked.is_empty() {
            Ok(())
        } else {
            Err(Self::blocked(blocked))
        }
    }

    pub(super) fn check_planned_plugin_change(&self, id: &str) -> Result<()> {
        let authority = matches!(
            &self.grants.spec.directory,
            Some(Directory::Local { plugin } | Directory::Serve { plugin, .. }) if plugin == id
        );
        let blocked: Vec<_> = self
            .planned_retirements()
            .filter(|row| row.reason.is_some() && (row.plugin == id || authority))
            .collect();
        if blocked.is_empty() {
            Ok(())
        } else {
            Err(Self::blocked(blocked))
        }
    }

    fn connect(&mut self, listener: Option<Listener>, directory: Option<StoreLink>) -> Result<()> {
        self.grants.attach(&self.node)?;
        self.directory = match directory {
            Some(StoreLink::Serve(socket, tls)) => Some(self.node.listen_tls(socket, tls)?),
            Some(StoreLink::Dial(id, address, server, tls)) => {
                Some(self.node.dial_tls(&id, address, &server, tls)?)
            }
            None => None,
        };
        self.source = listener.map(|s| s.follow(&self.node)).transpose()?;
        Ok(())
    }

    pub(super) async fn close(&mut self) -> Result<()> {
        // A failed supervisor must not skip withdrawal of the other one.
        for (_, _, drain) in self.roots.exports.values() {
            drain.begin();
        }
        self.roots = Roots::default();
        let source = match self.source.take() {
            Some(subscription) => subscription.close().await,
            None => Ok(()),
        };
        let directory = match self.directory.take() {
            Some(link) => link.close().await,
            None => Ok(()),
        };
        source.and(directory)
    }

    pub(super) fn diagnostics(&self) -> Value {
        let (revision, peers) = self.node.routing_links();
        let limits = self.node.limits();
        let timing = json!({
            "timeout_ms": limits.timeout.as_millis(),
            "handshake_ms": limits.handshake.as_millis(),
            "heartbeat_ms": limits.heartbeat.as_micros() as f64 / 1000.0,
            "idle_ms": limits.idle.as_millis(),
        });
        let source = self.source.as_ref().map(|s| match s.state() {
            SourceState::Waiting => json!({"state":"waiting"}),
            SourceState::Rejected => json!({"state":"rejected"}),
            SourceState::Applied {
                provider,
                revision,
                applied,
            } => json!({"state":"applied","plugin":provider,"revision":revision,"applied":applied}),
        });
        let describe = |link: &bridge::Status| {
            json!({"ready":link.connected && link.ready, "epoch":link.epoch,
                "listener_count":link.listeners.len(),
                "plugin_catalog":link.plugins, "unavailable_plugins":link.unavailable,
                "waiting_plugins":link.waiting, "selection_rejected":link.rejected,
                "dial_failure":link.dial_failure,
                "services":link.services.iter().map(|s| json!({"key":s.key,"name":s.name})).collect::<Vec<_>>()})
        };
        let mut links = BTreeMap::new();
        for id in self.node.peers() {
            if let Ok(link) = self.node.status(id) {
                links.insert(id.to_owned(), describe(&link));
            }
        }
        for peer in peers {
            let mut row = describe(&peer.status);
            row["incarnation"] = peer.incarnation.into();
            row["draining"] = peer.draining.into();
            links.insert(peer.id, row);
        }
        let stats = self.node.routing_stats();
        let directory = match &self.grants.spec.directory {
            Some(Directory::Local { .. } | Directory::Serve { .. }) => self
                .node
                .kernel()
                .service::<BindingStoreService>(self.node.scope())
                .is_some(),
            _ => self
                .node
                .kernel()
                .service_named::<BindingStoreService>(self.node.scope(), STORE)
                .is_some(),
        };
        let exports: BTreeMap<_, _> = self
            .roots
            .exports
            .iter()
            .filter_map(|(name, (_, _, drain))| {
                let ids = drain.activations();
                (!ids.is_empty()).then_some((name, ids))
            })
            .collect();
        let activated: BTreeMap<_, _> = self
            .node
            .kernel()
            .registry(self.node.scope())
            .into_iter()
            .flat_map(|view| {
                view.components
                    .iter()
                    .filter(|c| c.state == host::ComponentState::Active)
                    .filter_map(|c| {
                        self.grants
                            .spec
                            .activation_owner(c.component)
                            .map(|peer| (c.component, peer))
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        json!({"activated_plugins":activated,"id":self.node.id(),"scope":self.node.scope(),"transport":self.grants.spec.transport,"source":source,"revision":revision,"timing":timing,"links":links,
            "handoff_exports": exports,
            "planned_retirements": self.planned_retirements().collect::<Vec<_>>(),
            // Registration, not a storage health check. Do not publish volume paths.
            "directory":directory,
            "bindings":self.grants.spec.bindings.as_ref().map(BindingStorage::kind),
            "probes":stats.probes,"hits":stats.locator_hits,"misses":stats.locator_misses,
            "failed":stats.failed_probes,"deferred":stats.deferred_probes})
    }
}

pub(super) async fn start(
    source: PluginSource,
    profile: &Profile,
    spec: &Spec,
    builder: host::KernelBuilder,
    mut contracts: Contracts,
    loader: DylibLoader,
) -> Result<Host> {
    let mut builder = NodeBuilder::from_builder(&spec.id, &spec.scope, builder);
    builder.limits(spec.limits()?);
    if let Some(skew) = spec.deadline_clock_skew_ms {
        builder.deadline_clock_skew(Duration::from_millis(skew));
    }
    let grants = Grants::new(spec, &source, profile)?;
    let roots = grants.register(&mut builder, &mut contracts)?;
    let (listener, directory) = prepare_links(&mut builder, spec, &source.directory).await?;
    let mut images = ProfileAssembly::register(
        source,
        &spec.scope,
        builder.kernel(),
        contracts,
        loader,
        profile,
        Some(&grants),
    )?;
    grants.register_events(&mut builder, &images.contracts)?;
    grants.register_activations(&mut builder, &roots, &mut images.active)?;
    let node = builder.start(roots.target(&images.active)?).await?;
    let mut running = Running {
        node,
        grants,
        roots,
        source: None,
        directory: None,
    };
    if let Err(error) = running.connect(listener, directory) {
        let close = running.close().await;
        running.node.set_target(Target::default()).await?;
        close?;
        return Err(error);
    }
    let mut runtime = Host::new(
        Engine::Network(Box::new(running)),
        images.loader,
        images.contracts,
        Some(images.source),
        profile.execution,
    );
    runtime.budgets = images.budgets;
    runtime.registered = images.registered;
    runtime.active = images.active;
    Ok(runtime)
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    fn profile() -> Profile {
        Profile {
            rows: BTreeMap::new(),
            execution: None,
            bridge: None,
        }
    }

    fn spec() -> Value {
        json!({
            "id":"reader", "scope":"lab", "transport":"wss",
            "tls":{"ca":"ca","certificate":"cert","key":"key"},
            "discovery":{"kind":"static","nodes":[
                {"id":"worker","incarnation":"v1","address":"127.0.0.1:7000"}
            ]},
            "peers":[{"id":"worker","server":"worker.test","certificate":"peer",
                "start_plugins":["probe"]}]
        })
    }

    #[test]
    fn profile_permits_exactly_one_source_and_reserves_the_builtin_root() -> Result<()> {
        let mut profile = profile();
        let mut doc = spec();
        let inline: Spec = serde_json::from_value(doc.clone())?;
        inline.validate(&profile)?;
        assert_eq!(inline.source_id(), Some(NodeDiscovery::ID));

        profile
            .rows
            .insert("inventory".into(), profile::Row::default());
        doc["source"] = json!("inventory");
        let both: Spec = serde_json::from_value(doc.clone())?;
        assert!(both.validate(&profile).is_err());
        doc.as_object_mut().unwrap().remove("discovery");
        let external: Spec = serde_json::from_value(doc.clone())?;
        external.validate(&profile)?;
        assert_eq!(external.source_id(), Some("inventory"));
        doc.as_object_mut().unwrap().remove("source");
        assert!(
            serde_json::from_value::<Spec>(doc)?
                .validate(&profile)
                .is_err()
        );

        profile
            .rows
            .insert(NodeDiscovery::ID.into(), profile::Row::default());
        assert!(inline.validate(&profile).is_err());
        Ok(())
    }

    #[test]
    fn kubernetes_requires_an_explicit_execution_budget_before_start() -> Result<()> {
        let mut profile = profile();
        let mut doc = spec();
        doc["discovery"] = json!({
            "kind":"kubernetes", "namespace":"lab", "service":"workers",
            "port":"https", "cluster":{"kind":"in-cluster"}
        });
        let spec: Spec = serde_json::from_value(doc)?;
        assert!(spec.validate(&profile).is_err());
        profile.execution = Some(serde_json::from_value(json!({
            "blockingWorkers":1,"queueCapacity":8,"queueBytes":8192
        }))?);
        spec.validate(&profile)
    }

    #[tokio::test]
    async fn builtin_discovery_survives_reassembly_without_loading_an_image() -> Result<()> {
        let profile = profile();
        let spec: Spec = serde_json::from_value(spec())?;
        spec.validate(&profile)?;
        let source = PluginSource {
            directory: Default::default(),
            profile: "test".into(),
        };
        let grants = Grants::new(&spec, &source, &profile)?;
        let mut image = Description::new("other");
        image.provide.push(serde_json::from_value(json!({
            "key":NodeSourceService::ID.name,"version":"1.0","methods":{},"signatures":{}
        }))?);
        assert!(
            grants
                .check("other", &profile::Row::default(), &image)
                .is_err()
        );

        let mut builder = NodeBuilder::new(&spec.id, &spec.scope);
        let roots = grants.register(&mut builder, &mut Contracts::new())?;
        let images = BTreeMap::new();
        let node = builder.start(roots.target(&images)?).await?;
        let service = node
            .kernel()
            .service::<NodeSourceService>(node.scope())
            .ok_or("missing built-in source")?;
        let view = NodeSourceService::bind(&service)
            .next(0)
            .await?
            .ok_or("empty view")?;
        assert_eq!(view.nodes.len(), 1);
        assert_eq!(view.nodes[0].id, "worker");
        node.set_target(roots.target(&images)?).await?;
        assert!(service.is_current());
        node.set_target(Target::default()).await?;
        assert!(!service.is_current());
        Ok(())
    }
}
