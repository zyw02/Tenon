//! SDK service plugins in approved Rust dylibs. Only resident shims are ever
//! visible to the kernel. Singletons live with the admitted service snapshot.
//! For async services and inline events the host lends a
//! guarded invocation port and polls on the admitting executor.
#[path = "events.rs"]
pub mod events;
mod incremental;
use plugin_abi::routing::{Failure, FailureKind, RouteError, affinity::AffinityError};
#[path = "../../../sdk/src/classify.rs"]
mod classify;
mod metadata;
pub(crate) use metadata::current_contracts;
pub use metadata::{check_image, read_contracts};
mod scopes;
use crate::{Artifact, Host, host::Instance, owner::Op};
use events::{EventCatalog, Grants};
use kernel::{ReplacementBase, ReplacementView};
pub use plugin_abi::services::{Description, Shape};
use plugin_abi::services::{Dispatch, Invocation, Operation, ReturnPath, Value};
use plugin_sdk::{
    Call, Ctx, Get, Manifest, ManifestExt, Provision, ProvisionState, Result, ServiceFuture, Setup,
    StartResult,
    channel::{LocalDispatch, LocalProxy, LocalService},
    discovery::{IncrementalServiceService, default_import_keys, visible_service_keys},
    host::{self, ComponentSelection, PluginRegistry},
};
pub use scopes::NeedsTarget;
mod alarm;
mod child;
mod effects;
mod provision;
pub(crate) mod request;
mod returns;
pub(super) mod routing;
mod startup;
mod task;
pub(super) use effects::prepare_group;
use plugin_abi::provision::{Check, Edit};
use std::{
    borrow::{Borrow, Cow},
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{mpsc, oneshot};

pub(super) struct Delivery {
    pub binding_hold: Option<plugin_sdk::affinity::InvocationHold>,
    pub execution: Option<Arc<dyn Send + Sync>>,
    pub service: &'static str,
    pub implementation: Option<Arc<dyn Dispatch>>,
    pub method: Cow<'static, str>,
    pub payload: Value,
    pub path: ReturnPath,
    pub reply: oneshot::Sender<crate::Result<Value>>,
}

type Invoke = for<'a, 'c> fn(&'a Ctx<'c, Call>, &'a str, Value) -> ServiceFuture<'a, Result<Value>>;
#[derive(Clone)]
enum Import {
    Typed {
        contract: scopes::Address,
        present: fn(&Ctx<'_, Call>) -> Result<bool>,
        invoke: Invoke,
    },
    Routed(Arc<routing::Routed>),
    Incremental(Arc<incremental::Contract>),
    Group(Arc<incremental::Contract>),
}
impl Import {
    fn present(&self, ctx: &Ctx<'_, Call>) -> Result<bool> {
        match self {
            Self::Typed { present, .. } => present(ctx),
            Self::Incremental(contract) => contract.present(ctx),
            Self::Routed(route) => route.present(ctx),
            Self::Group(_) => Err("ordered group requires get_group".into()),
        }
    }

    async fn invoke(&self, ctx: &Ctx<'_, Call>, method: &str, payload: Value) -> Result<Value> {
        match self {
            Self::Typed { invoke, .. } => invoke(ctx, method, payload).await,
            Self::Incremental(contract) => contract.invoke(ctx, method, payload).await,
            Self::Routed(route) => {
                route
                    .invoke(ctx, routing::Request::Plain(method), payload)
                    .await
            }
            Self::Group(_) => Err("ordered group requires get_group".into()),
        }
    }
}
type PublishService = fn(
    &mut Ctx<'_, Setup>,
    Option<Arc<dyn LocalDispatch>>,
    Option<Check>,
) -> Result<Arc<dyn Update>>;
#[derive(Clone)]
enum Export {
    Typed {
        contract: scopes::Address,
        singleton: PublishService,
        replicas: fn(&mut Ctx<'_, Setup>, Arc<ReplicaImages>) -> StartResult,
    },
    Incremental(Arc<incremental::Contract>),
}
impl Export {
    fn singleton(
        &self,
        ctx: &mut Ctx<'_, Setup>,
        proxy: Option<Arc<Proxy>>,
        check: Option<Check>,
    ) -> Result<Arc<dyn Update>> {
        match self {
            Self::Typed { singleton, .. } => {
                singleton(ctx, proxy.map(|p| p as Arc<dyn LocalDispatch>), check)
            }
            Self::Incremental(contract) => contract.provide(ctx, proxy, check),
        }
    }

    fn replicas(&self, ctx: &mut Ctx<'_, Setup>, images: Arc<ReplicaImages>) -> StartResult {
        match self {
            Self::Typed { replicas, .. } => replicas(ctx, images),
            Self::Incremental(contract) => contract.provide_replicas(ctx, images),
        }
    }
}
trait Update: Send + Sync {
    fn ready(&self) -> bool {
        self.state() == ProvisionState::Ready
    }
    fn state(&self) -> ProvisionState;
    fn edit(&self, change: Edit) -> ServiceFuture<'_, Result<bool>>;
    fn replacement_view(&self, control: &kernel::PluginControl) -> Result<ReplacementView>;
    fn replace(
        &self,
        proxy: Arc<Proxy>,
        base: Option<ReplacementBase>,
    ) -> ServiceFuture<'_, StartResult>;
}
impl<S: LocalService> Update for Provision<S>
where
    LocalProxy<S>: Into<Box<S::Api>>,
{
    fn state(&self) -> ProvisionState {
        self.state()
    }
    fn edit(&self, change: Edit) -> ServiceFuture<'_, Result<bool>> {
        Box::pin(async move {
            match change {
                Edit::Notify => self.notify().await,
                Edit::Unset => self.unset().await,
                Edit::Dispose => self.dispose().await,
            }
        })
    }
    fn replacement_view(&self, control: &kernel::PluginControl) -> Result<ReplacementView> {
        self.replacement_view(control)
    }
    fn replace(
        &self,
        proxy: Arc<Proxy>,
        base: Option<ReplacementBase>,
    ) -> ServiceFuture<'_, StartResult> {
        Box::pin(async move {
            self.set_prepared(LocalProxy::<S>::implementation(proxy), base)
                .await
        })
    }
}
#[derive(Clone)]
struct Binding {
    shape: Shape,
    declare: fn(Manifest, Kind) -> Manifest,
    export: Export,
    dependency: Import,
}
enum Kind {
    Provide,
    Inject,
    Optional,
    Group,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolution {
    Register,
    Replacement,
    Preview,
}

/// Product service and event catalog. Native bindings may be compiled into
/// the host or discovered from approved plugin declarations.
#[derive(Default)]
pub struct Contracts(
    BTreeMap<&'static str, Binding>,
    EventCatalog,
    Option<incremental::Catalog>,
    BTreeMap<&'static str, Arc<routing::Routed>>,
);
impl Contracts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage a local approval without changing the live catalog. The product
    /// serializes writers and publishes this snapshot only after installation.
    pub fn staged(&self) -> Self {
        Self(
            self.0.clone(),
            self.1.snapshot(),
            self.2.as_ref().map(incremental::Catalog::snapshot),
            self.3.clone(),
        )
    }
    /// Accept additional async service interfaces from product-approved
    /// dylib declarations. The artifact trust and ABI checks still apply.
    pub fn with_incremental_services(mut self) -> Self {
        self.2.get_or_insert_with(incremental::Catalog::default);
        self
    }

    pub fn add<S: LocalService>(&mut self) -> Result<&mut Self>
    where
        LocalProxy<S>: Into<Box<S::Api>>,
    {
        if self.0.contains_key(S::ID.name)
            || self.2.as_mut().is_some_and(|c| c.contains(S::ID.name))
        {
            return Err(format!("duplicate service contract {}", S::ID).into());
        }
        let shape = Shape {
            key: S::ID.name.into(),
            version: format!("{}.{}", S::ID.major, S::MINOR),
            methods: S::ARITIES.iter().map(|&(k, v)| (k.into(), v)).collect(),
            affinity: S::AFFINITY_METHODS.iter().map(|m| (*m).into()).collect(),
            signatures: S::SIGNATURES
                .iter()
                .map(|&(k, v)| (k.into(), v.into()))
                .collect(),
        };
        if shape.methods.is_empty()
            || shape.methods.len() != S::METHODS.len()
            || shape.signatures.len() != S::METHODS.len()
            || S::METHODS
                .iter()
                .any(|m| !shape.methods.contains_key(*m) || !shape.signatures.contains_key(*m))
            || !S::SYNC_METHODS.is_empty()
        {
            return Err("expected an async service with complete method metadata".into());
        }
        self.0.insert(
            S::ID.name,
            Binding {
                shape,
                declare: |m, kind| match kind {
                    Kind::Provide => m.provide::<S>(S::MINOR),
                    Kind::Inject => m.inject::<S>(S::MINOR),
                    Kind::Optional => m.uses_optional::<S>(S::MINOR),
                    Kind::Group => unreachable!("groups require a qualified key"),
                },
                export: Export::Typed {
                    contract: scopes::Address::of::<S>(),
                    singleton: |ctx, invoker, check| {
                        Ok(Arc::new(ctx.register_slot::<S>(
                            None,
                            invoker.map(|i| LocalProxy::<S>::implementation(i).into()),
                            check,
                        )?))
                    },
                    replicas: |ctx, images| {
                        ctx.provide_factory::<S>(None, move |index| {
                            Ok(LocalProxy::<S>::implementation(images.get(index)?).into())
                        })
                    },
                },
                dependency: Import::Typed {
                    contract: scopes::Address::of::<S>(),
                    present: |ctx| Ok(plugin_sdk::compat::Get::get::<S>(ctx)?.is_some()),
                    invoke: S::call_dependency,
                },
            },
        );
        Ok(self)
    }
    /// Approve a named async dependency backed by a host routing pool.
    /// The image declares it with inject_named or optional_named.
    pub fn add_routed<S: LocalService>(&mut self, pool: &'static str) -> Result<&mut Self> {
        self.register_route(routing::Routed::new::<S>(pool)?)
    }

    /// Route only the explicitly approved, named image contract. The same
    /// address identifies the service and both control dependencies.
    pub fn add_incremental_route(&mut self, pool: &'static str, shape: Shape) -> Result<&mut Self> {
        self.register_route(routing::Routed::incremental(pool, shape)?)
    }

    fn register_route(&mut self, slot: routing::Routed) -> Result<&mut Self> {
        if self.3.contains_key(slot.shape.key.as_str()) {
            return Err("duplicate routed dependency".into());
        }
        let name = incremental::intern(&[&slot.shape.key], Resolution::Register)?[0];
        self.3.insert(name, Arc::new(slot));
        Ok(self)
    }

    /// Read the generated metadata without opening the library. A slot is a
    /// product-approved plugin id, not an arbitrary name supplied by a peer.
    pub fn resolve(&self, id: &'static str, spec: Description) -> Result<Plugin> {
        self.resolve_with_discovery(id, spec, &[], Some(&[]))
    }

    /// None follows scope visibility. Some restricts discovery to the listed
    /// names and namespaces, including an empty list for no discovery.
    /// Explicit declarations (including named routes) retain priority.
    /// When compiled contracts are supplied, resolve again to change grants.
    pub fn resolve_with_discovery(
        &self,
        id: &'static str,
        spec: Description,
        compiled: &[Shape],
        grants: Option<&[String]>,
    ) -> Result<Plugin> {
        self.resolve_description(id, spec, compiled, grants, Resolution::Register)
    }

    /// Check a candidate against the current catalog and render its portable
    /// declarations without reserving process-wide service or topic names.
    pub fn preview(
        &self,
        id: &'static str,
        spec: Description,
        compiled: &[Shape],
        grants: Option<&[String]>,
        package: &str,
        version: &str,
    ) -> Result<Value> {
        let plugin = self.resolve_description(id, spec, compiled, grants, Resolution::Preview)?;
        let mut doc = plugin.plugin_json(package, version)?;
        events::preview_topics(&plugin.spec, &mut doc);
        Ok(doc)
    }

    /// Check a candidate for an existing slot without introducing contracts
    /// for a replacement which may change the slot's approved interface.
    pub fn validate_replacement(&self, id: &'static str, spec: Description) -> Result<()> {
        self.resolve_description(id, spec, &[], Some(&[]), Resolution::Replacement)
            .map(|_| ())
    }

    fn resolve_description(
        &self,
        id: &'static str,
        spec: Description,
        compiled: &[Shape],
        grants: Option<&[String]>,
        mode: Resolution,
    ) -> Result<Plugin> {
        let mut manifest = match grants {
            Some(patterns) => Manifest::new(id).allow_discovery(patterns)?,
            None => Manifest::new(id).allow_scoped_service_discovery::<IncrementalServiceService>(),
        };
        if id.is_empty() || id != spec.name {
            return Err(format!("expected service or event declarations for {id}").into());
        }
        let policy = ClientPolicy {
            grants: manifest.clone(),
            resident: self.2.as_ref().map(|_| self.0.keys().copied().collect()),
        };
        let selected = policy.select(&spec, compiled, false)?;
        let compiled_discovery: Option<Arc<[Shape]>> =
            (!compiled.is_empty()).then(|| selected.into_iter().cloned().collect());
        let lookup = compiled_discovery.as_deref().unwrap_or_default();
        let mut imports = BTreeMap::new();
        let mut exports = Vec::new();
        let mut keys = BTreeSet::new();
        let mut replicated = false;
        if let Some(declaration) = spec.scheduling {
            let json = serde_json::to_value(declaration)?;
            let policy = plugin_sdk::policy::plugin(Some(&json))?;
            if matches!(
                policy.execution,
                plugin_sdk::Execution::Cpu | plugin_sdk::Execution::Blocking
            ) {
                return Err(plugin_sdk::ScheduleError::Unsupported.into());
            }
            replicated = policy.replication != plugin_sdk::Replication::Singleton;
            if replicated && spec.provide.is_empty() {
                return Err("replication requires a provided service".into());
            }
            manifest = manifest.scheduling(policy);
        }
        let groups = spec.groups.iter().collect::<BTreeSet<_>>();
        if groups.len() != spec.groups.len()
            || groups
                .iter()
                .any(|key| !key.contains('#') || !spec.inject.iter().any(|s| &s.key == *key))
        {
            return Err("invalid or duplicate service group".into());
        }
        let mut additions = Vec::new();
        let mut routing_pools = BTreeSet::new();
        if spec.optional.iter().any(|s| {
            spec.inject
                .iter()
                .any(|t| s.key.split('#').next() == t.key.split('#').next())
        }) {
            return Err("0.2 cannot mix required and optional imports of one key".into());
        }
        for (s, kind) in spec
            .provide
            .iter()
            .map(|s| (s, Kind::Provide))
            .chain(spec.inject.iter().map(|s| {
                (
                    s,
                    if groups.contains(&s.key) {
                        Kind::Group
                    } else {
                        Kind::Inject
                    },
                )
            }))
            .chain(spec.optional.iter().map(|s| (s, Kind::Optional)))
            .chain(lookup.iter().map(|s| (s, Kind::Optional)))
        {
            if !keys.insert(s.key.as_str()) {
                return Err(format!("duplicate service contract {}", s.key).into());
            }
            if let Some((&name, route)) = self.3.get_key_value(s.key.as_str()) {
                if &route.shape != s || !matches!(kind, Kind::Inject | Kind::Optional) {
                    return Err(format!("incompatible routed import {name}").into());
                }
                manifest = route.declare(
                    manifest,
                    matches!(kind, Kind::Inject),
                    routing_pools.insert(route.pool),
                );
                imports.insert(name, Import::Routed(route.clone()));
                continue;
            }
            let Some((&name, b)) = self.0.get_key_value(s.key.as_str()) else {
                if let Some((base, _)) = s.key.split_once('#')
                    && let Some(binding) = self.0.get(base)
                    && !incremental::compatible(&binding.shape, s)
                {
                    return Err(format!("incompatible service contract {base}").into());
                }
                if self.2.is_none() {
                    return Err(format!("unapproved contract {}", s.key).into());
                }
                additions.push((s, kind));
                continue;
            };
            if &b.shape != s {
                return Err(format!("incompatible service contract {name}").into());
            }
            match kind {
                Kind::Group => {
                    return Err("service group requires a qualified incremental binding".into());
                }
                Kind::Provide => exports.push(b.export.clone()),
                Kind::Inject | Kind::Optional => {
                    imports.insert(name, b.dependency.clone());
                }
            }
            manifest = (b.declare)(manifest, kind);
        }
        let (mut manifest, events, resolved) = self.1.resolve(manifest, &spec, mode, || {
            if additions.is_empty() {
                return Ok(Vec::new());
            }
            let shapes = additions
                .iter()
                .map(|(shape, _)| *shape)
                .collect::<Vec<_>>();
            self.2
                .as_ref()
                .expect("incremental services enabled")
                .resolve(&shapes, mode)
        })?;
        let mut portable = manifest.clone();
        if mode == Resolution::Preview {
            self.1.preview_listeners(&spec, &mut manifest);
            // All incremental exports use the same async adapter. Include it
            // only for scheduling inference, never in the portable document.
            if additions
                .iter()
                .any(|(_, kind)| matches!(kind, Kind::Provide))
            {
                manifest = manifest.provide::<IncrementalServiceService>(0);
            }
        } else {
            for (contract, (_, kind)) in resolved.into_iter().zip(additions) {
                manifest = contract.declare(manifest, kind, &mut imports, &mut exports);
            }
        }
        // Late-bound exports are rendered separately in plugin.json. Infer
        // the policy only after they have joined the real host manifest.
        if let Some(policy) = manifest.scheduling_declaration() {
            portable = portable.scheduling(policy);
        }
        Ok(Plugin {
            issuer: None,
            manifest,
            portable,
            replicated,
            events,
            spec,
            compiled_discovery,
            policy,
            imports: Arc::new(imports),
            exports,
        })
    }
}

// A deployment can select a fresh artifact without another catalog lookup.
// Freeze the original grant and resident names, before adding implicit imports.
// Reuse the same projection when checking the exact bytes about to be loaded.
struct ClientPolicy {
    grants: Manifest,
    resident: Option<BTreeSet<&'static str>>,
}
impl ClientPolicy {
    fn incremental(&self, key: &str) -> bool {
        self.resident
            .as_ref()
            .is_some_and(|names| !names.contains(key))
    }

    fn select<'a>(
        &self,
        spec: &Description,
        compiled: &'a [Shape],
        name_grants_only: bool,
    ) -> Result<Vec<&'a Shape>> {
        if compiled.is_empty() {
            return Ok(Vec::new());
        }
        // A client routes by key after assembly. An explicit binding reserves
        // its entire family, including named routes, but cannot make a second
        // client type with the same key compatible. Check even closed profiles.
        let declared: BTreeMap<_, _> = spec
            .provide
            .iter()
            .chain(&spec.inject)
            .chain(&spec.optional)
            .map(|s| (incremental::base(&s.key), s))
            .collect();
        let mut selected = BTreeMap::new();
        for shape in compiled {
            let key = shape.key.as_str();
            if let Some(binding) = declared.get(incremental::base(key)) {
                if !incremental::compatible(binding, shape) {
                    let reason = if binding.version != shape.version {
                        format!(
                            "expected version {}, found {}",
                            binding.version, shape.version
                        )
                    } else if binding.methods != shape.methods {
                        "method names or arities differ".into()
                    } else {
                        "method signatures differ".into()
                    };
                    // Keep the existing admission error prefix for operators
                    // and clients even when the ELF check catches it first.
                    let kind = if self.incremental(incremental::base(key)) {
                        "incremental service"
                    } else {
                        "service"
                    };
                    return Err(format!(
                        "incompatible {kind} contract {} (compiled contract mismatch: {reason})",
                        binding.key
                    )
                    .into());
                }
                continue;
            }
            if name_grants_only
                || !self.incremental(key)
                || key.contains('#')
                || !self
                    .grants
                    .discovery_granted::<IncrementalServiceService>(key)
            {
                continue;
            }
            if selected
                .insert(key, shape)
                .is_some_and(|prior| prior != shape)
            {
                return Err(format!("ambiguous service contract {key}").into());
            }
        }
        Ok(selected.into_values().collect())
    }
}

type Imports = BTreeMap<&'static str, Import>;
/// One reusable factory. A fresh target can point it at a new approved
/// Artifact, including a version built after the host started.
pub struct Plugin {
    issuer: Option<Arc<routing::Issuer>>,
    manifest: Manifest,
    portable: Manifest,
    replicated: bool,
    events: Arc<Grants>,
    spec: Description,
    // Some(empty) is a resolved policy too. Widening it could admit a
    // compiled client whose shape was never checked against the catalog.
    compiled_discovery: Option<Arc<[Shape]>>,
    policy: ClientPolicy,
    imports: Arc<Imports>,
    exports: Vec<Export>,
}
impl Plugin {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    pub fn plugin_json(&self, package: &str, version: &str) -> Result<Value> {
        let mut doc = plugin_sdk::plugin_json(&self.portable, package, version)?;
        let providers: Vec<_> = self
            .spec
            .provide
            .iter()
            .filter(|s| self.policy.incremental(&s.key))
            .map(|s| incremental::portable(s, "version"))
            .collect();
        if !providers.is_empty() {
            let mut keys = match doc["provide"].take() {
                Value::String(key) => vec![Value::String(key)],
                Value::Array(keys) => keys,
                _ => Vec::new(),
            };
            for item in &providers {
                if !keys.contains(&item["key"]) {
                    keys.push(item["key"].clone());
                }
            }
            doc["provide"] = if keys.len() == 1 {
                keys.remove(0)
            } else {
                Value::Array(keys)
            };
            append_entries(&mut doc["contracts"]["provide"], providers);
        }

        let mut dependencies = Vec::new();
        let mut required_keys = Vec::new();
        for (shape, required) in self
            .spec
            .inject
            .iter()
            .map(|s| (s, true))
            .chain(self.spec.optional.iter().map(|s| (s, false)))
        {
            if self.policy.incremental(&shape.key) {
                let mut entry = incremental::portable(shape, "minVersion");
                if required
                    && !required_keys.contains(&entry["key"])
                    && !doc["inject"]
                        .as_array()
                        .is_some_and(|keys| keys.contains(&entry["key"]))
                {
                    required_keys.push(entry["key"].clone());
                }
                entry["multiple"] = Value::Bool(self.spec.groups.contains(&shape.key));
                dependencies.push(entry);
            }
        }
        if !required_keys.is_empty() {
            append_entries(&mut doc["inject"], required_keys);
        }
        if !dependencies.is_empty() {
            append_entries(&mut doc["contracts"]["inject"], dependencies);
        }
        Ok(doc)
    }
    // Both entry points pass the complete manifest from resolve_description
    // to plugin_sdk::host::register_with[_async]. Catalog::register reserves
    // names before the loader opens an image and chooses its callback mode.
    pub fn register(self, target: &mut impl PluginRegistry, host: &Host) -> Result<Registered> {
        let (manifest, factory) = self.factory(host);
        let f = factory.clone();
        host::register_with::<Arc<Slot>>(target, manifest, move |ctx, slot| {
            let mut state = f.activation(ctx, slot)?;
            let proxy = match state.prepared.take() {
                Some(prepared) => prepared.adopt(ctx)?,
                None => f.open(&state.image, ctx.plugin_instance(), 0)?,
            };
            f.attach(ctx, &mut state, proxy)
        })?;
        Ok(Registered(factory))
    }
    /// Use with set_target_async. The host awaits a prepared table without
    /// blocking the caller's executor or publishing half-initialized exports.
    pub fn register_async(
        self,
        target: &mut impl PluginRegistry,
        host: &Host,
    ) -> Result<Registered> {
        let (manifest, factory) = self.factory(host);
        let f = factory.clone();
        host::register_with_async::<Arc<Slot>>(target, manifest, move |mut ctx, slot| {
            let f = f.clone();
            Box::pin(async move {
                let mut state = f.activation(&ctx, slot)?;
                let proxy = match state.prepared.take() {
                    Some(prepared) => prepared.adopt(&ctx)?,
                    None => {
                        let (port, server) =
                            startup::Bootstrap::build(ctx.startup_view(), &f.imports)?;
                        startup::Bootstrap::drive(
                            server,
                            f.open_async(&state.image, ctx.plugin_instance(), port),
                        )
                        .await?
                    }
                };
                f.attach(&mut ctx, &mut state, proxy)
            })
        })?;
        Ok(Registered(factory))
    }
    fn factory(self, host: &Host) -> (Manifest, Arc<Factory>) {
        let Self {
            manifest,
            replicated,
            events,
            spec,
            compiled_discovery,
            policy,
            imports,
            exports,
            portable: _,
            issuer,
        } = self;
        let id = manifest.id;
        let addresses = Arc::new(scopes::Addresses::new(&imports, &exports));
        let factory = Arc::new(Factory {
            issuer,
            loader: host.clone(),
            id,
            replicated,
            spec: Arc::new(spec),
            discovered: compiled_discovery.unwrap_or_default(),
            policy,
            addresses,
            events,
            imports,
            exports,
        });
        (manifest, factory)
    }
}
fn append_entries(field: &mut Value, mut items: Vec<Value>) {
    if let Some(entries) = field.as_array_mut() {
        entries.append(&mut items);
    } else {
        *field = Value::Array(items);
    }
}

pub(super) struct Factory {
    issuer: Option<Arc<routing::Issuer>>,
    loader: Host,
    policy: ClientPolicy,
    id: &'static str,
    replicated: bool,
    pub(super) spec: Arc<Description>,
    discovered: Arc<[Shape]>,
    addresses: Arc<scopes::Addresses>,
    events: Arc<Grants>,
    imports: Arc<Imports>,
    exports: Vec<Export>,
}
impl Factory {
    fn activation<'a>(
        self: &Arc<Self>,
        ctx: &Ctx<'_, Setup>,
        slot: &'a Slot,
    ) -> Result<tokio::sync::MutexGuard<'a, SlotState>> {
        if slot.scope != ctx.scope() || !Arc::ptr_eq(&slot.factory, self) {
            return Err("plugin selection belongs to a different scope or registration".into());
        }
        Ok(slot
            .state
            .try_lock()
            .map_err(|_| "another plugin update is active")?)
    }
    fn attach(
        self: &Arc<Self>,
        ctx: &mut Ctx<'_, Setup>,
        state: &mut SlotState,
        proxy: Arc<Proxy>,
    ) -> StartResult {
        if self.replicated {
            let images = Arc::new(ReplicaImages {
                origin: ctx.plugin_instance().clone(),
                factory: self.clone(),
                artifact: state.image.clone(),
                active: Mutex::new(BTreeMap::from([(0, Arc::downgrade(&proxy))])),
            });
            // The plugin lifecycle owns declarative listeners once.
            // Slot zero is never removed by a resize.
            let primary = proxy;
            primary.attach(ctx)?;
            ctx.defer(move |_| {
                drop(primary);
                Ok(())
            });
            for export in &self.exports {
                export.replicas(ctx, images.clone())?;
            }
            return Ok(());
        }
        let export_scopes = proxy.attach(ctx)?;
        let mut offers = {
            let routes = proxy.routes.upgrade().ok_or("retired service table")?;
            std::mem::take(&mut *routes.offers.lock().expect("offers"))
        };
        let handles = !offers.is_empty();
        let mut grants = Vec::new();
        for export in &self.exports {
            let keys = proxy.export_keys(ctx, export, &export_scopes)?;
            grants.push(provision::publish(
                export,
                &mut ctx.isolate_keys(&keys),
                &proxy,
                offers.remove(export.name()),
            )?);
        }
        state.grants.retain(|(g, _, _)| g.strong_count() != 0);
        state.grants.extend(grants.iter().map(|g| {
            (
                Arc::downgrade(g),
                Arc::downgrade(&proxy.scope),
                host::activation_control(ctx),
            )
        }));
        // Only the kernel's generation owns the proxy. A control handle
        // cannot keep an old image alive or update it after withdrawal.
        // A listener-only plugin (even after once fires) lives until its
        // activation ends. Service-only hot swaps are pinned by the grant.
        let pinned = (handles || self.spec.listens() || self.exports.is_empty()).then_some(proxy);
        ctx.defer(move |_| {
            drop(grants);
            drop(pinned);
            Ok(())
        });
        Ok(())
    }
    pub(super) fn checked_clients(
        &self,
        image: &crate::image::Image,
        name_grants_only: bool,
    ) -> crate::Result<Arc<[Shape]>> {
        self.validate_clients(&image.contracts()?, name_grants_only)
            .map_err(|e| e.to_string())?;
        Ok(self.discovered.clone())
    }
    fn validate_clients(&self, compiled: &[Shape], name_grants_only: bool) -> Result<()> {
        let selected = self.policy.select(&self.spec, compiled, name_grants_only)?;
        if !selected.into_iter().eq(self.discovered.iter()) {
            return Err(format!(
                "compiled service bindings changed for {}: remove the plugin before reloading it",
                self.id
            )
            .into());
        }
        Ok(())
    }

    fn origin<'a>(&'a self, ctx: &'a kernel::Context, index: usize) -> crate::host::Origin<'a> {
        crate::host::Origin {
            ctx,
            index,
            factory: self,
        }
    }
    // Initial activation and each ReplicaImages::get share this service entry.
    fn open(&self, image: &Artifact, origin: &kernel::Context, index: usize) -> Result<Arc<Proxy>> {
        let (instance, declared) =
            self.loader
                .load_image(self.id, image, Some(self.origin(origin, index)))?;
        self.validate(image, instance, declared)
    }
    // Async activation and Deployment::replace_or_select both enter here.
    async fn open_async(
        &self,
        image: &Artifact,
        origin: &kernel::Context,
        startup: startup::Path,
    ) -> Result<Arc<Proxy>> {
        let (instance, declared) = self
            .loader
            .load_image_async(self.id, image, self.origin(origin, 0), startup)
            .await?;
        self.validate(image, instance, declared)
    }
    fn validate(
        &self,
        image: &Artifact,
        instance: Arc<Instance>,
        declared: crate::owner::Declared,
    ) -> Result<Arc<Proxy>> {
        if declared.hooks
            || declared.jobs
            || declared.services.as_ref() != Some(self.spec.as_ref())
            || declared.routes.is_none()
        {
            let reason = format!("loaded image does not match registered plugin {}", self.id);
            return Err(instance.reject(reason).into());
        }
        let routes = declared.routes.expect("checked service table");
        let weak = Arc::downgrade(&instance);
        routes
            .upgrade()
            .ok_or("retired during startup")?
            .status
            .on_rollback(move || {
                if let Some(image) = weak.upgrade() {
                    image.wake_rollback();
                }
            });
        Ok(Arc::new(Proxy {
            implementation: None,
            scope: Arc::new(scopes::Layout::new(self, &image.input.config)),
            instance,
            events: self.events.clone(),
            routes,
            imports: self.imports.clone(),
        }))
    }
}
// Exports of the same slot share one plugin instance, including its state.
// Each activation has an independent table capturing its approved artifact.
struct ReplicaImages {
    origin: kernel::Context,
    factory: Arc<Factory>,
    artifact: Artifact,
    active: Mutex<BTreeMap<usize, Weak<Proxy>>>,
}
impl ReplicaImages {
    fn get(&self, index: usize) -> Result<Arc<Proxy>> {
        let mut active = self.active.lock().unwrap();
        if let Some(proxy) = active.get(&index).and_then(Weak::upgrade) {
            return Ok(proxy);
        }
        let proxy = self.factory.open(&self.artifact, &self.origin, index)?;
        active.insert(index, Arc::downgrade(&proxy));
        Ok(proxy)
    }
}
#[derive(Clone)]
pub struct Registered(Arc<Factory>);
struct Slot {
    scope: String,
    factory: Arc<Factory>,
    state: tokio::sync::Mutex<SlotState>,
}
struct PreparedImage {
    proxy: Arc<Proxy>,
    base: Option<ReplacementBase>,
}
impl PreparedImage {
    fn adopt(self, ctx: &Ctx<'_, Setup>) -> Result<Arc<Proxy>> {
        if self
            .base
            .is_some_and(|base| !base.can_attach(ctx.plugin_instance()))
        {
            return Err("stale dependency snapshot during image activation".into());
        }
        Ok(self.proxy)
    }
}
struct SlotState {
    image: Artifact,
    // A simple-service replacement can discover new local registrations
    // only after apply. Keep that activation for the first target commit.
    prepared: Option<PreparedImage>,
    grants: Vec<(
        Weak<dyn Update>,
        Weak<scopes::Layout>,
        kernel::PluginControl,
    )>,
}
/// The host either committed a service edit, or must publish a complete
/// target with this deployment. Dropping an unpublished target rolls it back.
#[must_use]
pub enum Replacement {
    Applied(bool),
    Target(Deployment),
}
/// One stable selection in a single scope. Keep it in the product target.
/// A change of the underlying service value does not withdraw its provider.
pub struct Deployment {
    slot: Arc<Slot>,
    selection: ComponentSelection<'static>,
}
impl Registered {
    /// Verify a replacement under the original grants and declaration without
    /// reserving permanent names for clients that cannot join the live slot.
    pub fn validate_clients(&self, compiled: &[Shape]) -> Result<()> {
        self.0.validate_clients(compiled, false)
    }

    /// Listeners and service exports must become visible in one kernel commit.
    pub fn requires_target(&self) -> bool {
        // Required imports are activation edges. Optional callbacks alone
        // must not cascade a provider upgrade into a restart of its callers.
        self.0.replicated
            || self.0.spec.listens()
            || self.0.exports.len() != 1
            || !self.0.spec.inject.is_empty()
    }
    pub fn select(&self, scope: &str, image: Artifact) -> Deployment {
        self.selection(scope, image, None)
    }
    fn selection(
        &self,
        scope: &str,
        image: Artifact,
        prepared: Option<PreparedImage>,
    ) -> Deployment {
        let slot = self.slot(scope, image, prepared);
        Deployment {
            selection: ComponentSelection::configured(self.0.id, slot.clone()),
            slot,
        }
    }
    /// Pass an already approved, scope-bound image to a configured product
    /// factory or a bridge's allow_configured decoder.
    pub fn configuration(
        &self,
        scope: &str,
        image: Artifact,
    ) -> impl Clone + Send + Sync + 'static + use<> {
        self.slot(scope, image, None)
    }
    fn slot(&self, scope: &str, image: Artifact, prepared: Option<PreparedImage>) -> Arc<Slot> {
        Arc::new(Slot {
            scope: scope.into(),
            factory: self.0.clone(),
            state: tokio::sync::Mutex::new(SlotState {
                image,
                prepared,
                grants: vec![],
            }),
        })
    }
}
impl Deployment {
    pub fn selection(&self) -> ComponentSelection<'static> {
        self.selection.clone()
    }
    /// Commit an implementation-only change using the kernel's existing
    /// service edit transaction. Existing invocations keep their snapshot.
    /// For multiple exports or topology changes submit a new full target.
    pub async fn replace(&self, image: Artifact) -> Result<bool> {
        match self.replace_or_select(image).await? {
            Replacement::Applied(changed) => Ok(changed),
            Replacement::Target(_) => Err(NeedsTarget.into()),
        }
    }
    /// Prefer this entry when the host supports whole-target replacement.
    /// If a candidate adds local children, effects or private bindings, its
    /// setup is consumed once by the returned target, never run twice.
    /// A `ReconcileError::Descendant` or `ReconcileError::Reclamation`
    /// with `published: true` follows the service commit. The deployment
    /// retains the new image in either case. Inspect before retrying.
    pub async fn replace_or_select(&self, image: Artifact) -> Result<Replacement> {
        // Neither the edit below nor a target built with this slot's factory
        // registers a new manifest. Both keep the enrolled discovery policy.
        let mut state = self
            .slot
            .state
            .try_lock()
            .map_err(|_| "another plugin update is active")?;
        let f = &self.slot.factory;
        let registered = Registered(f.clone());
        let target = |image, prepared| {
            Replacement::Target(registered.selection(&self.slot.scope, image, prepared))
        };
        if registered.requires_target() {
            return Ok(target(image, None));
        }
        let mut ready = state
            .grants
            .iter()
            .enumerate()
            .filter_map(|(index, (g, layout, _))| {
                let grant = g.upgrade()?;
                grant.ready().then(|| (index, grant, layout.upgrade()))
            });
        let Some((index, grant, layout)) = ready.next() else {
            return Ok(target(image, None));
        };
        if ready.next().is_some() {
            return Err("ambiguous service binding".into());
        }
        if state.image == image {
            return Ok(Replacement::Applied(false));
        }
        let layout = layout.ok_or("inactive service generation")?;
        let Ok(guard) = layout.begin_replacement() else {
            return Ok(target(image, None));
        };
        let control = &state.grants[index].2;
        let origin = control.origin();
        let (candidate, base) = if f.imports.is_empty() {
            (f.open_async(&image, origin, None).await?, None)
        } else {
            // Lend only declared optional imports for the duration of apply.
            // Release the pin before publication and reject a stale base.
            let view = grant.replacement_view(control)?;
            let (port, server) =
                startup::Bootstrap::build(Ctx::from_invocation(view.imports()), &f.imports)?;
            let candidate =
                startup::Bootstrap::drive(server, f.open_async(&image, origin, port)).await?;
            (candidate, Some(view.finish()))
        };
        if candidate
            .routes
            .upgrade()
            .ok_or("retired service")?
            .requires_target()
        {
            let candidate = PreparedImage {
                proxy: candidate,
                base,
            };
            return Ok(target(image, Some(candidate)));
        }
        let next = Arc::downgrade(&candidate.scope);
        let result = grant
            .replace(candidate.singleton(f.exports[0].name())?, base)
            .await;
        // ServiceEdit publishes the parent before driving descendants and
        // reclaiming old views. Keep the slot in sync even on a late error.
        if result.is_ok()
            || matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(|e| e.downcast_ref::<kernel::ReconcileError>()),
                Some(
                    kernel::ReconcileError::Descendant { .. }
                        | kernel::ReconcileError::Reclamation {
                            published: true,
                            ..
                        }
                )
            )
        {
            guard.commit();
            state.grants[index].1 = next;
            state.image = image;
        }
        result.map(|()| Replacement::Applied(true))
    }
}
#[derive(Clone)]
struct Proxy {
    // Any image destructor here must run before releasing the instance.
    implementation: Option<Arc<dyn Dispatch>>,
    routes: Weak<plugin_abi::services::Routes>,
    scope: Arc<scopes::Layout>,
    events: Arc<Grants>,
    instance: Arc<Instance>,
    imports: Arc<Imports>,
}
impl LocalDispatch for Proxy {
    fn invoke<'a>(
        &'a self,
        ctx: &'a Ctx<'_, Call>,
        service: &'static str,
        method: &'static str,
        payload: Value,
    ) -> ServiceFuture<'a, Result<Value>> {
        self.invoke_request(ctx, service, move |_| Ok(Cow::Borrowed(method)), payload)
    }
}
impl Proxy {
    fn group(&self, key: &str) -> Result<&incremental::Contract> {
        match self.imports.get(key) {
            Some(Import::Group(contract)) => Ok(contract),
            _ => Err(format!("undeclared group {key}").into()),
        }
    }
    async fn import_request(
        imports: &Imports,
        issuer: Option<&routing::Issuer>,
        ctx: &Ctx<'_, Call>,
        key: &str,
        operation: Operation<&str>,
        payload: Value,
        options: plugin_abi::view::Options,
    ) -> Result<Value> {
        let derived = request::derive(ctx, options, issuer)?;
        let ctx = derived.as_ref().unwrap_or(ctx);
        match operation {
            Operation::Member(method, index) => {
                match imports.get(key) {
                    Some(Import::Group(contract)) => contract,
                    _ => return Err(format!("undeclared group {key}").into()),
                }
                .invoke_member(ctx, index, method, payload)
                .await
            }
            Operation::Typed(method) => {
                let dependency = imports
                    .get(key)
                    .ok_or_else(|| format!("plugin did not declare {key}"))?;
                dependency.invoke(ctx, method, payload).await
            }
            Operation::Routed(method, selector) => {
                let Some(Import::Routed(route)) = imports.get(key) else {
                    return Err("undeclared routed dependency".into());
                };
                route
                    .invoke(ctx, routing::Request::Call(method, selector), payload)
                    .await
            }
            Operation::Route(query) => {
                use plugin_abi::routing::Query;
                let route = if matches!(query, Query::Instances | Query::Watch) {
                    imports.values().find_map(|entry| match entry {
                        Import::Routed(route) if route.pool == key => Some(route),
                        _ => None,
                    })
                } else {
                    match imports.get(key) {
                        Some(Import::Routed(route)) => Some(route),
                        _ => None,
                    }
                }
                .ok_or("undeclared routed dependency")?;
                route
                    .invoke(ctx, routing::Request::Query(query), payload)
                    .await
            }
            // An owner-thread snapshot is for lookup only. Resolve again
            // on the admitted caller's SDK view for each nested operation.
            Operation::Describe => {
                let client = ctx.get(key)?.ok_or("service unavailable")?;
                client.describe().await
            }
            Operation::Call(method) => {
                let client = ctx.get(key)?.ok_or("service unavailable")?;
                client.call(method, payload).await
            }
        }
    }

    fn invoke_request<'a, 'c: 'a>(
        &'a self,
        ctx: impl Borrow<Ctx<'c, Call>> + Send + Sync + 'a,
        service: &'static str,
        method: impl FnOnce(&Value) -> Result<Cow<'static, str>> + Send + 'a,
        payload: Value,
    ) -> ServiceFuture<'a, Result<Value>> {
        // Capture the view in its final frame instead of retaining both a
        // context and a frame borrowing that context across suspension.
        // Frame construction is inert. Only the first poll enters the image.
        // Private overrides run inline: they may be called from the
        // same owner's current operation. A new public value inherits
        // the original scheduling path, including after ctx.set().
        if let Some(implementation) = &self.implementation
            && (self.scope.direct() || self.imports.contains_key(service))
        {
            let frame = events::Frame::new(self, ctx);
            return Box::pin(async move {
                let method = method(&payload)?;
                let _flight = frame.owner.instance.enter_image(false)?;
                Ok(plugin_abi::services::Routes::invoke_local(
                    implementation.as_ref(),
                    &frame,
                    &method,
                    payload,
                )
                .await?)
            });
        }
        if self.scope.direct() {
            let frame = events::Frame::new(self, ctx);
            return Box::pin(async move {
                let method = method(&payload)?;
                let _flight = frame.owner.instance.enter_image(false)?;
                let routes = frame.owner.routes.upgrade().ok_or("retired plugin image")?;
                Ok(routes.invoke(&frame, service, &method, payload).await?)
            });
        }
        // Keep owner-thread state out of every directly dispatched future.
        Box::pin(async move {
            let method = method(&payload)?;
            let ctx = ctx.borrow();
            let mut bindings = Vec::with_capacity(self.imports.len());
            let mut groups = Vec::new();
            for (&id, dep) in &*self.imports {
                if let Import::Group(group) = dep {
                    groups.push(group.members(ctx)?);
                } else {
                    bindings.push((id.to_string(), dep.present(ctx)?));
                }
            }
            // Runtime child registration is also possible on a leaf plugin.
            // The admitted caller retains the real ctx while polling a mount.
            let mut host_lookups = Vec::new();
            let (tx, nested, discovered) = if self.needs_port(service) {
                // KernelBuilder::allow_lookup can extend the caller after
                // registration. Snapshot the SDK's answer for string lookups
                // only. Describe and call still resolve on the real caller.
                for key in default_import_keys(ctx) {
                    if !self.imports.contains_key(key) {
                        let ready = ctx.get(key).map(|v| v.is_some()).map_err(|e| e.to_string());
                        host_lookups.push((key, ready));
                    }
                }
                let discovered = visible_service_keys(ctx)?;
                let (tx, rx) = mpsc::channel::<Invocation>(1);
                (Some(tx), Some((rx, discovered.clone())), discovered)
            } else {
                (None, None, Vec::new())
            };
            let (lease, control) = match tx.as_ref().and_then(|_| ctx.invocation_edits()) {
                Some((valid, edits)) => (Some(valid), Some(self.owner_control(edits))),
                None => (None, None),
            };
            let (reply, mut result) = oneshot::channel();
            let dispatch = self.instance.dispatch_async(Op::Service(Box::new(Delivery {
                binding_hold: ctx.binding_hold(),
                execution: ctx.hold_execution(),
                service,
                implementation: self.implementation.clone(),
                method,
                payload,
                path: ReturnPath {
                    bindings,
                    groups,
                    host_lookups,
                    discovered,
                    control,
                    tx,
                    info: plugin_abi::view::CallInfo {
                        issuer: self.scope.issuer.as_ref().map(|issuer| issuer.name.clone()),
                        ..request::info(ctx)
                    },
                    cancellation: None,
                },
                reply,
            })));
            let Some((nested, targets)) = nested else {
                dispatch.await?;
                return Ok(result.try_recv()??);
            };
            returns::drive(
                nested,
                || ctx.return_window(&targets),
                dispatch,
                |item| self.return_call(ctx, lease.as_ref(), item),
            )
            .await?;
            Ok(result.try_recv()??)
        })
    }
}
