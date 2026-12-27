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
        ];
        if d.provide.iter().any(|shape| {
            shape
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
        let mut pinned = source == Some(id) || store == Some(id);
        for pool in &spec.pools {
            if let Some(provider) = &pool.provider {
                if d.provide.iter().any(|s| s.key == pool.service) != (id == provider) {
                    return Err(format!("wrong provider for {}", pool.service).into());
                }
                pinned |= id == provider;
            } else {
                let slot = format!("{}#{}", pool.service, pool.name);
                let caller = pool.callers.iter().any(|c| c == id);
                if caller != d.inject.iter().chain(&d.optional).any(|s| s.key == slot) {
                    return Err(format!("undeclared or unauthorized import {slot}").into());
                }
                pinned |= caller;
            }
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
        if let Some(provider) = &pool.provider {
            return self.declarations[provider]
                .provide
                .iter()
                .find(|s| s.key == pool.service)
                .cloned()
                .ok_or_else(|| format!("missing approved export {}", pool.service).into());
        }
        let d = &self.declarations[&pool.callers[0]];
        d.inject
            .iter()
            .chain(&d.optional)
            .find(|s| s.key == slot)
            .cloned()
            .ok_or_else(|| format!("missing approved import {slot}").into())
    }

    pub(super) fn register(
        &self,
        builder: &mut NodeBuilder,
        contracts: &mut Contracts,
    ) -> Result<Roots> {
        let mut roots = Roots::default();
        if self.spec.source.is_some() {
            contracts.add::<NodeSourceService>()?;
            builder.routing_capacity(self.spec.capacity())?;
        }
        if let Some(Directory::Serve { plugin, .. } | Directory::Local { plugin }) =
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
            let mut shape = self.shape(spec, slot)?;
            if spec.provider.is_none() {
                contracts.add_incremental_route(name, shape.clone())?;
            }
            shape.key.clone_from(&spec.service);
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
            let local_store = |selection: host::ComponentSelection<'static>| {
                if spec.target.is_some()
                    && matches!(self.spec.directory, Some(Directory::Local { .. }))
                {
                    let mut selection =
                        selection.bind_dependency::<BindingStoreService>(Some(STORE), None);
                    if spec.handoff && spec.provider.is_some() {
                        selection =
                            selection.bind_dependency::<BindingHandoffService>(Some(STORE), None);
                    }
                    if spec.recovery.is_some() && spec.provider.is_some() {
                        selection =
                            selection.bind_dependency::<BindingRecoveryService>(Some(STORE), None);
                    }
                    selection
                } else {
                    selection
                }
            };
            if let Some(provider) = &spec.provider {
                let drain = pool.provide(builder, component, &[])?;
                roots.exports.insert(
                    name,
                    (
                        provider.clone(),
                        local_store(pool.provider_selection(component)),
                        drain,
                    ),
                );
            } else {
                let callers = spec
                    .callers
                    .iter()
                    .map(|id| profile::slot(id))
                    .collect::<Result<Vec<_>>>()?;
                pool.consume_incremental(builder, component, &callers)?;
                roots
                    .imports
                    .push(local_store(host::ComponentSelection::new(component)));
            }
        }
        Ok(roots)
    }
}
