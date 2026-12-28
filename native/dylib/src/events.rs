//! Resident typed adapters over the SDK's *actual* event bus. All snapshots,
//! permissions, listener ordering, admission and cancellation remain kernel-owned.
//! Synchronous re-entry borrows the current frame instead of queueing a request
//! back to a worker that may already be servicing the outer call.
use super::{Contracts, Description, Proxy, Resolution};
use futures_util::TryFutureExt;
use kernel::{TopicContract, TopicId};
use plugin_abi::{
    events::{
        self as image, AsyncNext, Cursor, Endpoint, EventShape, Handler, Identity, Next, Portal,
        Records, Registration, Reply, Subscription,
    },
    services::{Operation, Value},
};
use plugin_sdk::{
    Call, Ctx, Event, EventOptions, Get, Manifest, Result, ServiceFuture, Setup, StartResult,
    discovery,
    events::{AsyncWaterfall, Bail, Callback, Emit, Input, Output, Parallel, Serial, Waterfall},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{borrow::Borrow, collections::BTreeMap, marker::PhantomData, sync::Arc, time::Duration};

type Guest<T> = plugin_abi::Result<T>;
type CallCtx<'a> = Ctx<'a, Call>;
type Attach =
    fn(&mut Ctx<'_, Setup>, TopicId, EventOptions, Bound) -> Result<plugin_sdk::ListenerDisposer>;
type Single = for<'a, 'c> fn(&'a CallCtx<'c>, TopicId) -> Box<dyn Endpoint + 'a>;
type Snapshot = for<'a, 'c> fn(&'a CallCtx<'c>, TopicId) -> Result<Vec<Box<dyn Endpoint + 'a>>>;

struct Descriptor {
    shape: EventShape,
    topic: TopicContract,
    attach: Attach,
    single: Single,
    snapshot: Snapshot,
}
impl Descriptor {
    fn new<E: Event>(shape: EventShape, topic: TopicContract) -> Self
    where
        E::Mode: Adapter<E>,
    {
        Self {
            shape,
            topic,
            attach: |ctx, topic, options, bound| {
                let bound = Arc::new(bound);
                Ok(
                    ctx.on_with_ctx_options_at::<E>(topic, options, move |ctx, input| {
                        E::Mode::invoke(bound.clone(), ctx, input)
                    })?,
                )
            },
            single: |ctx, topic| Box::new(Route::<E>::All(ctx, topic)),
            snapshot: |ctx, topic| {
                Ok(ctx
                    .events()
                    .dispatch_at::<E>(topic)?
                    .into_iter()
                    .map(|entry| Box::new(Route::<E>::One(entry)) as Box<dyn Endpoint>)
                    .collect())
            },
        }
    }
}
#[derive(Clone, Copy)]
enum Direction {
    Emit,
    Observe,
    Hook,
}
#[derive(Default)]
pub(super) struct EventCatalog {
    typed: BTreeMap<&'static str, (Arc<Descriptor>, Option<&'static str>)>,
    incremental: Option<incremental::Catalog>,
}
#[derive(Default)]
pub(super) struct Grants {
    send: BTreeMap<&'static str, Arc<Descriptor>>,
    receive: BTreeMap<&'static str, Arc<Descriptor>>,
}
#[path = "events/incremental.rs"]
mod incremental;

impl Contracts {
    /// Resolve only an already approved incremental topic. A network
    /// announcement cannot allocate a name, choose a mode or load an image.
    pub fn incremental_event_codec(
        &self,
        name: &str,
    ) -> Result<plugin_sdk::channel::events::NamedEventCodec> {
        self.1
            .incremental
            .as_ref()
            .ok_or("incremental events disabled")?
            .wire_codec(name)
    }

    /// Accept event and Hook contracts from product-approved dylibs. Typed
    /// registrations remain authoritative; dispatch still uses kernel scopes.
    pub fn with_incremental_events(mut self) -> Self {
        self.1.incremental.get_or_insert_with(Default::default);
        self
    }

    /// A shared event contract is registered once, independently of how many
    /// units supply listeners, or when their images are compiled.
    pub fn add_event<E: Event>(&mut self) -> Result<&mut Self>
    where
        E::Mode: Adapter<E>,
    {
        self.add_topic::<E>(None)
    }
    pub fn add_hook_phase<E: Event>(&mut self, phase: &'static str) -> Result<&mut Self>
    where
        E::Mode: Adapter<E> + plugin_sdk::HookMode,
    {
        if phase.trim().is_empty() {
            return Err("empty hook phase".into());
        }
        self.add_topic::<E>(Some(phase))
    }
    fn add_topic<E: Event>(&mut self, phase: Option<&'static str>) -> Result<&mut Self>
    where
        E::Mode: Adapter<E>,
    {
        let key = E::ID.name;
        if key.is_empty()
            || E::SIGNATURE.is_empty()
            || self.1.typed.contains_key(key)
            || self.1.incremental.as_mut().is_some_and(|c| c.contains(key))
        {
            return Err(format!("duplicate or incomplete event contract {key}").into());
        }
        let shape = EventShape {
            topic: key.into(),
            version: format!("{}.{}", E::ID.major, E::MINOR),
            mode: E::Mode::NAME.into(),
            signature: E::SIGNATURE.into(),
            phase: None,
        };
        self.1.typed.insert(
            key,
            (
                Arc::new(Descriptor::new::<E>(shape, TopicContract::of::<E>())),
                phase,
            ),
        );
        Ok(self)
    }
}
impl EventCatalog {
    pub(super) fn snapshot(&self) -> Self {
        Self {
            typed: self.typed.clone(),
            incremental: self
                .incremental
                .as_ref()
                .map(incremental::Catalog::snapshot),
        }
    }

    pub(super) fn resolve<T>(
        &self,
        mut manifest: Manifest,
        spec: &Description,
        mode: Resolution,
        resolve_services: impl FnOnce() -> Result<T>,
    ) -> Result<(Manifest, Arc<Grants>, T)> {
        let mut declarations = Vec::new();
        let mut dynamic = Vec::new();
        let mut send = std::collections::BTreeSet::new();
        let mut receive = std::collections::BTreeSet::new();
        for (group, dir) in [
            (&spec.emits, Direction::Emit),
            (&spec.observes, Direction::Observe),
            (&spec.hooks, Direction::Hook),
        ] {
            for shape in group {
                let topic = shape.topic.as_str();
                let seen = if matches!(dir, Direction::Emit) {
                    &mut send
                } else {
                    &mut receive
                };
                if !seen.insert(topic) {
                    return Err(format!("duplicate event declaration {topic}").into());
                }
                if (!matches!(dir, Direction::Hook) && shape.phase.is_some())
                    || (matches!(dir, Direction::Hook) && !hook_mode(&shape.mode))
                {
                    return Err(format!("invalid event direction or hook mode for {topic}").into());
                }
                let descriptor = match self.typed.get(topic) {
                    Some((d, phase)) => {
                        if !shape.compatible(&d.shape)
                            || match dir {
                                Direction::Emit => false,
                                Direction::Observe => phase.is_some(),
                                Direction::Hook => shape.phase.as_deref() != *phase,
                            }
                        {
                            return Err(format!("incompatible event contract {topic}").into());
                        }
                        Some(d.clone())
                    }
                    None if self.incremental.is_some() => {
                        dynamic.push((shape, dir));
                        None
                    }
                    None => return Err(format!("unapproved event {topic}").into()),
                };
                declarations.push((descriptor, shape, dir));
            }
        }
        let (mut resolved, services) = if dynamic.is_empty() {
            (Vec::new().into_iter(), resolve_services()?)
        } else {
            let (resolved, services) =
                self.incremental
                    .as_ref()
                    .unwrap()
                    .resolve(&dynamic, mode, resolve_services)?;
            (resolved.into_iter(), services)
        };
        let mut grants = Grants::default();
        for (descriptor, shape, dir) in declarations {
            if mode == Resolution::Preview && descriptor.is_none() {
                continue;
            }
            let d = descriptor.unwrap_or_else(|| resolved.next().expect("resolved event"));
            let name = d.topic.id().name;
            manifest = match dir {
                Direction::Emit => {
                    grants.send.insert(name, d.clone());
                    manifest.emits_contract(d.topic)
                }
                Direction::Observe | Direction::Hook => {
                    grants.receive.insert(name, d.clone());
                    if matches!(dir, Direction::Hook) {
                        plugin_sdk::__private::hook_contract(
                            manifest,
                            d.topic,
                            shape.phase.as_deref(),
                        )
                    } else {
                        manifest.observes_contract(d.topic)
                    }
                }
            };
        }
        Ok((manifest, Arc::new(grants), services))
    }

    // Only the receiving mode matters to scheduling. These adapters never
    // enter the portable manifest, a live registry or a dispatch grant.
    pub(super) fn preview_listeners(&self, spec: &Description, manifest: &mut Manifest) {
        for shape in spec.observes.iter().chain(&spec.hooks) {
            if !self.typed.contains_key(shape.topic.as_str()) {
                manifest
                    .observes
                    .push(incremental::listener_contract(&shape.mode));
            }
        }
    }
}

// The SDK already rendered typed-only lists. For mixed lists use the validated
// declaration order, including topic names that have no static address yet.
pub(super) fn preview_topics(spec: &Description, doc: &mut Value) {
    for (field, key, shapes) in [
        ("emits", "topic", &spec.emits),
        ("observes", "topic", &spec.observes),
        ("hooks", "hook", &spec.hooks),
    ] {
        if shapes.len() == doc[field].as_array().map_or(0, Vec::len) {
            continue;
        }
        doc[field] = shapes
            .iter()
            .map(|shape| {
                let mut item = serde_json::json!({(key): shape.topic, "version": shape.version});
                if let Some(phase) = &shape.phase {
                    item["phase"] = Value::String(phase.clone());
                }
                item
            })
            .collect();
    }
}

fn hook_mode(mode: &str) -> bool {
    matches!(mode, "bail" | "serial" | "waterfall" | "waterfall_async")
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// The regular SDK exposes the aggregate as structured EmitError values.
// The image boundary carries owned strings. Preserve listener attribution and
// order instead of reducing an aggregate to its count or labelling async
// failures as synchronous. Never pass a guest Error object out of its image.
fn notification_error(error: plugin_sdk::EmitError) -> String {
    match error {
        plugin_sdk::EmitError::Aggregate(errors) => {
            let count = errors.len();
            let causes = errors
                .into_iter()
                .map(notification_error)
                .collect::<Vec<_>>();
            format!("{count} listener(s) failed: {}", causes.join(" | "))
        }
        other => other.to_string(),
    }
}
fn decode<T: DeserializeOwned>(v: Value) -> Guest<T> {
    serde_json::from_value(v).map_err(err)
}
fn encode(v: impl Serialize) -> Guest<Value> {
    serde_json::to_value(v).map_err(err)
}
fn options(o: image::EventOptions) -> EventOptions {
    EventOptions {
        global: o.global,
        once: o.once,
        prepend: o.prepend,
    }
}

// Drop the image's callback first, then the strong instance that protects
// its destructor. No raw callable or borrowed ctx enters an unload record.
#[doc(hidden)]
pub struct Bound {
    handler: Arc<dyn Handler>,
    owner: Proxy,
}
impl Bound {
    fn sync(
        &self,
        ctx: &CallCtx<'_>,
        payload: Value,
        next: Option<Next<'_>>,
    ) -> Result<Option<Value>> {
        let _pin = self.owner.instance.enter_image(true)?;
        let frame = Frame::new(&self.owner, ctx);
        Ok(self.handler.sync(&frame, payload, next)?)
    }
    async fn run(
        &self,
        ctx: &CallCtx<'_>,
        payload: Value,
        next: Option<AsyncNext<'_>>,
    ) -> Result<Option<Value>> {
        let _pin = self.owner.instance.enter_image(true)?;
        let frame = Frame::new(&self.owner, ctx);
        Ok(self.handler.run(&frame, payload, next).await?)
    }
}
impl Proxy {
    pub(super) fn bind(&self, ctx: &mut Ctx<'_, Setup>, reg: Registration) -> StartResult {
        let d = self
            .events
            .receive
            .get(reg.event.topic.as_str())
            .filter(|d| reg.event.compatible(&d.shape))
            .ok_or("undeclared or incompatible listener")?;
        let bound = Bound {
            handler: reg.handler,
            owner: self.clone(),
        };
        let token = (d.attach)(ctx, d.topic.id(), options(reg.options), bound)?;
        reg.disposer.bind(Box::new(move || token.dispose()))?;
        Ok(())
    }
}

// The common path keeps two borrowed pointers. A filtered or receiver
// context owns its view in the already required portal box.
pub(super) struct Frame<'a, 'c, C> {
    pub(super) owner: &'a Proxy,
    source: C,
    // Keep the guest labels for nested setup, in addition to the kernel
    // view used to resolve service calls. The normal path allocates nothing.
    scopes: Option<Arc<plugin_abi::scope::Scopes>>,
    call: PhantomData<&'c ()>,
    principal: std::sync::OnceLock<Option<plugin_abi::routing::affinity::Principal>>,
    binding: std::sync::OnceLock<Option<plugin_abi::routing::affinity::Binding>>,
}
impl<'a, 'c, C: Borrow<CallCtx<'c>>> Frame<'a, 'c, C> {
    pub(super) fn new(owner: &'a Proxy, ctx: C) -> Self {
        Self {
            owner,
            source: ctx,
            scopes: None,
            call: PhantomData,
            principal: Default::default(),
            binding: Default::default(),
        }
    }
    pub(super) fn view(&self) -> &CallCtx<'c> {
        self.source.borrow()
    }
    fn contract(&self, spec: &EventShape) -> Guest<&Descriptor> {
        let key = spec.topic.as_str();
        self.owner
            .events
            .send
            .get(key)
            .or_else(|| self.owner.events.receive.get(key))
            .filter(|d| d.shape.compatible(spec))
            .map(Arc::as_ref)
            .ok_or_else(|| format!("undeclared or incompatible event {key}"))
    }
}
pub(super) struct Local(pub(super) plugin_sdk::Fiber);
fn fiber_state(state: plugin_sdk::FiberState) -> plugin_abi::FiberState {
    use plugin_abi::FiberState as Image;
    use plugin_sdk::FiberState as LocalState;
    match state {
        LocalState::Pending => Image::Pending,
        LocalState::Loading => Image::Loading,
        LocalState::Active => Image::Active,
        LocalState::Failed => Image::Failed,
        LocalState::Disposed => Image::Disposed,
        LocalState::Unloading => Image::Unloading,
        _ => Image::Failed,
    }
}
impl Subscription for Local {
    fn effects(&self) -> Vec<plugin_abi::EffectInfo> {
        // Query the resident Fiber each time. A calling Frame can still
        // pin an older assembly after this registration was withdrawn.
        self.0
            .get_effects()
            .into_iter()
            .map(super::effects::describe)
            .collect()
    }
    fn uid(&self) -> Option<u64> {
        self.0.uid()
    }
    fn config(&self, effective: bool) -> Option<plugin_abi::config::Value> {
        use super::scopes::ConfigValue;
        let value = if effective {
            self.0.effective_config::<ConfigValue>()?
        } else {
            self.0.raw_config::<ConfigValue>()?
        };
        Some(value.value.clone())
    }
    fn resolve_config(&self, input: plugin_abi::config::Value) -> Guest<plugin_abi::config::Value> {
        let current = self
            .0
            .raw_config::<super::scopes::ConfigValue>()
            .ok_or("no live plugin configuration")?;
        let value = self
            .0
            .resolve_config(current.checked(input)?)
            .map_err(err)?;
        Ok(value.value.clone())
    }
    fn update(
        &self,
        input: plugin_abi::config::Value,
        silent: bool,
    ) -> ServiceFuture<'_, Guest<()>> {
        Box::pin(async move {
            let current = self
                .0
                .raw_config::<super::scopes::ConfigValue>()
                .ok_or("no live plugin configuration")?;
            self.0
                .update_with(current.checked(input)?, silent)
                .await
                .map_err(err)
        })
    }
    fn state(&self) -> plugin_abi::FiberState {
        fiber_state(self.0.state())
    }
    fn last_error(&self) -> Option<String> {
        self.0.last_error()
    }
    fn restart(&self) -> ServiceFuture<'_, Guest<()>> {
        Box::pin(async move { self.0.restart().await.map_err(err) })
    }
    fn settled(&self) -> ServiceFuture<'_, Guest<plugin_abi::FiberState>> {
        Box::pin(async move { self.0.settled().await.map(fiber_state).map_err(err) })
    }
    fn dispose(&self) -> Guest<bool> {
        self.0.dispose().map_err(err)
    }
    fn dispose_async(&self) -> ServiceFuture<'_, Guest<bool>> {
        Box::pin(async move { self.0.dispose_async().await.map_err(err) })
    }
}
struct Predicate {
    test: image::Filter,
    _owner: Arc<crate::host::Instance>,
}
impl Predicate {
    fn allow(&self, id: &kernel::Context) -> bool {
        (self.test)(&Identity {
            owner: id.component(),
            scope: id.scope().into(),
            revision: id.activation_revision(),
        })
    }
}
impl<'c, C: Borrow<CallCtx<'c>> + Send + Sync> Portal for Frame<'_, 'c, C> {
    fn issuer(&self) -> Option<&str> {
        self.owner
            .scope
            .issuer
            .as_ref()
            .map(|issuer| issuer.name.as_str())
    }
    fn principal(&self) -> Option<&plugin_abi::routing::affinity::Principal> {
        self.principal
            .get_or_init(|| self.view().principal().map(super::routing::identity))
            .as_ref()
    }
    fn binding(&self) -> Option<&plugin_abi::routing::affinity::Binding> {
        self.binding
            .get_or_init(|| self.view().binding().map(super::routing::binding))
            .as_ref()
    }
    fn instance_id(&self) -> plugin_abi::InstanceId {
        super::request::identity(self.view().plugin_instance())
    }
    fn caller(&self) -> Option<plugin_abi::InstanceId> {
        self.view().caller().map(super::request::identity)
    }
    fn revision(&self) -> Option<u64> {
        self.view().revision()
    }
    fn replica(&self) -> usize {
        self.view().replica()
    }
    fn deadline(&self) -> Option<std::time::Instant> {
        self.view().deadline()
    }
    fn cancelled(&self) -> bool {
        self.view().cancelled()
    }
    fn request_id(&self) -> Option<&str> {
        self.view().request_id()
    }
    fn tags(&self) -> Option<&plugin_abi::view::Tags> {
        self.view()
            .call_attachment::<Arc<plugin_abi::view::Tags>>()
            .map(Arc::as_ref)
    }
    fn wait_until(
        &self,
        at: std::time::Instant,
        deadline: Option<std::time::Instant>,
    ) -> ServiceFuture<'_, Guest<()>> {
        Box::pin(super::request::wait(self.view(), at, deadline))
    }
    fn limited(&self, timeout: Option<Duration>, bytes: Option<usize>) -> Box<dyn Portal + '_> {
        let ctx = match timeout {
            Some(t) => self.view().with_timeout(t),
            None => self.view().with_payload_floor(bytes.unwrap_or_default()),
        };
        Box::new(Frame {
            scopes: self.scopes.clone(),
            ..Frame::new(self.owner, ctx)
        })
    }
    fn isolated(
        &self,
        shape: super::Shape,
        label: plugin_abi::ScopeLabel,
    ) -> Guest<Box<dyn Portal + '_>> {
        let entry = (shape, label);
        let keys = self
            .owner
            .scope
            .keys(std::slice::from_ref(&entry))
            .map_err(err)?;
        let mut derived = Frame::new(self.owner, self.view().isolate_keys(&keys));
        let mut scopes = self.scopes.as_deref().cloned().unwrap_or_default();
        scopes.retain(|(s, _)| s.key != entry.0.key);
        scopes.push(entry);
        derived.scopes = Some(Arc::new(scopes));
        Ok(Box::new(derived))
    }
    fn edit_child(
        &self,
        grant: plugin_abi::child::Grant,
        enabled: bool,
    ) -> ServiceFuture<'_, Guest<plugin_abi::ChildReport>> {
        Box::pin(super::child::edit(self.view(), grant, enabled))
    }
    fn mount(&self, child: plugin_abi::scope::Child) -> ServiceFuture<'_, Guest<()>> {
        Box::pin(async move {
            self.owner
                .mount(
                    self.view(),
                    self.scopes.as_deref().cloned().unwrap_or_default(),
                    child,
                )
                .await
                .map_err(err)
        })
    }
    fn component(&self) -> &'static str {
        self.view().component()
    }
    fn scope(&self) -> &str {
        self.view().plugin_instance().scope()
    }
    fn visible(&self, key: &str) -> Guest<bool> {
        match self.owner.imports.get(key) {
            Some(dep) => dep.present(self.view()).map_err(err),
            None if key.contains('#') => Err(format!("undeclared service {key}")),
            None => Ok(false),
        }
    }

    fn group(&self, key: &str) -> Guest<(&'static str, usize)> {
        self.owner
            .group(key)
            .and_then(|group| group.members(self.view()))
            .map_err(err)
    }

    // Inline image callbacks borrow the caller's resident SDK view. Keep
    // both queries on that view so routes, exports and grants match ctx.get.
    fn discoverable(&self, key: &str) -> Guest<bool> {
        self.view()
            .get(key)
            .map(|entry| entry.is_some())
            .map_err(err)
    }

    fn discovered_names(&self) -> Guest<Vec<String>> {
        discovery::keys(self.view()).map_err(err)
    }

    fn service<'a>(
        &'a self,
        key: &'a str,
        method: Operation<&'a str>,
        payload: Value,
        options: plugin_abi::view::Options,
    ) -> ServiceFuture<'a, plugin_abi::routing::Classified<Value>> {
        // A declared image client with no per-call overrides can borrow
        // the original view. Keep discovery, groups and derived contexts
        // out of this future. The import table is immutable for this frame.
        if let Operation::Typed(name) = &method
            && let plugin_abi::view::Options {
                deadline: None,
                principal: None,
                bytes: None,
                tags: None,
            } = &options
            && let Some(super::Import::Incremental(contract)) = self.owner.imports.get(key)
        {
            return Box::pin(
                contract
                    .invoke(self.view(), name, payload)
                    .map_err(super::classify::classify),
            );
        }
        let call = Proxy::import_request(
            &self.owner.imports,
            self.owner.scope.issuer.as_deref(),
            self.view(),
            key,
            method,
            payload,
            options,
        );
        Box::pin(call.map_err(super::classify::classify))
    }
    fn endpoint(&self, spec: &EventShape) -> Guest<Box<dyn Endpoint + '_>> {
        let d = self.contract(spec)?;
        Ok((d.single)(self.view(), d.topic.id()))
    }
    fn snapshot(&self, spec: &EventShape) -> Guest<Vec<Box<dyn Endpoint + '_>>> {
        let d = self.contract(spec)?;
        (d.snapshot)(self.view(), d.topic.id()).map_err(err)
    }
    fn register(&self, reg: Registration) -> ServiceFuture<'_, Guest<image::Fiber>> {
        Box::pin(async move {
            let owner = self.owner.base();
            let attachment = OwnedRegistration { reg, owner };
            let handle = self
                .view()
                .plugin(move |c| attachment.attach(c))
                .await
                .map_err(err)?;
            let fiber = image::Fiber::default();
            fiber.bind(Local(handle))?;
            Ok(fiber)
        })
    }
    fn filtered(&self, filter: image::Filter) -> Box<dyn Portal + '_> {
        let predicate = Predicate {
            test: filter,
            _owner: self.owner.instance.clone(),
        };
        let ctx = self
            .view()
            .filter(move |identity| predicate.allow(identity));
        Box::new(Frame {
            scopes: self.scopes.clone(),
            ..Frame::new(self.owner, ctx)
        })
    }
    fn received(&self, receiver: image::Receiver) -> Box<dyn Portal + '_> {
        let ctx = self
            .view()
            .with_pinned_receiver(receiver, self.owner.instance.clone());
        Box::new(Frame {
            scopes: self.scopes.clone(),
            ..Frame::new(self.owner, ctx)
        })
    }
    fn receiver(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        self.view().receiver_ref()
    }
}
struct OwnedRegistration {
    reg: Registration,
    owner: Proxy,
}
impl OwnedRegistration {
    fn attach(&self, c: &mut Ctx<'_, Setup>) -> StartResult {
        let mut reg = self.reg.clone();
        // Local fibers may be re-applied. They are disposed by the fiber,
        // not by the setup-time handle of an earlier activation.
        reg.disposer = Default::default();
        self.owner.bind(c, reg)
    }
}
#[doc(hidden)]
pub enum Route<'a, 'c, E: Event> {
    All(&'a CallCtx<'c>, TopicId),
    One(Callback<'a, E>),
}
impl<E: Event> Endpoint for Route<'_, '_, E>
where
    E::Mode: Adapter<E>,
{
    fn component(&self) -> &'static str {
        match self {
            Self::All(c, _) => c.component(),
            Self::One(c) => c.component(),
        }
    }
    fn sync(&self, payload: Value, next: Option<Next<'_>>) -> Reply {
        E::Mode::sync(self, payload, next)
    }
    fn run<'a>(&'a self, payload: Value, next: Option<AsyncNext<'a>>) -> ServiceFuture<'a, Reply> {
        E::Mode::run(self, payload, next)
    }
    fn publish(&self, payload: Value) -> Guest<u64> {
        match self {
            Self::All(ctx, topic) => E::Mode::publish(ctx, *topic, payload),
            _ => Err("not a publication entry".into()),
        }
    }
    fn subscribe(&self) -> Guest<Box<dyn Cursor>> {
        match self {
            Self::All(ctx, topic) => E::Mode::subscribe(ctx, *topic),
            _ => Err("not a subscription entry".into()),
        }
    }
}
#[doc(hidden)]
pub trait Adapter<E: Event> {
    const NAME: &'static str;
    fn invoke<'a>(
        handler: Arc<Bound>,
        ctx: &'a CallCtx<'a>,
        input: &'a Input<'a, E>,
    ) -> Output<'a, E>;
    fn sync(_: &Route<'_, '_, E>, _: Value, _: Option<Next<'_>>) -> Reply {
        Err("expected async event".into())
    }
    fn run<'a>(
        _: &'a Route<'_, '_, E>,
        _: Value,
        _: Option<AsyncNext<'a>>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async { Err("expected synchronous event".into()) })
    }
    fn publish(_: &CallCtx<'_>, _: TopicId, _: Value) -> Guest<u64> {
        Err("only emit supports publish".into())
    }
    fn subscribe(_: &CallCtx<'_>, _: TopicId) -> Guest<Box<dyn Cursor>> {
        Err("only emit supports subscribe".into())
    }
}
struct History<E: Event>(plugin_sdk::MessageSubscription<E>);
fn records<E: Event>(batch: kernel::MessageBatch<E>) -> Guest<Records>
where
    E::Payload: Serialize,
{
    Ok((
        batch.lagged,
        batch
            .messages
            .into_iter()
            .map(|m| Ok((m.sequence, m.revision, m.publisher, encode(&*m.payload)?)))
            .collect::<Guest<_>>()?,
    ))
}
impl<E: Event> Cursor for History<E>
where
    E::Payload: Serialize,
{
    fn poll(&mut self) -> Guest<Records> {
        records(self.0.poll().map_err(err)?)
    }
    fn wait(&mut self, budget: Duration) -> Guest<Records> {
        records(self.0.wait(budget).map_err(err)?)
    }
    fn wait_async(&mut self) -> ServiceFuture<'_, Guest<Records>> {
        Box::pin(async move { records(self.0.wait_async().await.map_err(err)?) })
    }
}

impl<E: Event<Mode = Emit>> Adapter<E> for Emit
where
    E::Payload: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "emit";
    fn invoke<'a>(h: Arc<Bound>, c: &'a CallCtx<'a>, p: &'a E::Payload) -> StartResult {
        h.sync(c, encode(p)?, None)?;
        Ok(())
    }
    fn sync(r: &Route<'_, '_, E>, v: Value, _: Option<Next<'_>>) -> Reply {
        let p = decode(v)?;
        match r {
            Route::All(c, topic) => c.emit_at::<E>(*topic, &p),
            Route::One(f) => f.emit(&p),
        }
        .map_err(notification_error)?;
        Ok(None)
    }
    fn publish(c: &CallCtx<'_>, topic: TopicId, v: Value) -> Guest<u64> {
        c.publish_at::<E>(topic, decode(v)?).map_err(err)
    }
    fn subscribe(c: &CallCtx<'_>, topic: TopicId) -> Guest<Box<dyn Cursor>> {
        Ok(Box::new(History(c.subscribe_at::<E>(topic).map_err(err)?)))
    }
}
impl<E: Event<Mode = Parallel>> Adapter<E> for Parallel
where
    E::Payload: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "parallel";
    fn invoke<'a>(
        h: Arc<Bound>,
        c: &'a CallCtx<'a>,
        p: &'a E::Payload,
    ) -> ServiceFuture<'a, StartResult> {
        Box::pin(async move {
            h.run(c, encode(p)?, None).await?;
            Ok(())
        })
    }
    fn run<'a>(
        r: &'a Route<'_, '_, E>,
        v: Value,
        _: Option<AsyncNext<'a>>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            let p = decode(v)?;
            match r {
                Route::All(c, topic) => c.parallel_at::<E>(*topic, &p).await,
                Route::One(f) => f.parallel(&p).await,
            }
            .map_err(notification_error)?;
            Ok(None)
        })
    }
}
impl<E: Event<Mode = Bail>> Adapter<E> for Bail
where
    E::Payload: Serialize + DeserializeOwned,
    E::Value: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "bail";
    fn invoke<'a>(
        h: Arc<Bound>,
        c: &'a CallCtx<'a>,
        p: &'a E::Payload,
    ) -> Result<Option<E::Value>> {
        Ok(h.sync(c, encode(p)?, None)?.map(decode).transpose()?)
    }
    fn sync(r: &Route<'_, '_, E>, v: Value, _: Option<Next<'_>>) -> Reply {
        let p = decode(v)?;
        match r {
            Route::All(c, topic) => c.bail_at::<E>(*topic, &p),
            Route::One(f) => f.bail(&p),
        }
        .map_err(err)?
        .map(encode)
        .transpose()
    }
}
impl<E: Event<Mode = Serial>> Adapter<E> for Serial
where
    E::Payload: Serialize + DeserializeOwned,
    E::Value: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "serial";
    fn invoke<'a>(
        h: Arc<Bound>,
        c: &'a CallCtx<'a>,
        p: &'a E::Payload,
    ) -> ServiceFuture<'a, Result<Option<E::Value>>> {
        Box::pin(async move { Ok(h.run(c, encode(p)?, None).await?.map(decode).transpose()?) })
    }
    fn run<'a>(
        r: &'a Route<'_, '_, E>,
        v: Value,
        _: Option<AsyncNext<'a>>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            let p = decode(v)?;
            match r {
                Route::All(c, topic) => c.serial_at::<E>(*topic, &p).await,
                Route::One(f) => f.serial(&p).await,
            }
            .map_err(err)?
            .map(encode)
            .transpose()
        })
    }
}

// Keep the original typed kernel failure when a hook transparently forwards
// the result of next(). Never allow the image to fabricate a kernel error.
fn finish<T: DeserializeOwned>(
    res: Result<Option<Value>>,
    inner: Option<plugin_sdk::ComponentError>,
) -> Result<T> {
    match (res, inner) {
        (Err(e), Some(cause)) if e.to_string() == cause.to_string() => Err(cause),
        (answer, _) => Ok(decode(answer?.ok_or("missing waterfall result")?)?),
    }
}
impl<E: Event<Mode = Waterfall>> Adapter<E> for Waterfall
where
    E::Payload: Serialize + DeserializeOwned,
    E::Value: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "waterfall";
    fn invoke<'a>(
        h: Arc<Bound>,
        c: &'a CallCtx<'a>,
        s: &'a plugin_sdk::events::Step<'a, E>,
    ) -> Result<E::Value> {
        let mut cause = None;
        let next = Box::new(|| match s.next() {
            Ok(v) => encode(v),
            Err(e) => {
                let msg = e.to_string();
                cause = Some(e);
                Err(msg)
            }
        });
        let result = h.sync(c, encode(s.payload)?, Some(next));
        finish(result, cause)
    }
    fn sync(r: &Route<'_, '_, E>, v: Value, n: Option<Next<'_>>) -> Reply {
        let p = decode(v)?;
        let n = n.ok_or("missing next")?;
        let next = move || -> Result<E::Value> { Ok(decode(n()?)?) };
        let answer = match r {
            Route::All(c, topic) => c.waterfall_at::<E>(*topic, &p, next),
            Route::One(f) => f.waterfall(&p, next),
        };
        encode(answer.map_err(err)?).map(Some)
    }
}
impl<E: Event<Mode = AsyncWaterfall>> Adapter<E> for AsyncWaterfall
where
    E::Payload: Serialize + DeserializeOwned,
    E::Value: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "waterfall_async";
    fn invoke<'a>(
        h: Arc<Bound>,
        c: &'a CallCtx<'a>,
        s: &'a plugin_sdk::events::AsyncStep<'a, E>,
    ) -> ServiceFuture<'a, Result<E::Value>> {
        Box::pin(async move {
            let mut cause = None;
            let keep = &mut cause;
            let next: AsyncNext<'_> = Box::new(move || {
                Box::pin(async move {
                    match s.next().await {
                        Ok(v) => encode(v),
                        Err(e) => {
                            let msg = e.to_string();
                            *keep = Some(e);
                            Err(msg)
                        }
                    }
                })
            });
            let result = h.run(c, encode(s.payload)?, Some(next)).await;
            finish(result, cause)
        })
    }
    fn run<'a>(
        r: &'a Route<'_, '_, E>,
        v: Value,
        n: Option<AsyncNext<'a>>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            let p = decode(v)?;
            let n = n.ok_or("missing next")?;
            let next = move || -> ServiceFuture<'a, Result<E::Value>> {
                Box::pin(async move { Ok(decode(n().await?)?) })
            };
            let answer = match r {
                Route::All(c, topic) => c.waterfall_async_at::<E>(*topic, &p, next).await,
                Route::One(f) => f.waterfall_async(&p, next).await,
            };
            encode(answer.map_err(err)?).map(Some)
        })
    }
}
