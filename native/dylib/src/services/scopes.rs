//! Translate approved ABI descriptors into the same kernel registrations as
//! resident plugins. No image-owned type or borrowed plugin key is interned.
use super::*;
use kernel::{Import as Requirement, InvocationEdits, ScopeLabel, ServiceKey};
use plugin_abi::{
    scope::{
        Action, Batch, Child, CleanupStatus, Control, ScopeLabel as Label, Scopes, Token, Undo,
    },
    services::Routes,
};
use plugin_sdk::discovery::IncrementalServiceService as Dynamic;
use std::{
    any::Any,
    fmt,
    sync::atomic::{AtomicU8, Ordering},
};
type Guest<T> = plugin_abi::Result<T>;
type Keys = Vec<(ServiceKey, ScopeLabel)>;
type Present = fn(&InvocationEdits, &[(ServiceKey, ScopeLabel)]) -> Result<bool>;
type GuestToken = dyn Any + Send + Sync;
type SetupCtx<'a> = Ctx<'a, Setup>;
type CallCtx<'a> = Ctx<'a, Call>;

/// A fast implementation-only edit cannot replace a set of registrations.
#[derive(Debug)]
pub struct NeedsTarget;
impl fmt::Display for NeedsTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a complete target is required for this plugin update")
    }
}
impl std::error::Error for NeedsTarget {}

enum Edit<'a, 'c> {
    Borrowed(&'a CallCtx<'c>),
    Owner(&'a InvocationEdits, &'a [(ServiceKey, ScopeLabel)]),
}
impl Edit<'_, '_> {
    fn set<S: kernel::Service>(
        &self,
        name: Option<&'static str>,
        value: Box<S::Api>,
    ) -> StartResult {
        match self {
            Self::Borrowed(ctx) => match name {
                Some(name) => ctx.set_named::<S>(name, value),
                None => ctx.set::<S>(value),
            },
            Self::Owner(edits, keys) => edits.set::<S>(keys, name, value),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Address {
    requirement: Requirement,
    provide: fn(&mut SetupCtx<'_>, Arc<Proxy>) -> StartResult,
    set: fn(Edit<'_, '_>, Arc<Proxy>) -> StartResult,
    present: Present,
}

impl Address {
    pub(super) fn of<S: LocalService>() -> Self
    where
        LocalProxy<S>: Into<Box<S::Api>>,
    {
        Self {
            requirement: Requirement::of::<S>(S::MINOR),
            provide: |ctx, proxy| ctx.provide::<S>(LocalProxy::<S>::implementation(proxy)),
            set: |edit, proxy| edit.set::<S>(None, LocalProxy::<S>::implementation(proxy).into()),
            present: |edits, keys| edits.present::<S>(keys, None),
        }
    }
}

#[derive(Clone)]
enum Slot {
    Typed(Address),
    Incremental(Arc<incremental::Contract>),
}
impl Slot {
    fn requirement(&self) -> Requirement {
        match self {
            Self::Typed(addr) => addr.requirement,
            Self::Incremental(contract) => Requirement::named::<Dynamic>(contract.name(), 0),
        }
    }
    fn provide(&self, ctx: &mut SetupCtx<'_>, proxy: Arc<Proxy>) -> StartResult {
        match self {
            Self::Typed(addr) => (addr.provide)(ctx, proxy),
            Self::Incremental(contract) => {
                ctx.provide_named::<Dynamic>(contract.name(), contract.proxy(proxy))
            }
        }
    }
    fn replace(&self, edit: Edit<'_, '_>, proxy: Arc<Proxy>) -> StartResult {
        match self {
            Self::Typed(addr) => (addr.set)(edit, proxy),
            Self::Incremental(contract) => {
                edit.set::<Dynamic>(Some(contract.name()), contract.proxy(proxy).into())
            }
        }
    }
    fn present(&self, edits: &InvocationEdits, keys: &[(ServiceKey, ScopeLabel)]) -> Result<bool> {
        match self {
            Self::Typed(addr) => (addr.present)(edits, keys),
            Self::Incremental(contract) => edits.present::<Dynamic>(keys, Some(contract.name())),
        }
    }
}
impl Export {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Typed { contract, .. } => contract.requirement.id().name,
            Self::Incremental(contract) => contract.name(),
        }
    }
}

pub(super) struct Addresses {
    slots: BTreeMap<&'static str, Slot>,
    // Only declared routes, never the physical targets of a group.
    named: BTreeMap<&'static str, Vec<ServiceKey>>,
}
impl Addresses {
    pub(super) fn new(imports: &Imports, exports: &[Export]) -> Self {
        let mut slots = BTreeMap::new();
        let mut named: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (&name, import) in imports {
            if matches!(import, Import::Incremental(_) | Import::Group(_))
                && let Some((base, _)) = name.split_once('#')
            {
                named
                    .entry(base)
                    .or_default()
                    .push(Requirement::named::<Dynamic>(name, 0).key());
            }
            slots.insert(
                name,
                match import {
                    Import::Typed { contract, .. } => Slot::Typed(*contract),
                    Import::Incremental(c) => Slot::Incremental(c.clone()),
                    Import::Group(_) | Import::Routed(_) => continue,
                },
            );
        }
        for export in exports {
            slots.insert(
                export.name(),
                match export {
                    Export::Typed { contract, .. } => Slot::Typed(*contract),
                    Export::Incremental(c) => Slot::Incremental(c.clone()),
                },
            );
        }
        Self { slots, named }
    }
}

// Protect the boundary between a single-service edit and the first live
// registration. Either the registration wins or the edit starts, never both.
const SIMPLE: u8 = 0;
const LOCAL: u8 = 1;
const UPDATING: u8 = 2;

pub(super) struct Layout {
    pub(super) issuer: Option<Arc<routing::Issuer>>,
    spec: Arc<Description>,
    discovered: Arc<[Shape]>,
    config: String,
    addresses: Arc<Addresses>,
    labels: Mutex<BTreeMap<Label, (ScopeLabel, usize)>>,
    lifecycle: AtomicU8,
    replicated: bool,
}
// Scope labels are retained by actual registrations. A request that creates
// and disposes a local child must not grow a process-lifetime dictionary.
struct Labels {
    layout: Arc<Layout>,
    ids: Vec<Label>,
}
impl Drop for Labels {
    fn drop(&mut self) {
        let mut map = self.layout.labels.lock().expect("scope labels");
        for id in &self.ids {
            let (_, refs) = map.get_mut(id).expect("registered label");
            *refs -= 1;
            if *refs == 0 {
                map.remove(id);
            }
        }
    }
}
pub(super) struct Change<'a>(Option<&'a AtomicU8>);
impl Change<'_> {
    pub(super) fn commit(mut self) {
        self.0.take();
    }
}
impl Drop for Change<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.0 {
            state.store(SIMPLE, Ordering::Release);
        }
    }
}
impl Layout {
    pub(super) fn direct(&self) -> bool {
        self.spec.direct_dispatch()
    }
    pub(super) fn new(factory: &Factory, config: &str) -> Self {
        Self {
            issuer: factory.issuer.clone(),
            spec: factory.spec.clone(),
            discovered: factory.discovered.clone(),
            config: config.to_owned(),
            addresses: factory.addresses.clone(),
            labels: Default::default(),
            lifecycle: AtomicU8::new(SIMPLE),
            replicated: factory.replicated,
        }
    }
    pub(super) fn begin_replacement(&self) -> Result<Change<'_>> {
        self.lifecycle
            .compare_exchange(SIMPLE, UPDATING, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| NeedsTarget)?;
        Ok(Change(Some(&self.lifecycle)))
    }
    fn own(&self) -> StartResult {
        match self
            .lifecycle
            .compare_exchange(SIMPLE, LOCAL, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) | Err(LOCAL) => Ok(()),
            _ => Err("plugin generation is being replaced".into()),
        }
    }
    fn imports(&self, shape: &Shape) -> bool {
        self.spec.inject.contains(shape)
            || self.spec.optional.contains(shape)
            || self.discovered.contains(shape)
    }
    fn import(&self, shape: &Shape) -> Result<&Slot> {
        if !self.imports(shape) {
            return Err(format!("undeclared or incompatible dependency {}", shape.key).into());
        }
        self.slot(&shape.key)
    }
    fn slot(&self, key: &str) -> Result<&Slot> {
        self.addresses
            .slots
            .get(key)
            .ok_or_else(|| format!("undeclared service {key}").into())
    }
    fn requirements(&self, child: &Child) -> Result<Vec<Requirement>> {
        child
            .required
            .iter()
            .map(|s| Ok(self.import(s)?.requirement()))
            .collect()
    }
    fn retain(self: &Arc<Self>, path: &Scopes) -> Option<Labels> {
        if path.is_empty() {
            return None;
        }
        let ids: Vec<_> = path.iter().map(|(_, id)| *id).collect();
        let mut map = self.labels.lock().expect("scope labels");
        for &id in &ids {
            map.entry(id).or_default().1 += 1;
        }
        Some(Labels {
            layout: self.clone(),
            ids,
        })
    }
    fn registered_keys(self: &Arc<Self>, ctx: &mut SetupCtx<'_>, path: &Scopes) -> Result<Keys> {
        if let Some(labels) = self.retain(path) {
            ctx.defer(move |_| {
                drop(labels);
                Ok(())
            });
        }
        self.keys(path)
    }
    pub(super) fn keys(&self, path: &[(Shape, Label)]) -> Result<Keys> {
        if path.is_empty() {
            return Ok(vec![]);
        }
        let labels = self.labels.lock().expect("scope labels");
        let mut keys = Vec::with_capacity(path.len());
        for (shape, id) in path {
            // A fresh read never creates persistent state or falls through.
            let label = labels.get(id).map(|v| v.0).unwrap_or_default();
            if let Some(named) = self.addresses.named.get(shape.key.as_str()) {
                // The catalog has checked that every alias has one shape.
                // Isolation can narrow named imports without a default grant.
                if !self
                    .spec
                    .inject
                    .iter()
                    .chain(&self.spec.optional)
                    .any(|s| incremental::compatible(s, shape))
                {
                    return Err(format!("incompatible isolation contract {}", shape.key).into());
                }
                keys.extend(named.iter().map(|&key| (key, label)));
                if !self.imports(shape) {
                    continue;
                }
            }
            keys.push((self.import(shape)?.requirement().key(), label));
        }
        Ok(keys)
    }
}

// Rust drops fields in order. In particular, neither an undo operation nor a
// local apply callback can survive the image that contains its destructor.
struct Cleanup {
    undo: Undo,
    image: Arc<Instance>,
}
impl Cleanup {
    fn run(self) -> StartResult {
        let _pin = self.image.enter_image(true)?;
        Ok(self.undo.run()?)
    }
}
struct LocalBody {
    child: Child,
    scopes: Scopes,
    _labels: Option<Labels>,
    owner: Proxy,
}
// Type erasure never makes guest data independent of its image. The raw
// value, the effective value and every callback are pinned until Drop.
pub(super) struct ConfigValue {
    pub(super) value: plugin_abi::config::Value,
    image: Arc<Instance>,
}
impl ConfigValue {
    pub(super) fn checked(&self, value: plugin_abi::config::Value) -> Guest<Self> {
        if self.value.as_ref().type_id() != value.as_ref().type_id() {
            return Err("wrong plugin config type".into());
        }
        Ok(Self {
            value,
            image: self.image.clone(),
        })
    }
}
impl LocalBody {
    fn config(self: &Arc<Self>) -> plugin_sdk::PluginConfig<ConfigValue> {
        let raw = &self.child.apply.config;
        let mut config = plugin_sdk::PluginConfig::new(ConfigValue {
            value: raw.initial.clone(),
            image: self.owner.instance.clone(),
        });
        if raw.resolve.is_some() {
            let owner = self.clone();
            config = config.resolve(move |input| {
                let _pin = owner.owner.instance.enter_image(true)?;
                let transform = owner
                    .child
                    .apply
                    .config
                    .resolve
                    .as_ref()
                    .expect("configured resolver");
                Ok(input.checked(transform(&input.value)?)?)
            });
        }
        if raw.update.is_some() {
            let owner = self.clone();
            config = config.on_update(move |old, new| {
                let _pin = owner.owner.instance.enter_image(true)?;
                let decide = owner
                    .child
                    .apply
                    .config
                    .update
                    .as_ref()
                    .expect("configured update");
                Ok(match decide(&old.value, &new.value)? {
                    plugin_abi::Update::Accept => plugin_sdk::Update::Accept,
                    plugin_abi::Update::Restart => plugin_sdk::Update::Restart,
                })
            });
        }
        if raw.commit.is_some() {
            let owner = self.clone();
            config = config.on_commit(move |raw| {
                let _pin = owner.owner.instance.enter_image(true)?;
                let save = owner
                    .child
                    .apply
                    .config
                    .commit
                    .as_ref()
                    .expect("configured commit");
                Ok(save(&raw.value)?)
            });
        }
        config
    }
    fn activate(&self, ctx: &mut SetupCtx<'_>, value: &ConfigValue) -> StartResult {
        let _pin = self.owner.instance.enter_image(true)?;
        let (port, _) = startup::Bootstrap::build(ctx.startup_view(), &self.owner.imports)?;
        let batch = self.child.start(
            &self.owner.scope.spec,
            &self.owner.scope.config,
            self.scopes.clone(),
            &value.value,
            port,
        )?;
        self.owner.apply_batch(ctx, batch)
    }
    fn activate_async<'a>(
        self: &Arc<Self>,
        mut ctx: SetupCtx<'a>,
        value: Arc<ConfigValue>,
    ) -> ServiceFuture<'a, StartResult> {
        let body = self.clone();
        Box::pin(async move {
            let _pin = body.owner.instance.enter_image(true)?;
            let batch = {
                let (port, server) =
                    startup::Bootstrap::build(ctx.startup_view(), &body.owner.imports)?;
                startup::Bootstrap::drive(
                    server,
                    body.child.start_async(
                        &body.owner.scope.spec,
                        &body.owner.scope.config,
                        body.scopes.clone(),
                        value.value.clone(),
                        port,
                    ),
                )
                .await?
            };
            body.owner.apply_batch(&mut ctx, batch)
        })
    }
}

impl Proxy {
    pub(super) fn needs_port(&self, service: &str) -> bool {
        if let Some(value) = &self.implementation {
            return value.needs_port();
        }
        self.routes
            .upgrade()
            .is_some_and(|routes| routes.needs_port(service))
    }
    pub(super) fn base(&self) -> Self {
        Self {
            implementation: None,
            routes: self.routes.clone(),
            scope: self.scope.clone(),
            events: self.events.clone(),
            imports: self.imports.clone(),
            instance: self.instance.clone(),
        }
    }
    pub(super) fn custom(&self, implementation: Box<dyn Dispatch>) -> Arc<Self> {
        Arc::new(Self {
            implementation: Some(Arc::from(implementation)),
            ..self.base()
        })
    }
    pub(super) fn singleton(&self, key: &str) -> Result<Arc<Self>> {
        let routes = self.routes.upgrade().ok_or("retired service table")?;
        Ok(self.custom(routes.take_singleton(key)?))
    }
    pub(super) fn attach(&self, ctx: &mut SetupCtx<'_>) -> Result<BTreeMap<String, Scopes>> {
        let routes = self.routes.upgrade().ok_or("retired service table")?;
        if routes.requires_target() {
            self.scope.own()?;
        }
        let batch = std::mem::take(&mut *routes.setup.lock().expect("pending setup"));
        if self.scope.replicated && !routes.export_scopes.is_empty() {
            return Err(
                "a replicated service cannot use an instance-specific private export".into(),
            );
        }
        self.apply_batch(ctx, batch)?;
        Ok(routes.export_scopes.clone())
    }
    pub(super) fn export_keys(
        &self,
        ctx: &mut SetupCtx<'_>,
        export: &Export,
        scopes: &BTreeMap<String, Scopes>,
    ) -> Result<Keys> {
        match scopes.get(export.name()) {
            Some(path) => self.scope.registered_keys(ctx, path),
            None => Ok(vec![]),
        }
    }
    fn apply_batch(&self, ctx: &mut SetupCtx<'_>, mut batch: Batch) -> StartResult {
        // Process in registration order. Pending undo actions stay in the
        // batch until they have been transferred to a kernel cleanup slot.
        while let Some((scopes, action)) = batch.0.pop_front() {
            let labels = self.scope.retain(&scopes);
            let keys = self.scope.keys(&scopes)?;
            let mut view = ctx.isolate_keys(&keys);
            match action {
                Action::Deferred(plan) => effects::defer(&mut view, plan, self),
                Action::Slot(slot) => super::child::attach(&view, &slot)?,
                Action::Tasks(slot) => slot.attach(super::task::Host(
                    view.task_scope()?,
                    Arc::downgrade(&self.instance),
                ))?,
                Action::Alarm(plan) => super::alarm::attach(&mut view, plan, &self.instance)?,
                Action::Group(plan, _) => effects::attach(&mut view, plan, self.instance.clone())?,
                Action::Listen(reg) => self.bind(&mut view, reg)?,
                Action::Effect(undo, disposer) => {
                    let cleanup = Cleanup {
                        undo,
                        image: self.instance.clone(),
                    };
                    let token = view.effect(|| Ok(move || cleanup.run()))?;
                    disposer.bind(Box::new(token))?;
                }
                Action::Private(shape, service) => {
                    if !scopes.iter().any(|(s, _)| *s == shape) {
                        return Err("missing private label".into());
                    }
                    self.scope
                        .import(&shape)?
                        .provide(&mut view, self.custom(service))?;
                }
                Action::Child(child) => {
                    if child.fiber.is_disposed() {
                        continue;
                    }
                    let fiber = child.fiber.clone();
                    let required = self.scope.requirements(&child)?;
                    let body = Arc::new(LocalBody {
                        child,
                        scopes,
                        _labels: labels,
                        owner: self.base(),
                    });
                    let config = body.config();
                    let handle = if body.child.is_async() {
                        view.configured_imports_async(required, config, move |ctx, value| {
                            body.activate_async(ctx, value)
                        })?
                    } else {
                        view.configured_imports(required, config, move |ctx, value| {
                            body.activate(ctx, value)
                        })?
                    };
                    fiber.bind(events::Local(handle))?;
                    continue;
                }
            }
            if let Some(labels) = labels {
                view.defer(move |_| {
                    drop(labels);
                    Ok(())
                });
            }
        }
        Ok(())
    }
    pub(super) async fn mount(
        &self,
        ctx: &CallCtx<'_>,
        scopes: Scopes,
        child: Child,
    ) -> StartResult {
        let required = self.scope.requirements(&child)?;
        self.scope.own()?;
        let fiber = child.fiber.clone();
        let labels = self.scope.retain(&scopes);
        let keys = self.scope.keys(&scopes)?;
        let body = Arc::new(LocalBody {
            child,
            scopes,
            _labels: labels,
            owner: self.base(),
        });
        let view = ctx.isolate_keys(&keys);
        let config = body.config();
        let handle = if body.child.is_async() {
            view.configured_imports_async(required, config, move |ctx, value| {
                body.activate_async(ctx, value)
            })
            .await?
        } else {
            view.configured_imports(required, config, move |ctx, value| {
                body.activate(ctx, value)
            })
            .await?
        };
        Ok(fiber.bind(events::Local(handle))?)
    }
    fn set_implementation(
        &self,
        edit: Edit<'_, '_>,
        shape: Shape,
        implementation: Box<dyn Dispatch>,
    ) -> StartResult {
        if self.scope.replicated {
            return Err("set requires a single service instance".into());
        }
        let slot = if self.scope.spec.provide.contains(&shape) {
            self.scope.slot(&shape.key)?
        } else {
            self.scope.import(&shape)?
        };
        // The kernel checks the exact instance, private label, branch and
        // admitted generation. A guest name alone never authorizes a write.
        slot.replace(edit, self.custom(implementation))
    }
    pub(super) fn owner_control(&self, edits: InvocationEdits) -> Box<dyn Control> {
        Box::new(Worker {
            edits,
            instance: Arc::downgrade(&self.instance),
            scope: self.scope.clone(),
            events: self.events.clone(),
            imports: self.imports.clone(),
            routes: self.routes.clone(),
        })
    }
}

// Owner callbacks do not hold a strong reference to their own worker.
// Otherwise cancellation could cause the last owner to join itself.
struct Worker {
    edits: InvocationEdits,
    instance: Weak<Instance>,
    scope: Arc<Layout>,
    routes: Weak<Routes>,
    events: Arc<Grants>,
    imports: Arc<Imports>,
}
impl Worker {
    fn instance(&self) -> Guest<Arc<Instance>> {
        self.instance
            .upgrade()
            .ok_or_else(|| "retired plugin image".into())
    }
}
fn token(value: &GuestToken) -> Guest<&plugin_sdk::EffectDisposer> {
    value
        .downcast_ref()
        .ok_or_else(|| "invalid cleanup handle".into())
}
fn err(e: impl fmt::Display) -> String {
    e.to_string()
}
impl Control for Worker {
    fn profile_config(&self) -> &str {
        &self.scope.config
    }
    fn tasks(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Guest<Box<dyn plugin_abi::task::Group + '_>> {
        Ok(Box::new(super::task::Host(
            self.edits.task_scope(deadline).map_err(err)?,
            self.instance.clone(),
        )))
    }
    fn reserve_group(&self, label: String) -> Guest<(plugin_abi::EffectGroup, Token)> {
        self.scope.own().map_err(err)?;
        let status = self.cleanup_status()?;
        let instance = self.instance()?;
        let group = self.edits.effect_group(label).map_err(err)?;
        Ok(effects::live(group, &status, &instance))
    }
    fn discard_group(&self, token: &GuestToken) {
        if let Some(group) = token.downcast_ref::<plugin_sdk::EffectGroup>() {
            self.edits.discard_empty_group(group);
        }
    }
    fn effects(&self) -> Vec<plugin_abi::EffectInfo> {
        // The edit handle rechecks the invocation lease and its branch when
        // it reacquires the worker's admitted view.
        self.edits
            .get_effects()
            .unwrap_or_default()
            .into_iter()
            .map(effects::describe)
            .collect()
    }
    fn registry(&self) -> Vec<plugin_abi::Fiber> {
        self.edits
            .registry()
            .unwrap_or_default()
            .into_iter()
            .map(effects::fiber)
            .collect()
    }
    fn fiber(&self) -> Option<plugin_abi::Fiber> {
        self.edits.fiber().ok().flatten().map(effects::fiber)
    }
    fn cleanup_status(&self) -> Guest<CleanupStatus> {
        Ok(self
            .routes
            .upgrade()
            .ok_or("retired plugin image")?
            .status
            .clone())
    }
    fn replace(&self, path: &Scopes, shape: Shape, implementation: Box<dyn Dispatch>) -> Guest<()> {
        let keys = self.scope.keys(path).map_err(err)?;
        let proxy = Proxy {
            implementation: None,
            instance: self.instance()?,
            scope: self.scope.clone(),
            events: self.events.clone(),
            imports: self.imports.clone(),
            routes: self.routes.clone(),
        };
        proxy
            .set_implementation(Edit::Owner(&self.edits, &keys), shape, implementation)
            .map_err(err)
    }
    fn effect(&self, undo: Undo) -> Guest<Token> {
        self.scope.own().map_err(err)?;
        let cleanup = Cleanup {
            undo,
            image: self.instance()?,
        };
        let token = self.edits.effect(move || cleanup.run()).map_err(err)?;
        Ok(Box::new(plugin_sdk::EffectDisposer::from_kernel(token)))
    }
    fn dispose(&self, value: &GuestToken) -> Guest<bool> {
        token(value)?.dispose_in(&self.edits).map_err(err)
    }
    fn present(&self, path: &Scopes, key: &str) -> Guest<bool> {
        let keys = self.scope.keys(path).map_err(err)?;
        if path
            .iter()
            .any(|(s, _)| s.key == key && !self.scope.imports(s))
        {
            return Ok(false);
        }
        self.scope
            .slot(key)
            .map_err(err)?
            .present(&self.edits, &keys)
            .map_err(err)
    }
}

use std::borrow::Borrow;
impl<'c, C: Borrow<CallCtx<'c>> + Send + Sync> Control for events::Frame<'_, 'c, C> {
    fn profile_config(&self) -> &str {
        &self.owner.scope.config
    }
    fn tasks(
        &self,
        _deadline: Option<std::time::Instant>,
    ) -> Guest<Box<dyn plugin_abi::task::Group + '_>> {
        Ok(Box::new(super::task::Host(
            self.view().task_scope().map_err(err)?,
            Arc::downgrade(&self.owner.instance),
        )))
    }
    fn reserve_group(&self, label: String) -> Guest<(plugin_abi::EffectGroup, Token)> {
        self.owner.scope.own().map_err(err)?;
        let status = self.cleanup_status()?;
        let instance = self.owner.instance.clone();
        let group = self.view().effect_group(label).map_err(err)?;
        Ok(effects::live(group, &status, &instance))
    }
    fn discard_group(&self, token: &GuestToken) {
        if let Some(group) = token.downcast_ref::<plugin_sdk::EffectGroup>() {
            self.view().discard_empty_group(group);
        }
    }
    fn effects(&self) -> Vec<plugin_abi::EffectInfo> {
        // Ctx<Call> is bound to the admitted view, unlike a Fiber queried
        // through events::Local, which follows the current registration.
        self.view()
            .get_effects()
            .into_iter()
            .map(effects::describe)
            .collect()
    }
    fn registry(&self) -> Vec<plugin_abi::Fiber> {
        self.view()
            .registry()
            .values()
            .cloned()
            .map(effects::fiber)
            .collect()
    }
    fn fiber(&self) -> Option<plugin_abi::Fiber> {
        self.view().fiber().cloned().map(effects::fiber)
    }
    fn cleanup_status(&self) -> Guest<CleanupStatus> {
        Ok(self
            .owner
            .routes
            .upgrade()
            .ok_or("retired plugin image")?
            .status
            .clone())
    }
    fn replace(&self, _: &Scopes, shape: Shape, implementation: Box<dyn Dispatch>) -> Guest<()> {
        self.owner
            .set_implementation(Edit::Borrowed(self.view()), shape, implementation)
            .map_err(err)
    }
    fn effect(&self, undo: Undo) -> Guest<Token> {
        self.owner.scope.own().map_err(err)?;
        let cleanup = Cleanup {
            undo,
            image: self.owner.instance.clone(),
        };
        let token = self
            .view()
            .effect(|| Ok(move || cleanup.run()))
            .map_err(err)?;
        Ok(Box::new(token))
    }
    fn dispose(&self, value: &GuestToken) -> Guest<bool> {
        token(value)?.dispose(self.view()).map_err(err)
    }
    fn present(&self, _: &Scopes, key: &str) -> Guest<bool> {
        self.owner
            .imports
            .get(key)
            .ok_or("undeclared service")?
            .present(self.view())
            .map_err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn layout() -> Arc<Layout> {
        Arc::new(Layout {
            issuer: None,
            spec: Arc::new(Description::new("reader")),
            discovered: Arc::default(),
            config: String::new(),
            addresses: Arc::new(Addresses::new(&Imports::new(), &[])),
            labels: Default::default(),
            lifecycle: AtomicU8::new(SIMPLE),
            replicated: false,
        })
    }

    #[test]
    fn first_registration_excludes_a_service_only_swap_and_vice_versa() {
        let original = layout();
        let reservation = original.begin_replacement().unwrap();
        assert!(original.own().is_err());
        drop(reservation);
        original.own().unwrap();
        original.own().unwrap();
        assert!(original.begin_replacement().is_err());
        let retired = layout();
        retired.begin_replacement().unwrap().commit();
        assert!(retired.own().is_err());
    }

    #[test]
    fn a_long_lived_plugin_only_keeps_labels_for_live_registrations() {
        let owner = layout();
        let mut path = vec![(
            Shape {
                affinity: Default::default(),
                key: "memory".into(),
                version: "1.0".into(),
                methods: Default::default(),
                signatures: Default::default(),
            },
            Label::new(),
        )];
        let retained = owner.retain(&path);
        let duplicate = owner.retain(&path);
        drop(duplicate);
        for _ in 0..1024 {
            path[0].1 = Label::new();
            drop(owner.retain(&path));
        }
        assert_eq!(owner.labels.lock().unwrap().len(), 1);
        drop(retained);
        assert!(owner.labels.lock().unwrap().is_empty());
    }
}
