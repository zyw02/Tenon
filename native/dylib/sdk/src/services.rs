//! Trusted Rust service image. Singletons are bound to kernel service
//! snapshots. Replicas keep their implementations in the instance table.
use super::{
    Request, Result, bridge,
    events::{Event, EventShape, HookMode, Portal},
    scope::{Batch, Child, CleanupStatus, Control, Scopes},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
pub use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{mpsc, oneshot};

pub type StartResult = Result<()>;

// Keep the normal image Result<T, String> on .await. The same lazy future
// can instead yield the owned failure by calling .classified() before await.
// No per-client "last error", task-local state, extra box or second send.
use crate::routing::{Classified, Failure, FailureKind};
pub type ClassifiedPending<'a> = Pin<Box<dyn Future<Output = Classified<Value>> + Send + 'a>>;

pin_project_lite::pin_project! {
    #[must_use = "a service request does nothing until polled"]
    pub struct Response<F> {
        #[pin]
        inner: F,
    }
}
impl<F> Response<F> {
    #[doc(hidden)]
    pub fn new(inner: F) -> Self {
        Self { inner }
    }

    /// Resolve this exact operation with a typed failure instead of a string.
    pub fn classified(self) -> F {
        self.inner
    }
}
impl<T, F: Future<Output = Classified<T>>> Future for Response<F> {
    type Output = Result<T>;
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.project().inner.poll(cx).map_err(String::from)
    }
}

#[doc(hidden)]
pub trait ReturnValue {
    type Value;
}
impl<T> ReturnValue for Result<T> {
    type Value = T;
}
#[doc(hidden)]
pub type Detailed<R> = Classified<<R as ReturnValue>::Value>;

pub type Pending<'a> = Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;
#[doc(hidden)]
pub fn encode(value: impl Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}
#[doc(hidden)]
pub fn decode<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shape {
    pub key: String,
    pub version: String,
    pub methods: BTreeMap<String, u8>,
    pub signatures: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub affinity: BTreeSet<String>,
}
impl Shape {
    pub(crate) fn binding<S: Contract>(name: &'static str) -> Result<Self> {
        let mut shape = Self::of::<S>();
        shape.key = named(S::KEY, name)?;
        Ok(shape)
    }
    pub fn of<S: Contract>() -> Self {
        Self {
            key: S::KEY.into(),
            version: S::VERSION.into(),
            methods: S::METHODS.iter().map(|&(k, v)| (k.into(), v)).collect(),
            affinity: S::AFFINITY_METHODS.iter().map(|m| (*m).into()).collect(),
            signatures: S::SIGNATURES
                .iter()
                .map(|&(k, v)| (k.into(), v.into()))
                .collect(),
        }
    }
}

/// Scheduling capabilities declared by an image. The host sets the budgets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scheduling {
    pub concurrency: Concurrency,
    pub replication: Replication,
    pub execution: Execution,
}

impl Scheduling {
    /// One active request on the same async service execution path.
    pub const SINGLE: Self = Self {
        concurrency: Concurrency::Single,
        execution: Execution::Async,
        replication: Replication::Singleton,
    };
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Concurrency {
    #[default]
    Single,
    Limited(NonZeroUsize),
    Unlimited,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Replication {
    #[default]
    Singleton,
    Stateless,
    Keyed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Execution {
    #[default]
    Local,
    Async,
    Cpu,
    Blocking,
}

/// Internal load descriptor, derived from the same declaration as plugin.json.
/// Not an authority. The product binds it to an approved artifact and known contracts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Description {
    pub name: String,
    pub provide: Vec<Shape>,
    pub inject: Vec<Shape>,
    pub optional: Vec<Shape>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub emits: Vec<EventShape>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observes: Vec<EventShape>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<EventShape>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduling: Option<Scheduling>,
}
impl Description {
    pub(crate) fn imports(&self, shape: &Shape) -> bool {
        self.inject.contains(shape) || self.optional.contains(shape)
    }
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            provide: vec![],
            inject: vec![],
            optional: vec![],
            groups: vec![],
            emits: vec![],
            observes: vec![],
            hooks: vec![],
            scheduling: None,
        }
    }
    // Inference runs after explicit declarations. Keep phases, and leave
    // conflicting versions/signatures visible to host validation.
    #[doc(hidden)]
    pub fn infer_listener<E: Event>(mut self) -> Self {
        let shape = EventShape::of::<E>();
        if !self
            .hooks
            .iter()
            .chain(&self.observes)
            .any(|e| e.compatible(&shape))
        {
            match shape.mode.as_str() {
                "emit" | "parallel" => self.observes.push(shape),
                _ => self.hooks.push(shape),
            }
        }
        self
    }
    #[doc(hidden)]
    pub fn infer_emitter<E: Event>(mut self) -> Self {
        let shape = EventShape::of::<E>();
        if !self.emits.contains(&shape) {
            self.emits.push(shape);
        }
        self
    }
    #[doc(hidden)]
    pub fn infer_provider<S: Contract>(mut self, name: Option<&'static str>) -> Self {
        let shape = match name {
            Some(name) => Shape::binding::<S>(name).expect("invalid service binding"),
            None => Shape::of::<S>(),
        };
        if !self.provide.contains(&shape) {
            self.provide.push(shape);
        }
        self
    }
    pub fn provide<S: Contract>(mut self) -> Self {
        self.provide.push(Shape::of::<S>());
        self
    }
    pub fn inject<S: Contract>(mut self) -> Self {
        self.inject.push(Shape::of::<S>());
        self
    }
    pub fn optional<S: Contract>(mut self) -> Self {
        self.optional.push(Shape::of::<S>());
        self
    }
    pub fn provide_named<S: Contract>(mut self, name: &'static str) -> Self {
        self.provide
            .push(Shape::binding::<S>(name).expect("validated service binding"));
        self
    }
    pub fn inject_named<S: Contract>(mut self, name: &'static str) -> Self {
        self.inject
            .push(Shape::binding::<S>(name).expect("validated service binding"));
        self
    }
    pub fn optional_named<S: Contract>(mut self, name: &'static str) -> Self {
        self.optional
            .push(Shape::binding::<S>(name).expect("validated service binding"));
        self
    }
    pub fn uses_group<S: Contract>(mut self, name: &'static str) -> Self {
        let shape = Shape::binding::<S>(name).expect("validated group binding");
        self.groups.push(shape.key.clone());
        self.inject.push(shape);
        self
    }
    pub fn emits<E: Event>(mut self) -> Self {
        self.emits.push(EventShape::of::<E>());
        self
    }
    pub fn observes<E: Event>(mut self) -> Self {
        self.observes.push(EventShape::of::<E>());
        self
    }
    pub fn hooks<E: Event>(mut self) -> Self
    where
        E::Mode: HookMode,
    {
        self.hooks.push(EventShape::of::<E>());
        self
    }
    pub fn hook_phase<E: Event>(mut self, phase: &str) -> Self
    where
        E::Mode: HookMode,
    {
        let mut spec = EventShape::of::<E>();
        spec.phase = Some(phase.to_owned());
        self.hooks.push(spec);
        self
    }
    pub fn scheduling(mut self, policy: Scheduling) -> Self {
        self.scheduling = Some(policy);
        self
    }
    #[doc(hidden)]
    pub fn direct_dispatch(&self) -> bool {
        // Every service in this ABI is async. An unconfigured provider
        // must not funnel the kernel's permits through a serial worker.
        self.has_events()
            || self.scheduling.map_or_else(
                || !self.provide.is_empty(),
                |p| p.execution == Execution::Async,
            )
    }
    pub fn listens(&self) -> bool {
        !self.observes.is_empty() || !self.hooks.is_empty()
    }
    pub fn has_events(&self) -> bool {
        self.listens() || !self.emits.is_empty()
    }
    pub fn json(&self) -> String {
        serde_json::to_string(self).expect("owned contract names")
    }
}

#[doc(hidden)]
pub trait Dispatch: Send + Sync {
    // Validate implementation-dependent capabilities before binding a service.
    // Ordinary service implementations have their methods checked by Rust.
    fn check_contract(&self, _methods: &[(&str, u8)]) -> StartResult {
        Ok(())
    }
    fn needs_port(&self) -> bool {
        true
    }
    fn invoke<'a>(&'a self, ctx: &'a Ctx<'_, Call>, method: &'a str, payload: Value)
    -> Pending<'a>;
}
pub trait Contract {
    // Author-defined traits already have their own retained section. An SDK
    // trait is linked into an image only where its manifest names the type.
    #[doc(hidden)]
    const SHARED_RECORD: &'static str = "";
    const KEY: &'static str;
    const VERSION: &'static str;
    const METHODS: &'static [(&'static str, u8)];
    const AFFINITY_METHODS: &'static [&'static str] = &[];
    const SIGNATURES: &'static [(&'static str, &'static str)];
    const SCOPED_MIXINS: &'static [&'static str] = &[];
    type Implementation;
    type Client<'a>;
    fn erase(value: Self::Implementation) -> Box<dyn Dispatch>;
    fn client(client: Client<'_>) -> Self::Client<'_>;
}

// Called only in a generated const initializer. PartialEq on string slices
// is not const on the supported compiler. Compare the full encoded record,
// so two incompatible shapes with the same key cannot hide each other.
#[doc(hidden)]
pub const fn shared_record(records: &[&'static str], index: usize) -> &'static str {
    let record = records[index];
    let bytes = record.as_bytes();
    let mut i = 0;
    while !bytes.is_empty() && i < index {
        let prior = records[i].as_bytes();
        if prior.len() == bytes.len() {
            let mut j = 0;
            while j < bytes.len() && prior[j] == bytes[j] {
                j += 1;
            }
            if j == bytes.len() {
                return "";
            }
        }
        i += 1;
    }
    record
}

pub(crate) fn checked_dispatch<S: Contract>(value: S::Implementation) -> Result<Box<dyn Dispatch>> {
    let dispatch = S::erase(value);
    dispatch.check_contract(S::METHODS)?;
    Ok(dispatch)
}

#[doc(hidden)]
pub enum Invocation {
    Child {
        grant: crate::child::Grant,
        enabled: bool,
        result: oneshot::Sender<Result<crate::child::ChildReport>>,
    },
    Wait {
        until: std::time::Instant,
        deadline: Option<std::time::Instant>,
        result: oneshot::Sender<StartResult>,
    },
    Request {
        sent_at: std::time::Instant,
        scopes: Scopes,
        options: crate::view::Options,
        service: String,
        method: Operation<String>,
        payload: Value,
        result: oneshot::Sender<Classified<Value>>,
    },
    Mount {
        scopes: Scopes,
        child: Child,
        result: oneshot::Sender<StartResult>,
    },
}
/// A generated client requires a typed import. Name-based operations honor
/// that same import first, then the product's scoped discovery grants.
#[doc(hidden)]
pub enum Operation<T> {
    Typed(T),
    Member(T, usize),
    Routed(T, crate::routing::Selection),
    Route(crate::routing::Query),
    Describe,
    Call(T),
}
impl Operation<&str> {
    fn owned(self) -> Operation<String> {
        match self {
            Self::Typed(method) => Operation::Typed(method.into()),
            Self::Member(method, index) => Operation::Member(method.into(), index),
            Self::Routed(method, selection) => Operation::Routed(method.into(), selection),
            Self::Route(query) => Operation::Route(query),
            Self::Describe => Operation::Describe,
            Self::Call(method) => Operation::Call(method.into()),
        }
    }
}
#[doc(hidden)]
pub struct ReturnPath {
    pub info: crate::view::CallInfo,
    pub cancellation: Option<Arc<dyn crate::view::Cancel>>,
    pub bindings: Vec<(String, bool)>,
    pub groups: Vec<(&'static str, usize)>,
    // String lookups added by the host after the image was resolved.
    // Do not advertise them in the catalog or as typed image contracts.
    pub host_lookups: Vec<(&'static str, Result<bool>)>,
    // Sorted resident names. Never addresses owned by the plugin image.
    pub discovered: Vec<&'static str>,
    pub tx: Option<mpsc::Sender<Invocation>>,
    pub control: Option<Box<dyn Control>>,
}
impl ReturnPath {
    #[inline(never)]
    pub(crate) fn mount(
        &self,
        scopes: Scopes,
        child: Child,
    ) -> crate::ServiceFuture<'_, StartResult> {
        // Poll Tokio's channel future in the shared SDK. An opaque async
        // return would inline Tokio TLS access into the unloadable image.
        Box::pin(async move {
            let (result, rx) = oneshot::channel();
            self.tx
                .as_ref()
                .ok_or("no authorized return path")?
                .send(Invocation::Mount {
                    scopes,
                    child,
                    result,
                })
                .await
                .map_err(|_| "parent call cancelled")?;
            rx.await.map_err(|_| "parent call ended")?
        })
    }
    fn scoped(&self, scopes: &Scopes, key: &str) -> Result<Option<bool>> {
        if !scopes.is_empty()
            && let Some((base, _)) = key.split_once('#')
            && scopes.iter().any(|(s, _)| s.key == base)
        {
            return Ok(self.declared(key).map(|_| false));
        }
        if scopes.iter().any(|(s, _)| s.key == key) {
            return self
                .control
                .as_deref()
                .ok_or("inactive invocation")?
                .present(scopes, key)
                .map(Some);
        }
        Ok(self.declared(key))
    }
    fn declared(&self, key: &str) -> Option<bool> {
        self.bindings
            .iter()
            .find_map(|(name, active)| (name == key).then_some(*active))
    }
    fn visible(&self, scopes: &Scopes, key: &str) -> Result<bool> {
        self.scoped(scopes, key)?
            .ok_or_else(|| format!("undeclared service {key}"))
    }
}
pub(crate) fn named(key: &str, name: &str) -> Result<String> {
    if !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || key.contains('#')
    {
        return Err("invalid service binding name".into());
    }
    Ok(format!("{key}#{name}"))
}
/// The legacy text field cannot distinguish a JSON string such as "123"
/// from a number, or a null from an omitted value. Keep the tag at startup.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigFormat {
    Text,
    JsonString,
    JsonNull,
}
impl ConfigFormat {
    fn decode<T: DeserializeOwned>(self, text: &str) -> Result<T> {
        match self {
            Self::Text => {
                let text = text.trim();
                serde_json::from_str(if text.is_empty() { "{}" } else { text })
            }
            Self::JsonString => serde_json::from_value(Value::String(text.to_owned())),
            Self::JsonNull => serde_json::from_value(Value::Null),
        }
        .map_err(|e| format!("invalid plugin configuration: {e}"))
    }
}

pub struct Setup {
    pub(crate) slots: Mutex<Vec<Weak<crate::child::Binding>>>,
    pub(crate) tasks: Mutex<Vec<Weak<crate::task::Binding>>>,
    pub(crate) startup: Option<Box<ReturnPath>>,
    // The startup port already borrows the child's mounted view. Only a
    // further isolation in this apply can shadow a binding on that port.
    pub(crate) inherited: Scopes,
    pub(crate) offers: BTreeMap<String, crate::provision::Offer>,
    pub(crate) status: CleanupStatus,
    pub(crate) description: Description,
    pub(crate) batch: Batch,
    pub(crate) entries: BTreeMap<String, Box<dyn Dispatch>>,
    pub(crate) export_scopes: BTreeMap<String, Scopes>,
    pub(crate) child: bool,
    pub(crate) fiber: Option<crate::Fiber>,
    pub(crate) effective: Option<crate::config::Value>,
    config: String,
}
impl Setup {
    pub(crate) fn imports(&self, shape: &Shape) -> bool {
        self.description.imports(shape) || self.status.discovered.contains(shape)
    }
    pub(crate) fn new(
        description: Description,
        config: String,
        child: bool,
        status: CleanupStatus,
    ) -> Self {
        Self {
            startup: None,
            inherited: vec![],
            slots: Mutex::default(),
            tasks: Mutex::default(),
            status,
            description,
            config,
            child,
            offers: Default::default(),
            fiber: None,
            effective: None,
            batch: Batch::default(),
            entries: Default::default(),
            export_scopes: Default::default(),
        }
    }
}
pub enum Call {}
pub(crate) enum View<'a> {
    Setup(&'a mut Setup, Scopes),
    Owner(&'a ReturnPath, Option<crate::events::Receiver>, Scopes),
    Borrowed(&'a dyn Portal),
    Derived(Box<dyn Portal + 'a>),
    Invalid(crate::InstanceId, String),
    Cleanup(&'a crate::cleanup::Snapshot),
}
pub struct Ctx<'a, P = Call>(
    pub(crate) View<'a>,
    pub(crate) std::marker::PhantomData<P>,
    pub(crate) crate::view::Layers,
);
enum Source<'a> {
    Call(&'a Ctx<'a, Call>),
    Setup(&'a Ctx<'a, Setup>),
    Cleanup(&'a Ctx<'a, crate::Cleanup>),
}
impl Source<'_> {
    fn request<'a>(
        &'a self,
        key: &'a str,
        op: Operation<&'a str>,
        value: Value,
        alias: Option<&'static str>,
    ) -> ClassifiedPending<'a> {
        match self {
            Source::Call(ctx) => Box::pin(ctx.request(key, op, value, alias)),
            Source::Setup(ctx) => {
                Box::pin(async move { ctx.startup(key)?.request(key, op, value, alias).await })
            }
            Source::Cleanup(ctx) => Box::pin(async move {
                let path = ctx.retiring().ok_or("no bound cleanup dependency")?;
                let view = Ctx::<Call>(
                    View::Owner(path, None, vec![]),
                    std::marker::PhantomData,
                    ctx.2.clone(),
                );
                view.request(key, op, value, alias).await
            }),
        }
    }
}
pub struct Client<'a>(
    Source<'a>,
    Cow<'static, str>,
    Option<usize>,
    Option<crate::routing::Selection>,
);
impl<'a> Client<'a> {
    pub(crate) fn routed(
        ctx: &'a Ctx<'_, Call>,
        key: Cow<'static, str>,
        selection: crate::routing::Selection,
    ) -> Self {
        Self(Source::Call(ctx), key, None, Some(selection))
    }
    // Keep Tokio's TLS access and the channel future in the resident SDK.
    // Returning an opaque async fn here would move its poll code into each
    // optimised image, making it ineligible for a shared owner.
    #[doc(hidden)]
    #[inline(never)]
    pub fn request(&self, method: &'static str, payload: Value) -> ClassifiedPending<'_> {
        // Generated typed clients call this inside their async method. The
        // portal only constructs a future. Admission and image entry remain
        // lazy. Return that future directly for a plain borrowed call.
        if let Source::Call(ctx) = &self.0
            && self.2.is_none()
            && self.3.is_none()
            && ctx.2.is_empty()
            && let View::Borrowed(portal) = &ctx.0
        {
            return portal.service(
                &self.1,
                Operation::Typed(method),
                payload,
                Default::default(),
            );
        }
        self.request_alias(method, payload, None)
    }
    #[doc(hidden)]
    #[inline(never)]
    pub fn request_alias(
        &self,
        method: &'static str,
        payload: Value,
        alias: Option<&'static str>,
    ) -> ClassifiedPending<'_> {
        let op = match (&self.3, self.2) {
            (Some(selection), _) => Operation::Routed(method, selection.clone()),
            (_, Some(index)) => Operation::Member(method, index),
            _ => Operation::Typed(method),
        };
        self.0.request(&self.1, op, payload, alias)
    }
}

#[doc(hidden)]
pub struct NamedClient<'a>(Source<'a>, String);
impl NamedClient<'_> {
    #[inline(never)]
    pub fn describe(&self) -> Response<ClassifiedPending<'_>> {
        Response::new(
            self.0
                .request(&self.1, Operation::Describe, Value::Null, None),
        )
    }
    #[inline(never)]
    pub fn call<'a>(&'a self, method: &'a str, payload: Value) -> Response<ClassifiedPending<'a>> {
        Response::new(
            self.0
                .request(&self.1, Operation::Call(method), payload, None),
        )
    }
}

impl Ctx<'_, Call> {
    #[doc(hidden)]
    pub fn discovered_names(&self) -> Result<Vec<String>> {
        match &self.0 {
            View::Owner(path, ..) => Ok(path
                .discovered
                .iter()
                .map(|&name| name.to_owned())
                .collect()),
            _ => self.portal()?.discovered_names(),
        }
    }
    #[doc(hidden)]
    pub fn discovered_client(&self, key: &str) -> Result<Option<NamedClient<'_>>> {
        let present = match &self.0 {
            View::Owner(path, _, scopes) => {
                if let Some(ready) = path.scoped(scopes, key)? {
                    ready
                } else if let Some((_, ready)) =
                    path.host_lookups.iter().find(|(name, _)| *name == key)
                {
                    ready.clone()?
                } else {
                    path.discovered.binary_search(&key).is_ok()
                }
            }
            _ => self.portal()?.discoverable(key)?,
        };
        Ok(present.then(|| NamedClient(Source::Call(self), key.to_owned())))
    }
    pub(crate) async fn request(
        &self,
        key: &str,
        method: Operation<&str>,
        payload: Value,
        alias: Option<&str>,
    ) -> Classified<Value> {
        let options = self.2.options(key, alias)?;
        let View::Owner(path, _, scopes) = &self.0 else {
            return self.portal()?.service(key, method, payload, options).await;
        };
        if matches!(method, Operation::Typed(_) | Operation::Routed(..))
            && !path.visible(scopes, key)?
        {
            return Err(format!("unavailable service {key}").into());
        }
        // Losing a queue sender is a definite non-submission. Once sent,
        // dropping the reply cannot establish that a mutation didn't run.
        use crate::routing::Query;
        let read_only = matches!(
            method,
            Operation::Describe
                | Operation::Route(Query::Instances | Query::Watch | Query::Lookup | Query::State)
        );
        let interrupted = |submitted: bool| Failure {
            kind: if crate::receipt::uncertain(submitted, read_only) {
                FailureKind::OutcomeUnknown
            } else {
                FailureKind::Cancelled
            },
            message: if submitted {
                "parent call ended"
            } else {
                "parent call cancelled"
            }
            .into(),
        };
        let (result, rx) = oneshot::channel();
        path.tx
            .as_ref()
            .ok_or("no authorized return path")?
            .send(Invocation::Request {
                sent_at: std::time::Instant::now(),
                scopes: scopes.clone(),
                options,
                service: key.into(),
                method: method.owned(),
                payload,
                result,
            })
            .await
            .map_err(|_| interrupted(false))?;
        rx.await.map_err(|_| interrupted(true))?
    }
}
impl Ctx<'_, Call> {
    pub(crate) fn portal(&self) -> Result<&dyn Portal> {
        match &self.0 {
            View::Borrowed(port) => Ok(*port),
            View::Derived(port) => Ok(port.as_ref()),
            View::Invalid(_, reason) => Err(reason.clone()),
            _ => Err("event access requires an emits, observes or hooks declaration".into()),
        }
    }
    #[doc(hidden)]
    pub fn service<S: Contract>(&self) -> S::Client<'_> {
        S::client(Client(
            Source::Call(self),
            Cow::Borrowed(S::KEY),
            None,
            None,
        ))
    }
    pub fn get_named<S: Contract>(&self, name: &'static str) -> Result<Option<S::Client<'_>>> {
        let key = named(S::KEY, name)?;
        let present = match &self.0 {
            View::Owner(path, _, scopes) => path.visible(scopes, &key)?,
            _ => self.portal()?.visible(&key)?,
        };
        Ok(present.then(|| S::client(Client(Source::Call(self), Cow::Owned(key), None, None))))
    }
    pub fn get_group<S: Contract>(&self, name: &'static str) -> Result<Vec<S::Client<'_>>> {
        let key = named(S::KEY, name)?;
        let (key, count) = match &self.0 {
            View::Owner(path, _, scopes) => {
                let group = path
                    .groups
                    .iter()
                    .copied()
                    .find(|&(k, _)| k == key)
                    .ok_or_else(|| format!("undeclared group {key}"))?;
                if scopes.iter().any(|(s, _)| s.key == S::KEY) {
                    return Ok(Vec::new());
                }
                group
            }
            _ => self.portal()?.group(&key)?,
        };
        Ok((0..count)
            .map(|index| {
                S::client(Client(
                    Source::Call(self),
                    Cow::Borrowed(key),
                    Some(index),
                    None,
                ))
            })
            .collect())
    }
}
/// Typed lookup primitive used by the author facade and the ABI fixtures.
#[doc(hidden)]
pub trait TypedGet {
    fn get<S: Contract>(&self) -> Result<Option<S::Client<'_>>>;
}
impl TypedGet for Ctx<'_, Call> {
    fn get<S: Contract>(&self) -> Result<Option<S::Client<'_>>> {
        let present = match &self.0 {
            View::Owner(path, _, scopes) => path.scoped(scopes, S::KEY)?.unwrap_or(false),
            _ => self.portal()?.visible(S::KEY)?,
        };
        Ok(present.then(|| self.service::<S>()))
    }
}
impl TypedGet for Ctx<'_, Setup> {
    fn get<S: Contract>(&self) -> Result<Option<S::Client<'_>>> {
        Ok(self.startup_visible(S::KEY)?.then(|| self.service::<S>()))
    }
}
impl TypedGet for Ctx<'_, crate::Cleanup> {
    fn get<S: Contract>(&self) -> Result<Option<S::Client<'_>>> {
        let Some(path) = self.retiring() else {
            return Ok(None);
        };
        Ok(path
            .scoped(&vec![], S::KEY)?
            .unwrap_or(false)
            .then(|| self.service::<S>()))
    }
}
impl Ctx<'_, crate::Cleanup> {
    fn retiring(&self) -> Option<&ReturnPath> {
        let View::Cleanup(snapshot) = &self.0 else {
            unreachable!()
        };
        snapshot.path.as_deref()
    }
    #[doc(hidden)]
    pub fn service<S: Contract>(&self) -> S::Client<'_> {
        S::client(Client(
            Source::Cleanup(self),
            Cow::Borrowed(S::KEY),
            None,
            None,
        ))
    }
    pub fn get_named<S: Contract>(&self, name: &'static str) -> Result<Option<S::Client<'_>>> {
        let key = named(S::KEY, name)?;
        let Some(path) = self.retiring() else {
            return Ok(None);
        };
        Ok(path
            .visible(&vec![], &key)?
            .then(|| S::client(Client(Source::Cleanup(self), Cow::Owned(key), None, None))))
    }
    pub fn get_group<S: Contract>(&self, name: &'static str) -> Result<Vec<S::Client<'_>>> {
        let key = named(S::KEY, name)?;
        let Some(path) = self.retiring() else {
            return Ok(vec![]);
        };
        let (key, count) = path
            .groups
            .iter()
            .copied()
            .find(|&(k, _)| k == key)
            .ok_or_else(|| format!("undeclared group {key}"))?;
        Ok((0..count)
            .map(|index| {
                S::client(Client(
                    Source::Cleanup(self),
                    Cow::Borrowed(key),
                    Some(index),
                    None,
                ))
            })
            .collect())
    }
}
impl Ctx<'_, Setup> {
    fn startup_path(&self) -> Result<&ReturnPath> {
        let View::Setup(s, _) = &self.0 else {
            unreachable!()
        };
        s.startup.as_deref().ok_or_else(|| {
            "service lookup in apply requires async registration and a bound service".into()
        })
    }
    fn shadowed(&self, key: &str) -> bool {
        let View::Setup(state, scopes) = &self.0 else {
            unreachable!()
        };
        // The startup port already reflects inherited labels. A new label
        // masks the whole service, including its named bindings and groups.
        let base = key.split_once('#').map_or(key, |(base, _)| base);
        scopes
            .iter()
            .any(|entry| entry.0.key == base && !state.inherited.contains(entry))
    }
    fn startup(&self, key: &str) -> Result<Ctx<'_, Call>> {
        if self.shadowed(key) {
            return Err(format!("unavailable service {key}"));
        }
        // The host resolves requests against the mount snapshot. Sending
        // those labels again would attempt to isolate an already bound view.
        Ok(Ctx(
            View::Owner(self.startup_path()?, None, vec![]),
            std::marker::PhantomData,
            self.2.clone(),
        ))
    }
    #[doc(hidden)]
    pub fn service<S: Contract>(&self) -> S::Client<'_> {
        S::client(Client(
            Source::Setup(self),
            Cow::Borrowed(S::KEY),
            None,
            None,
        ))
    }
    fn startup_visible(&self, key: &str) -> Result<bool> {
        if self.shadowed(key) {
            return Ok(false);
        }
        let View::Setup(setup, _) = &self.0 else {
            unreachable!()
        };
        if let Some(path) = &setup.startup {
            return Ok(path.declared(key).unwrap_or(false));
        }
        // Synchronously opened replicas have no startup port. An assembled
        // import cannot be treated as absent just because it was implicit.
        if setup
            .description
            .inject
            .iter()
            .chain(&setup.description.optional)
            .chain(setup.status.discovered.iter())
            .any(|s| s.key == key)
        {
            self.startup_path()?;
        }
        Ok(false)
    }
    #[doc(hidden)]
    pub fn discovered_client(&self, key: &str) -> Result<Option<NamedClient<'_>>> {
        if key.contains('#') || !self.startup_visible(key)? {
            return Ok(None);
        }
        Ok(Some(NamedClient(Source::Setup(self), key.to_owned())))
    }
    pub fn get_named<S: Contract>(&self, name: &'static str) -> Result<Option<S::Client<'_>>> {
        let key = named(S::KEY, name)?;
        let present = self.startup_path()?.visible(&vec![], &key)?;
        Ok((present && !self.shadowed(&key))
            .then(|| S::client(Client(Source::Setup(self), Cow::Owned(key), None, None))))
    }
    pub fn get_group<S: Contract>(&self, name: &'static str) -> Result<Vec<S::Client<'_>>> {
        let key = named(S::KEY, name)?;
        let path = self.startup_path()?;
        let (key, count) = path
            .groups
            .iter()
            .copied()
            .find(|&(k, _)| k == key)
            .ok_or_else(|| format!("undeclared group {key}"))?;
        if self.shadowed(key) {
            return Ok(Vec::new());
        }
        Ok((0..count)
            .map(|index| {
                S::client(Client(
                    Source::Setup(self),
                    Cow::Borrowed(key),
                    Some(index),
                    None,
                ))
            })
            .collect())
    }
    pub fn config_text(&self) -> String {
        self.config().to_owned()
    }

    /// Decode the root profile or this child's resolved JSON value or String.
    /// An activation without JSON or text defaults to {}.
    pub fn config_as<T: DeserializeOwned>(&self) -> Result<T> {
        let View::Setup(setup, _) = &self.0 else {
            unreachable!()
        };
        if !setup.child {
            return setup.status.config_format.decode(&setup.config);
        }
        // The legacy text on a child still belongs to the root profile.
        let value = if let Some(json) = self.config_snapshot::<Value>() {
            Arc::unwrap_or_clone(json)
        } else if let Some(text) = self.config_snapshot::<String>() {
            Value::String(Arc::unwrap_or_clone(text))
        } else {
            Value::Object(Default::default())
        };
        serde_json::from_value(value)
            .map_err(|error| format!("invalid plugin configuration: {error}"))
    }

    pub fn config(&self) -> &str {
        let View::Setup(setup, _) = &self.0 else {
            unreachable!()
        };
        &setup.config
    }
    pub fn provide<S: Contract>(&mut self, value: impl Into<S::Implementation>) -> StartResult {
        self.put::<S>(Shape::of::<S>(), value.into(), false)
    }
    /// The host creates one activation per replica. Build exactly this
    /// replica's service, never an additional pool inside the plugin.
    pub fn provide_factory<S: Contract>(
        &mut self,
        name: Option<&'static str>,
        factory: impl Fn(usize) -> Result<S::Implementation> + Send + Sync + 'static,
    ) -> StartResult {
        let View::Setup(state, scopes) = &self.0 else {
            unreachable!()
        };
        let shape = match name {
            Some(name) => Shape::binding::<S>(name)?,
            None => Shape::of::<S>(),
        };
        if state.child
            || scopes.iter().any(|(s, _)| s.key == S::KEY)
            || !state.description.provide.contains(&shape)
            || state.entries.contains_key(&shape.key)
            || state.offers.contains_key(&shape.key)
        {
            return Err(format!("invalid replica registration {}", shape.key));
        }
        let value = factory(state.status.replica)?;
        self.put::<S>(shape, value, false)
    }
    pub fn provide_named<S: Contract>(
        &mut self,
        name: &'static str,
        value: impl Into<S::Implementation>,
    ) -> StartResult {
        self.put::<S>(Shape::binding::<S>(name)?, value.into(), false)
    }
}

/// Lives on one generation's owner. Never returned to a service consumer.
pub struct Table {
    description: Description,
    routes: Option<Arc<Routes>>,
    pending: Option<Box<(Setup, AsyncEntry)>>,
}
#[doc(hidden)]
pub type AsyncEntry = for<'a> fn(Ctx<'a, Setup>) -> crate::ServiceFuture<'a, StartResult>;
#[doc(hidden)]
pub struct Routes {
    pub status: CleanupStatus,
    pub offers: Mutex<BTreeMap<String, crate::provision::Offer>>,
    // Move singleton implementations out once during publication. Keeping
    // strong copies here would retain each original value after ctx.set().
    singles: Mutex<BTreeMap<String, Box<dyn Dispatch>>>,
    entries: BTreeMap<String, Box<dyn Dispatch>>,
    pub export_scopes: BTreeMap<String, Scopes>,
    pub setup: Mutex<Batch>,
}
impl Routes {
    pub fn take_singleton(&self, key: &str) -> Result<Box<dyn Dispatch>> {
        self.singles
            .lock()
            .expect("staged singleton")
            .remove(key)
            .ok_or_else(|| format!("missing or already published service {key}"))
    }
    pub fn needs_port(&self, key: &str) -> bool {
        self.entries
            .get(key)
            .is_some_and(|entry| entry.needs_port())
    }
    pub fn requires_target(&self) -> bool {
        !self.offers.lock().expect("offers").is_empty()
            || !self.export_scopes.is_empty()
            || self.setup.lock().expect("pending setup").lifecycle()
    }
    pub async fn invoke_local(
        entry: &dyn Dispatch,
        port: &dyn Portal,
        method: &str,
        payload: Value,
    ) -> Result<Value> {
        entry
            .invoke(
                &Ctx(
                    View::Borrowed(port),
                    std::marker::PhantomData,
                    Default::default(),
                ),
                method,
                payload,
            )
            .await
    }
    pub async fn invoke(
        &self,
        port: &dyn Portal,
        service: &str,
        method: &str,
        payload: Value,
    ) -> Result<Value> {
        self.entries
            .get(service)
            .ok_or("unknown service")?
            .invoke(
                &Ctx(
                    View::Borrowed(port),
                    std::marker::PhantomData,
                    Default::default(),
                ),
                method,
                payload,
            )
            .await
    }
}
impl Table {
    #[doc(hidden)]
    pub fn start(
        owner: &mut crate::Context<'_>,
        description: Description,
        config: String,
        apply: fn(&mut Ctx<'_, Setup>) -> StartResult,
    ) -> Result<Box<dyn bridge::Local>> {
        let mut state = Self::setup(owner, description, config)?;
        apply(&mut Ctx(
            View::Setup(&mut state, vec![]),
            std::marker::PhantomData,
            Default::default(),
        ))?;
        Ok(Box::new(Self::finish(state)?))
    }
    #[doc(hidden)]
    pub fn start_async(
        owner: &mut crate::Context<'_>,
        description: Description,
        config: String,
        apply: AsyncEntry,
    ) -> Result<Box<dyn bridge::Local>> {
        let state = Self::setup(owner, description, config)?;
        Ok(Box::new(Self {
            description: state.description.clone(),
            routes: None,
            pending: Some(Box::new((state, apply))),
        }))
    }
    fn setup(
        owner: &mut crate::Context<'_>,
        description: Description,
        config: String,
    ) -> Result<Setup> {
        // The compiled contracts alone do not identify the plugin or its
        // grants. Check the actual declaration before either form of apply.
        owner.0.check_description(&description)?;
        let mut names = BTreeSet::new();
        if description
            .inject
            .iter()
            .chain(&description.optional)
            .chain(&description.provide)
            .any(|s| !names.insert(&s.key))
        {
            return Err("missing or conflicting service declarations".into());
        }
        let status = owner.0.cleanup_status();
        let mut setup = Setup::new(description, config, false, status);
        setup.startup = setup.status.startup.lock().expect("startup channel").take();
        Ok(setup)
    }
    fn finish(mut state: Setup) -> Result<Self> {
        state.bind_slots();
        state.bind_tasks();
        if state.entries.len() + state.offers.values().filter(|o| o.reserved).count()
            != state.description.provide.len()
        {
            return Err("apply did not provide all declared services".into());
        }
        let replica = state
            .description
            .scheduling
            .is_some_and(|p| p.replication != Replication::Singleton);
        let (singles, entries) = if replica {
            (BTreeMap::new(), state.entries)
        } else {
            (state.entries, BTreeMap::new())
        };
        Ok(Self {
            pending: None,
            description: state.description,
            routes: Some(Arc::new(Routes {
                status: state.status,
                offers: Mutex::new(state.offers),
                singles: Mutex::new(singles),
                entries,
                export_scopes: state.export_scopes,
                setup: Mutex::new(state.batch),
            })),
        })
    }
    #[doc(hidden)]
    pub fn description(&self) -> &Description {
        &self.description
    }
    #[doc(hidden)]
    pub fn routes(&self) -> Weak<Routes> {
        Arc::downgrade(self.routes.as_ref().expect("ready table"))
    }
    #[doc(hidden)]
    pub async fn invoke(
        &self,
        service: &str,
        singleton: Option<&dyn Dispatch>,
        method: &str,
        payload: Value,
        path: ReturnPath,
    ) -> Result<Value> {
        let entry = singleton
            .or_else(|| self.routes.as_ref()?.entries.get(service).map(Box::as_ref))
            .ok_or("service not provided by this plugin")?;
        entry
            .invoke(
                &Ctx(
                    View::Owner(&path, None, vec![]),
                    std::marker::PhantomData,
                    Default::default(),
                ),
                method,
                payload,
            )
            .await
    }
}
impl bridge::Local for Table {
    fn initialize(&mut self) -> Option<crate::ServiceFuture<'_, StartResult>> {
        let (mut state, apply) = *self.pending.take()?;
        Some(Box::pin(async move {
            apply(Ctx(
                View::Setup(&mut state, vec![]),
                std::marker::PhantomData,
                Default::default(),
            ))
            .await?;
            *self = Self::finish(state)?;
            Ok(())
        }))
    }
    fn call(&mut self, _: Request) -> bridge::Pending<'_> {
        Box::pin(async { Err("service plugin is not a text tool".into()) })
    }
    fn services(&self) -> Option<&Self> {
        Some(self)
    }
    fn stop(&mut self) -> Result<()> {
        drop(
            Arc::try_unwrap(self.routes.take().ok_or("service table not active")?)
                .map_err(|_| "outstanding service or event code lease".to_string())?,
        );
        Ok(())
    }
}

#[doc(hidden)]
#[macro_export]
macro_rules! export_services {
    ($description:path, async $apply:path) => {
        $crate::export_services!(@create $description, start_async, |mut ctx| {
            ::std::boxed::Box::pin(async move { $apply(&mut ctx).await })
        });
    };
    ($description:path,$apply:path) => {
        $crate::export_services!(@create $description, start, $apply);
    };
    (@create $description:path,$start:ident,$apply:expr) => {
        // One exported record per service image, even with no service traits.
        // An empty key is reserved for the contract format version.
        #[used]
        #[unsafe(link_section = ".aios.contracts")]
        #[unsafe(no_mangle)]
        pub static AIOS_SERVICE_CONTRACTS: [u8; 9] = *b"\0aios.v2\0";
        #[used]
        #[unsafe(link_section = ".aios.rustabi")]
        #[unsafe(no_mangle)]
        pub static AIOS_RUST_BUILD: [u8; 64] = {
            let mut tag = [0; 64];
            tag.copy_from_slice($crate::bridge::ID.as_bytes());
            tag
        };
        // Only the isolated build helper calls this metadata export on
        // freshly compiled local source. It never calls apply or the factory.
        #[doc(hidden)]
        #[unsafe(no_mangle)]
        pub extern "C" fn aios_describe_v1(write: extern "C" fn(*const u8, usize)) {
            let json = $description().json();
            write(json.as_ptr(), json.len());
        }
        #[unsafe(no_mangle)]
        pub fn aios_rust_factory(
            owner: &mut $crate::Context<'_>,
            config: String,
        ) -> $crate::Result<Box<dyn $crate::bridge::Local>> {
            if $crate::bridge::runtime_id() != $crate::bridge::ID {
                return Err("unexpected Rust SDK".into());
            }
            $crate::services::Table::$start(owner, $description(), config, $apply)
        }
        const _: $crate::bridge::Factory = aios_rust_factory;
    };
}

#[cfg(test)]
mod tests {
    use super::{ConfigFormat, Value};

    #[test]
    fn typed_configuration_keeps_strings_null_and_legacy_text_distinct() {
        for text in ["123", "true", "null", "", "  hello  ", "{}", "[]"] {
            let format = ConfigFormat::JsonString;
            assert_eq!(format.decode::<String>(text).unwrap(), text);
            assert_eq!(format.decode::<Value>(text).unwrap(), text);
        }
        assert!(ConfigFormat::JsonString.decode::<usize>("123").is_err());
        assert_eq!(
            ConfigFormat::JsonNull
                .decode::<Option<String>>("legacy")
                .unwrap(),
            None
        );
        assert_eq!(
            ConfigFormat::Text.decode::<Value>("").unwrap(),
            serde_json::json!({})
        );
        assert_eq!(ConfigFormat::Text.decode::<usize>("123").unwrap(), 123);
        assert!(ConfigFormat::Text.decode::<Value>("broken").is_err());
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use crate::routing::{InstanceId, Query, Selection};
    use std::task::{Context, Poll, Waker};

    fn path(tx: mpsc::Sender<Invocation>) -> ReturnPath {
        ReturnPath {
            info: crate::view::CallInfo {
                instance: crate::InstanceId {
                    owner: "fixture",
                    scope: "scope".into(),
                    revision: 1,
                    token: Arc::new(()),
                },
                caller: None,
                request_id: None,
                revision: None,
                replica: 0,
                deadline: None,
                tags: None,
                issuer: None,
                principal: None,
                binding: None,
            },
            tx: Some(tx),
            bindings: vec![("data".into(), true)],
            host_lookups: Vec::new(),
            cancellation: None,
            groups: vec![],
            discovered: vec![],
            control: None,
        }
    }

    fn request_context(path: &ReturnPath) -> Ctx<'_, Call> {
        Ctx(
            View::Owner(path, None, vec![]),
            std::marker::PhantomData,
            Default::default(),
        )
    }

    #[test]
    fn failed_enqueue_and_dropped_receipt_have_distinct_meanings() {
        let task = &mut Context::from_waker(Waker::noop());
        for (operation, submitted, expected) in [
            (
                Operation::Route(Query::Claim),
                false,
                FailureKind::Cancelled,
            ),
            (
                Operation::Route(Query::Claim),
                true,
                FailureKind::OutcomeUnknown,
            ),
            (
                Operation::Route(Query::Release),
                true,
                FailureKind::OutcomeUnknown,
            ),
            (
                Operation::Route(Query::Lookup),
                true,
                FailureKind::Cancelled,
            ),
            (Operation::Route(Query::Watch), true, FailureKind::Cancelled),
            (Operation::Route(Query::State), true, FailureKind::Cancelled),
            (
                Operation::Route(Query::PrepareHandoff),
                false,
                FailureKind::Cancelled,
            ),
            (
                Operation::Route(Query::CommitHandoff),
                false,
                FailureKind::Cancelled,
            ),
            (
                Operation::Route(Query::PrepareHandoff),
                true,
                FailureKind::OutcomeUnknown,
            ),
            (
                Operation::Route(Query::CommitHandoff),
                true,
                FailureKind::OutcomeUnknown,
            ),
            (Operation::Typed("write"), true, FailureKind::OutcomeUnknown),
            (
                Operation::Routed("write", Selection::At(InstanceId::from_host("old".into()))),
                true,
                FailureKind::OutcomeUnknown,
            ),
        ] {
            let (tx, mut rx) = mpsc::channel(1);
            let path = path(tx);
            let view = request_context(&path);
            let mut request = std::pin::pin!(view.request("data", operation, Value::Null, None));
            if submitted {
                assert!(request.as_mut().poll(task).is_pending());
                drop(rx.try_recv().unwrap());
            }
            drop(rx);
            let Poll::Ready(Err(failure)) = request.as_mut().poll(task) else {
                panic!("missing interruption");
            };
            assert_eq!(failure.kind, expected);
        }
    }

    #[test]
    fn concurrent_requests_keep_their_own_tags_even_with_identical_messages() {
        let (tx, mut rx) = mpsc::channel(2);
        let path = path(tx);
        let view = request_context(&path);
        let mut a = std::pin::pin!(view.instances("data").classified());
        let mut b = std::pin::pin!(view.instances("data").classified());
        let task = &mut Context::from_waker(Waker::noop());
        assert!(a.as_mut().poll(task).is_pending());
        assert!(b.as_mut().poll(task).is_pending());
        let [
            Invocation::Request { result: first, .. },
            Invocation::Request { result: second, .. },
        ] = [rx.try_recv().unwrap(), rx.try_recv().unwrap()]
        else {
            panic!("missing calls");
        };
        let message = "remote execution outcome unknown";
        second.send(Err(message.into())).unwrap();
        first
            .send(Err(Failure {
                kind: FailureKind::OutcomeUnknown,
                message: message.into(),
            }))
            .unwrap();
        assert!(
            matches!(a.as_mut().poll(task), Poll::Ready(Err(e)) if e.kind == FailureKind::OutcomeUnknown)
        );
        assert!(
            matches!(b.as_mut().poll(task), Poll::Ready(Err(e)) if e.kind == FailureKind::Other)
        );
        assert!(rx.try_recv().is_err());
    }
}
