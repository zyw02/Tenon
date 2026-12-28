//! Resolve only reviewed image metadata. Never synthesize a Rust service from
//! network input. Consumer and provider calculate the same contract digest.
use super::*;
use config::PoolSpec;
use dylib_loader::services::{Plugin, Shape};
use plugin_sdk::discovery::IncrementalServiceService;
use ring::digest::{SHA256, digest};
use std::sync::{OnceLock, Weak};

pub(in crate::runtime) struct Grants {
    pub(in crate::runtime) spec: Spec,
    declarations: BTreeMap<String, Description>,
    kernel: Arc<OnceLock<Weak<Kernel>>>,
}

impl Grants {
    pub(super) fn new(spec: &Spec, source: &PluginSource, profile: &Profile) -> Result<Self> {
        // Keep the original contract after an unload. Reusing an alias with
        // different permissions, ownership or shape needs a new profile boot.
        let mut declarations = BTreeMap::new();
        for (id, row) in &profile.rows {
            if row.disabled {
                continue;
            }
            let declaration = approved(&source.directory, &row.name)?.description;
            if &declaration.name != id {
                return Err(format!("profile ID mismatch for {id}").into());
            }
            declarations.insert(id.clone(), declaration);
        }
        Ok(Self {
            spec: spec.clone(),
            declarations,
            kernel: Arc::new(OnceLock::new()),
        })
    }

    pub(super) fn attach(&self, node: &Node) -> Result<()> {
        self.kernel
            .set(node.weak_kernel())
            .map_err(|_| "already attached".into())
    }

    fn provider(&self, id: &str, service: &str) -> bool {
        self.declarations
            .get(id)
            .is_some_and(|d| d.provide.iter().any(|s| s.key == service))
    }

    pub(in crate::runtime) fn check(
        &self,
        id: &str,
        row: &profile::Row,
        d: &Description,
    ) -> Result<bool> {
        let spec = &self.spec;
        let source = spec.source.as_deref();
        let store = match &spec.directory {
            Some(Directory::Serve { plugin, .. } | Directory::Local { plugin }) => {
                Some(plugin.as_str())
            }
            _ => None,
        };
        let private = [
            NodeSourceService::ID.name,
            BindingStoreService::ID.name,
            BindingHandoffService::ID.name,
            BindingRecoveryService::ID.name,
            "bridge.routing",
        ];
        if d.provide.iter().any(|shape| {
            shape.key == "bridge.routing"
                || shape
                    .key
                    .split_once('#')
                    .is_some_and(|(base, _)| private.contains(&base))
        }) {
            return Err("bridge infrastructure exports use their reserved unnamed contract".into());
        }
        for (name, expected) in [
            (NodeSourceService::ID.name, source),
            (BindingStoreService::ID.name, store),
        ] {
            if d.provide.iter().any(|s| s.key == name) != (expected == Some(id)) {
                return Err(format!("wrong provider for {name}").into());
            }
        }
        let extension = d
            .provide
            .iter()
            .any(|s| s.key == BindingHandoffService::ID.name);
        if !rules::directory_role(store == Some(id), extension, spec.requires_local_handoff()) {
            return Err("handoff must belong to the configured binding directory".into());
        }
        let recovery = d
            .provide
            .iter()
            .any(|s| s.key == BindingRecoveryService::ID.name);
        if !rules::directory_role(store == Some(id), recovery, spec.requires_local_recovery()) {
            return Err("recovery must belong to the configured binding directory".into());
        }
        for shape in d.inject.iter().chain(&d.optional) {
            let key = shape.key.split('#').next().unwrap_or_default();
            if private.contains(&key) {
                return Err("infrastructure services are private to the bridge adapter".into());
            }
        }
        let participates = |desc: &Description| {
            spec.event_grants().any(|(_, grant)| {
                desc.emits.iter().any(|e| grant.send.contains(&e.topic))
                    || desc
                        .observes
                        .iter()
                        .chain(&desc.hooks)
                        .any(|e| grant.receive.contains(&e.topic))
            })
        };
        let mut pinned = spec.activation_owner(id).is_some()
            || source == Some(id)
            || store == Some(id)
            || participates(d)
            || self.declarations.get(id).is_some_and(participates);
        for pool in &spec.pools {
            if let Some(provider) = &pool.provider {
                if d.provide.iter().any(|s| s.key == pool.service) != (id == provider) {
                    return Err(format!("wrong provider for {}", pool.service).into());
                }
                pinned |= id == provider;
            }
            let slot = format!("{}#{}", pool.service, pool.name);
            let caller = pool.callers.iter().any(|c| c == id);
            if caller != d.inject.iter().chain(&d.optional).any(|s| s.key == slot) {
                return Err(format!("undeclared or unauthorized import {slot}").into());
            }
            pinned |= caller;
        }
        for grant in &spec.issuers {
            if id == grant.plugin {
                if !self.provider(id, &grant.service) {
                    return Err("identity grant must refer to the issuer's own service".into());
                }
                pinned = true;
            }
        }
        if !rules::eligible_role(
            pinned,
            row.owner.is_none(),
            self.declarations.get(id) == Some(d),
        ) {
            return Err("bridge role or approved interface changed; restart the host".into());
        }
        Ok(pinned)
    }

    pub(in crate::runtime) fn authorize(
        &self,
        id: &str,
        row: &profile::Row,
        d: &Description,
        plugin: Plugin,
    ) -> Result<Plugin> {
        self.check(id, row, d)?;
        let Some(issuer) = self.spec.issuers.iter().find(|i| i.plugin == id) else {
            return Ok(plugin);
        };
        let kernel = self.kernel.clone();
        let scope = self.spec.scope.clone();
        let service = profile::slot(&issuer.service)?;
        // An image cannot retain an old activation's authority. The kernel
        // also checks the real current caller before it signs the request.
        plugin.allow_principal_issuer(&issuer.issuer, move || {
            let kernel = kernel
                .get()
                .and_then(Weak::upgrade)
                .ok_or("identity issuer offline")?;
            let handle = kernel
                .service_named::<IncrementalServiceService>(&scope, service)
                .ok_or("identity issuer unavailable")?;
            Ok(handle.grant_invocation()?)
        })
    }

    fn shape(&self, pool: &PoolSpec, slot: &str) -> Result<Shape> {
        let mut approved = None;
        if let Some(provider) = &pool.provider {
            let shape = self.declarations[provider]
                .provide
                .iter()
                .find(|s| s.key == pool.service)
                .cloned()
                .ok_or_else(|| format!("missing approved export {}", pool.service))?;
            approved = Some(shape);
        }
        for caller in &pool.callers {
            let d = &self.declarations[caller];
            let mut shape = d
                .inject
                .iter()
                .chain(&d.optional)
                .find(|s| s.key == slot)
                .cloned()
                .ok_or_else(|| format!("missing approved import {slot}"))?;
            shape.key.clone_from(&pool.service);
            if approved.as_ref().is_some_and(|previous| previous != &shape) {
                return Err(format!("incompatible approved pool interface {slot}").into());
            }
            approved.get_or_insert(shape);
        }
        approved.ok_or_else(|| "missing routing pool interface".into())
    }

    /// Move approved remote-triggered rows out of the local target. Their
    /// exact artifact, configuration and routing companions stay on this host.
    pub(super) fn register_activations(
        &self,
        builder: &mut NodeBuilder,
        roots: &Roots,
        images: &mut BTreeMap<&'static str, Selected>,
    ) -> Result<()> {
        for peer in &self.spec.peers {
            for id in &peer.allow_plugins {
                let selected = images
                    .remove(id.as_str())
                    .ok_or("missing approved member plugin")?;
                let companions = roots
                    .exports
                    .values()
                    .filter(|(provider, _, _)| provider == id)
                    .map(|(_, selection, _)| selection.clone())
                    .collect();
                builder.allow_member_plugin(
                    &peer.id,
                    selected.deployment.selection(),
                    companions,
                )?;
            }
            for id in &peer.start_plugins {
                builder.request_member_plugin(&peer.id, id)?;
            }
        }
        Ok(())
    }

    /// Bind the host's resident, reviewed codecs after the images register
    /// their contracts. A local topic name alone never identifies a wire type.
    pub(super) fn register_events(
        &self,
        builder: &mut NodeBuilder,
        contracts: &Contracts,
    ) -> Result<()> {
        for (peer, grant) in self.spec.event_grants() {
            for (send, topics) in [(true, &grant.send), (false, &grant.receive)] {
                for name in topics {
                    let declaration = self
                        .declarations
                        .values()
                        .find_map(|d| {
                            if send {
                                d.emits.iter().find(|event| &event.topic == name)
                            } else {
                                d.observes
                                    .iter()
                                    .chain(&d.hooks)
                                    .find(|event| &event.topic == name)
                            }
                        })
                        .ok_or_else(|| {
                            format!(
                                "missing approved event declaration or wrong direction for {name}"
                            )
                        })?;
                    // Phase orders listeners on one kernel. Only the actual
                    // wire shape (including sync vs async) participates here.
                    let bytes = serde_json::to_vec(&(
                        name,
                        &declaration.version,
                        &declaration.mode,
                        &declaration.signature,
                    ))?;
                    let hash = digest(&SHA256, &bytes);
                    let fingerprint: String =
                        hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
                    let wire = format!("bridge.event.{fingerprint}");
                    builder.routing_event(
                        peer,
                        &wire,
                        contracts.incremental_event_codec(name)?,
                        send,
                    )?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn register(
        &self,
        builder: &mut NodeBuilder,
        contracts: &mut Contracts,
    ) -> Result<Roots> {
        let mut roots = Roots::default();
        if self.spec.source_id().is_some() {
            builder.routing_capacity(self.spec.capacity())?;
            if let Some(discovery) = &self.spec.discovery {
                // Keep the source selected on every target change. It is never
                // enrolled as a dynamic image or exposed to the image catalog.
                discovery.register(builder)?;
                roots
                    .imports
                    .push(host::ComponentSelection::new(NodeDiscovery::ID));
            } else {
                contracts.add::<NodeSourceService>()?;
            }
        }
        if let Some(storage) = &self.spec.bindings {
            // Only the Bridge route adapters use this private, named service.
            // No dynamic image gains a contract or an activation grant.
            storage.register(builder, STORE, self.spec.provides_handoff())?;
            roots
                .imports
                .push(host::ComponentSelection::new(BindingStorage::ID));
        } else if let Some(Directory::Serve { plugin, .. } | Directory::Local { plugin }) =
            &self.spec.directory
        {
            contracts.add::<BindingStoreService>()?;
            let extension = self.provider(plugin, BindingHandoffService::ID.name);
            if !rules::directory_role(true, extension, self.spec.requires_local_handoff()) {
                return Err("configured handoff requires the same directory plugin to provide ctx.binding-handoff".into());
            }
            if extension {
                contracts.add::<BindingHandoffService>()?;
            }
            let recovery = self.provider(plugin, BindingRecoveryService::ID.name);
            if !rules::directory_role(true, recovery, self.spec.requires_local_recovery()) {
                return Err("configured recovery requires the same directory plugin to provide ctx.binding-recovery".into());
            }
            if recovery {
                contracts.add::<BindingRecoveryService>()?;
            }
        }
        for spec in &self.spec.pools {
            let name = profile::slot(&spec.name)?;
            let slot = profile::slot(&format!("{}#{name}", spec.service))?;
            let component = profile::slot(&format!("bridge.route.{name}"))?;
            let shape = self.shape(spec, slot)?;
            if !spec.callers.is_empty() {
                let mut import = shape.clone();
                import.key = slot.into();
                contracts.add_incremental_route(name, import)?;
            }
            let (major, minor) = shape
                .version
                .split_once('.')
                .ok_or("invalid service version")?;
            let hash = digest(&SHA256, &serde_json::to_vec(&shape)?);
            let fingerprint = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
            let methods = spec
                .methods
                .iter()
                .map(|m| {
                    shape
                        .methods
                        .get(m)
                        .map(|&a| (m.clone(), a))
                        .ok_or_else(|| format!("undeclared route method {m}"))
                })
                .collect::<std::result::Result<_, _>>()?;
            let mut pool = Pool::incremental(
                name,
                &spec.namespace,
                slot,
                ImageContract {
                    service: profile::slot(&spec.service)?,
                    major: major.parse()?,
                    minor: minor.parse()?,
                    methods,
                    affinity: shape.affinity,
                    fingerprint,
                },
            )?;
            if let Some(ms) = spec.watch_interval_ms {
                pool = pool.watch_interval(Duration::from_millis(ms))?;
            }
            if let Some(issuer) = &spec.issuer {
                pool = match &spec.target {
                    Some(target) => pool.affinity(target, STORE, issuer)?,
                    None => pool.principal_issuer(issuer)?,
                };
            }
            if spec.handoff {
                pool = pool.allow_handoff()?;
            }
            if let Some(authority) = &spec.recovery {
                pool = pool.allow_recovery(authority)?;
            }
            let local_store = |selection: host::ComponentSelection<'static>, export: bool| {
                if spec.target.is_some()
                    && matches!(self.spec.directory, Some(Directory::Local { .. }))
                {
                    let mut selection =
                        selection.bind_dependency::<BindingStoreService>(Some(STORE), None);
                    if spec.handoff && export {
                        selection =
                            selection.bind_dependency::<BindingHandoffService>(Some(STORE), None);
                    }
                    if spec.recovery.is_some() && export {
                        selection =
                            selection.bind_dependency::<BindingRecoveryService>(Some(STORE), None);
                    }
                    selection
                } else {
                    selection
                }
            };
            let mixed = spec.provider.is_some() && !spec.callers.is_empty();
            let router = if mixed {
                profile::slot(&format!("bridge.consume.{name}"))?
            } else {
                component
            };
            if let Some(provider) = &spec.provider {
                let drain = if mixed {
                    pool.provide_with_local_router(builder, component, &[], router)?
                } else {
                    pool.provide(builder, component, &[])?
                };
                roots.exports.insert(
                    name,
                    (
                        provider.clone(),
                        local_store(pool.provider_selection(component), true),
                        drain,
                    ),
                );
            }
            if !spec.callers.is_empty() {
                let callers = spec
                    .callers
                    .iter()
                    .map(|id| profile::slot(id))
                    .collect::<Result<Vec<_>>>()?;
                if mixed {
                    pool.consume_incremental_with_local_gateway(builder, router, &callers)?;
                } else {
                    pool.consume_incremental(builder, router, &callers)?;
                }
                roots
                    .imports
                    .push(local_store(host::ComponentSelection::new(router), false));
            }
        }
        Ok(roots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding_document() -> Value {
        json!({
            "id":"worker", "scope":"lab", "listen":"127.0.0.1:7801",
            "tls":{"ca":"ca","certificate":"cert","key":"key"},
            "discovery":{"kind":"static","nodes":[{"id":"reader","incarnation":"r1"}]},
            "peers":[{"id":"reader","certificate":"peer","exports":["items"]}],
            "pools":[{"name":"items","namespace":"tenant","service":"sample.item",
                "methods":["edit"],"provider":"worker","issuer":"accounts",
                "target":"documents","handoff":true,"recovery":null}],
            "directory":null, "bindings":{"kind":"shared-file","path":"/mounted/bindings"}
        })
    }

    fn binding_profile() -> Result<Profile> {
        Ok(Profile {
            rows: BTreeMap::from([("worker".into(), profile::Row::default())]),
            execution: Some(serde_json::from_value(json!({
                "blockingWorkers":1,"queueCapacity":8,"queueBytes":8192
            }))?),
            bridge: None,
        })
    }

    #[test]
    fn memory_and_loopback_bindings_cannot_span_hosts() -> Result<()> {
        let mut profile = binding_profile()?;
        let validates = |doc: &Value, profile: &Profile| -> Result<()> {
            serde_json::from_value::<Spec>(doc.clone())?.validate(profile)
        };
        let mut network = binding_document();
        network["listen"] = json!("0.0.0.0:7801");
        assert!(validates(&network, &profile).is_err());
        let remote = json!({"kind":"etcd", "endpoint":"https://10.0.0.1:2379",
            "ca_file":"/ca.pem", "certificate_file":"/worker.pem", "key_file":"/worker.key",
            "cluster_id":"123", "prefix":"/lab/bindings"});
        network["bindings"] = remote;
        validates(&network, &profile)?;
        network["tls"] = Value::Null;
        assert!(validates(&network, &profile).is_err());
        let mut doc = binding_document();
        doc["discovery"]["nodes"][0]["address"] = json!("10.0.0.1:7801");
        assert!(validates(&doc, &profile).is_err());
        doc["bindings"] = json!({"kind":"memory"});
        assert!(validates(&doc, &profile).is_err());
        profile.execution = None;
        profile
            .rows
            .insert("reader".into(), profile::Row::default());
        for key in ["peers", "tls", "listen", "discovery"] {
            doc.as_object_mut().unwrap().remove(key);
        }
        assert!(validates(&doc, &profile).is_err());
        doc["pools"][0]["callers"] = json!(["reader"]);
        validates(&doc, &profile)?;
        doc["discovery"] = binding_document()["discovery"].clone();
        assert!(validates(&doc, &profile).is_err());
        Ok(())
    }

    #[test]
    fn builtin_storage_is_exclusive_and_cannot_attest_to_recovery() -> Result<()> {
        let mut profile = binding_profile()?;
        let doc = binding_document();
        let spec: Spec = serde_json::from_value(doc.clone())?;
        spec.validate(&profile)?;
        for (pointer, value) in [
            ("/pools/0/recovery", json!("authority")),
            ("/pools/0/issuer", Value::Null),
            ("/bindings", Value::Null),
            ("/bindings/path", json!("relative")),
            ("/directory", json!({"kind":"local","plugin":"worker"})),
        ] {
            let mut invalid = doc.clone();
            *invalid.pointer_mut(pointer).unwrap() = value;
            assert!(
                serde_json::from_value::<Spec>(invalid)?
                    .validate(&profile)
                    .is_err(),
                "{pointer}"
            );
        }
        let mut plain = doc;
        plain["pools"][0]["target"] = Value::Null;
        plain["pools"][0]["handoff"] = false.into();
        assert!(
            serde_json::from_value::<Spec>(plain.clone())?
                .validate(&profile)
                .is_err()
        );
        profile.execution = None;
        assert!(spec.validate(&profile).is_err());
        plain["bindings"] = Value::Null;
        serde_json::from_value::<Spec>(plain)?.validate(&profile)
    }

    #[tokio::test]
    async fn private_bindings_survive_image_reassembly_but_not_bridge_shutdown() -> Result<()> {
        let spec: Spec = serde_json::from_value(binding_document())?;
        spec.validate(&binding_profile()?)?;
        let mut worker = Description::new("worker");
        worker.provide.push(serde_json::from_value(json!({
            "key":"sample.item","version":"1.0","methods":{"edit":1},"signatures":{"edit":"edit"}
        }))?);
        let grants = Grants {
            spec,
            declarations: BTreeMap::from([("worker".into(), worker)]),
            kernel: Arc::new(OnceLock::new()),
        };
        let mut builder = NodeBuilder::new("worker", "lab");
        let roots = grants.register(&mut builder, &mut Contracts::new())?;
        let target = || roots.target(&BTreeMap::new());
        let node = builder.start(target()?).await?;
        let named = node
            .kernel()
            .service_named::<BindingStoreService>(node.scope(), STORE)
            .ok_or("missing built-in storage")?;
        assert!(
            node.kernel()
                .service::<BindingStoreService>(node.scope())
                .is_none()
        );
        assert!(
            node.kernel()
                .service_named::<BindingHandoffService>(node.scope(), STORE)
                .is_some()
        );
        assert!(
            node.kernel()
                .service_named::<BindingRecoveryService>(node.scope(), STORE)
                .is_none()
        );

        for key in [BindingStoreService::ID.name, BindingHandoffService::ID.name] {
            let mut image = Description::new("other");
            let mut shape: Shape = serde_json::from_value(json!({
                "key":key, "version":"1.0","methods":{},"signatures":{}
            }))?;
            let rejected = |img: &Description| {
                grants
                    .check("other", &profile::Row::default(), img)
                    .is_err()
            };
            image.provide.push(shape.clone());
            assert!(rejected(&image));
            image.provide.clear();
            shape.key = format!("{key}#{STORE}");
            image.optional.push(shape);
            assert!(rejected(&image));
        }
        node.set_target(target()?).await?;
        assert!(named.is_current());
        node.set_target(Target::default()).await?;
        assert!(!named.is_current());
        Ok(())
    }
}
