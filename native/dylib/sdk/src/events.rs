//! Cordis event modes for trusted images. The host lends a call-bound port.
//! There is no image-side event bus. All dispatch and ordering are host decisions.
pub use crate::scope::{Fiber, Subscription};
use crate::{
    Call, Ctx, Result, Setup, StartResult,
    scope::{Action, Child, Control, ScopeLabel},
    services::{Value, View, decode, encode},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    any::Any,
    cell::Cell,
    marker::PhantomData,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

pub type ServiceFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type Reply = Result<Option<Value>>;
pub type Next<'a> = Box<dyn FnOnce() -> Result<Value> + 'a>;
pub type AsyncNext<'a> = Box<dyn FnOnce() -> ServiceFuture<'a, Result<Value>> + Send + 'a>;
pub type Filter = Box<dyn Fn(&Identity) -> bool + Send + Sync>;
pub type Receiver = Arc<dyn Any + Send + Sync>;
type Dispose = Box<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventShape {
    pub topic: String,
    pub version: String,
    pub mode: String,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}
impl EventShape {
    pub fn of<E: Event>() -> Self {
        Self {
            topic: E::TOPIC.into(),
            version: E::VERSION.into(),
            mode: E::Mode::NAME.into(),
            signature: E::SIGNATURE.into(),
            phase: None,
        }
    }
    pub fn compatible(&self, other: &Self) -> bool {
        self.topic == other.topic
            && self.version == other.version
            && self.mode == other.mode
            && self.signature == other.signature
    }
}

pub trait Event: Sized + 'static {
    type Mode: Mode<Self>;
    type Payload: Serialize + DeserializeOwned + Send + Sync + 'static;
    type Value: Serialize + DeserializeOwned + Send + 'static;
    const TOPIC: &'static str;
    const VERSION: &'static str;
    const SIGNATURE: &'static str;
}
pub enum Emit {}
pub enum Bail {}
pub enum Serial {}
pub enum Parallel {}
pub enum Waterfall {}
pub enum AsyncWaterfall {}
pub trait HookMode {}
impl HookMode for Bail {}
impl HookMode for Serial {}
impl HookMode for Waterfall {}
impl HookMode for AsyncWaterfall {}

#[derive(Default, Debug, Clone, Copy)]
pub struct ListenerOptions {
    pub once: bool,
    pub prepend: bool,
}
#[derive(Default, Debug, Clone, Copy)]
pub struct EventOptions {
    pub once: bool,
    pub prepend: bool,
    pub global: bool,
}
impl From<bool> for EventOptions {
    fn from(prepend: bool) -> Self {
        Self {
            prepend,
            ..Self::default()
        }
    }
}
impl From<ListenerOptions> for EventOptions {
    fn from(value: ListenerOptions) -> Self {
        Self {
            once: value.once,
            prepend: value.prepend,
            global: false,
        }
    }
}

/// Identity passed to filters. No reference to the provider implementation.
pub struct Identity {
    pub owner: &'static str,
    pub scope: String,
    pub revision: u64,
}
impl Identity {
    pub fn component(&self) -> &'static str {
        self.owner
    }
    pub fn scope(&self) -> &str {
        &self.scope
    }
    pub fn activation_revision(&self) -> u64 {
        self.revision
    }
}

#[doc(hidden)]
pub trait Portal: Control {
    fn issuer(&self) -> Option<&str>;
    fn principal(&self) -> Option<&crate::routing::affinity::Principal>;
    fn binding(&self) -> Option<&crate::routing::affinity::Binding>;
    fn instance_id(&self) -> crate::InstanceId;
    fn caller(&self) -> Option<crate::InstanceId>;
    fn revision(&self) -> Option<u64>;
    fn replica(&self) -> usize;
    fn deadline(&self) -> Option<std::time::Instant>;
    fn cancelled(&self) -> bool;
    fn request_id(&self) -> Option<&str>;
    fn tags(&self) -> Option<&crate::view::Tags>;
    fn wait_until(
        &self,
        until: std::time::Instant,
        deadline: Option<std::time::Instant>,
    ) -> ServiceFuture<'_, StartResult>;
    fn limited(&self, timeout: Option<Duration>, bytes: Option<usize>) -> Box<dyn Portal + '_>;
    fn isolated(
        &self,
        shape: crate::services::Shape,
        label: ScopeLabel,
    ) -> Result<Box<dyn Portal + '_>>;
    fn mount(&self, child: Child) -> ServiceFuture<'_, StartResult>;
    fn edit_child(
        &self,
        grant: crate::child::Grant,
        enabled: bool,
    ) -> ServiceFuture<'_, Result<crate::ChildReport>>;
    fn component(&self) -> &'static str;
    fn scope(&self) -> &str;
    fn visible(&self, key: &str) -> Result<bool>;
    fn group(&self, key: &str) -> Result<(&'static str, usize)>;
    fn discovered_names(&self) -> Result<Vec<String>>;
    fn discoverable(&self, key: &str) -> Result<bool>;
    fn service<'a>(
        &'a self,
        key: &'a str,
        method: crate::services::Operation<&'a str>,
        payload: Value,
        options: crate::view::Options,
    ) -> ServiceFuture<'a, crate::routing::Classified<Value>>;
    fn endpoint(&self, event: &EventShape) -> Result<Box<dyn Endpoint + '_>>;
    fn snapshot(&self, event: &EventShape) -> Result<Vec<Box<dyn Endpoint + '_>>>;
    fn register(&self, registration: Registration) -> ServiceFuture<'_, Result<Fiber>>;
    fn filtered(&self, filter: Filter) -> Box<dyn Portal + '_>;
    fn received(&self, receiver: Receiver) -> Box<dyn Portal + '_>;
    fn receiver(&self) -> Option<&(dyn Any + Send + Sync)>;
}
#[doc(hidden)]
pub trait Endpoint: Sync + Send {
    fn component(&self) -> &'static str;
    fn sync(&self, payload: Value, next: Option<Next<'_>>) -> Reply;
    fn run<'a>(&'a self, payload: Value, next: Option<AsyncNext<'a>>) -> ServiceFuture<'a, Reply>;
    fn publish(&self, payload: Value) -> Result<u64>;
    fn subscribe(&self) -> Result<Box<dyn Cursor>>;
}
#[doc(hidden)]
pub trait Handler: Sync + Send {
    fn sync(&self, _: &dyn Portal, _: Value, _: Option<Next<'_>>) -> Reply {
        Err("asynchronous listener invoked synchronously".into())
    }
    fn run<'a, 'n: 'a>(
        &'a self,
        _: &'a dyn Portal,
        _: Value,
        _: Option<AsyncNext<'n>>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async { Err("synchronous listener invoked asynchronously".into()) })
    }
}

#[derive(Default)]
enum Disposition {
    #[default]
    Pending,
    Attached(Dispose),
    Disposed,
}
/// The bound host disposer only holds a weak kernel registration.
#[derive(Default, Clone)]
pub struct ListenerDisposer(Arc<Mutex<Disposition>>);
impl ListenerDisposer {
    pub(crate) fn is_disposed(&self) -> bool {
        matches!(*self.0.lock().unwrap(), Disposition::Disposed)
    }
    pub fn dispose(&self) -> bool {
        let token = std::mem::replace(&mut *self.0.lock().unwrap(), Disposition::Disposed);
        match token {
            Disposition::Pending => true,
            Disposition::Attached(dispose) => dispose(),
            Disposition::Disposed => false,
        }
    }
    #[doc(hidden)]
    pub fn bind(&self, dispose: Dispose) -> StartResult {
        let mut state = self.0.lock().unwrap();
        match *state {
            Disposition::Pending => *state = Disposition::Attached(dispose),
            Disposition::Disposed => {
                drop(state);
                dispose();
            }
            Disposition::Attached(_) => return Err("listener already bound".into()),
        }
        Ok(())
    }
}
#[doc(hidden)]
#[derive(Clone)]
pub struct Registration {
    pub event: EventShape,
    pub options: EventOptions,
    pub handler: Arc<dyn Handler>,
    pub disposer: ListenerDisposer,
}
#[doc(hidden)]
pub trait Mode<E: Event>: Sized + 'static {
    const NAME: &'static str;
    type Input<'a>;
    type Output<'a>;
    fn wrap(f: Listener<E>, layers: crate::view::Layers) -> Arc<dyn Handler>;
}
pub type Input<'a, E> = <<E as Event>::Mode as Mode<E>>::Input<'a>;
pub type Output<'a, E> = <<E as Event>::Mode as Mode<E>>::Output<'a>;
type Listener<E> =
    Box<dyn for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E> + Send + Sync>;
struct ListenerFn<E: Event, M>(Listener<E>, PhantomData<fn() -> M>, crate::view::Layers);

trait Advance {
    fn invoke(&self) -> Result<Value>;
}
impl Advance for Cell<Option<Next<'_>>> {
    fn invoke(&self) -> Result<Value> {
        let next = self.take().ok_or("next() called multiple times")?;
        next()
    }
}
trait AdvanceAsync: Sync {
    fn invoke(&self) -> ServiceFuture<'_, Result<Value>>;
}
impl AdvanceAsync for Mutex<Option<AsyncNext<'_>>> {
    fn invoke(&self) -> ServiceFuture<'_, Result<Value>> {
        match self.lock().unwrap().take() {
            Some(n) => n(),
            None => Box::pin(async { Err("next() called multiple times".into()) }),
        }
    }
}
pub struct Step<'a, E: Event> {
    pub payload: &'a E::Payload,
    next: &'a dyn Advance,
}
impl<E: Event> Step<'_, E> {
    pub fn next(&self) -> Result<E::Value> {
        decode(self.next.invoke()?)
    }
}
pub struct AsyncStep<'a, E: Event> {
    pub payload: &'a E::Payload,
    next: &'a dyn AdvanceAsync,
}
impl<E: Event> AsyncStep<'_, E> {
    pub fn next(&self) -> ServiceFuture<'_, Result<E::Value>> {
        let next = self.next.invoke();
        Box::pin(async move { decode(next.await?) })
    }
}

macro_rules! mode {
    ($kind:ident, $name:literal, $input:ty, $output:ty) => {
        impl<E: Event<Mode = $kind>> Mode<E> for $kind {
            const NAME: &'static str = $name;
            type Input<'a> = $input;
            type Output<'a> = $output;
            fn wrap(f: Listener<E>, layers: crate::view::Layers) -> Arc<dyn Handler> {
                Arc::new(ListenerFn::<E, $kind>(f, PhantomData, layers))
            }
        }
    };
}
mode!(Emit, "emit", E::Payload, StartResult);
mode!(Bail, "bail", E::Payload, Result<Option<E::Value>>);
mode!(
    Parallel,
    "parallel",
    E::Payload,
    ServiceFuture<'a, StartResult>
);
mode!(
    Serial,
    "serial",
    E::Payload,
    ServiceFuture<'a, Result<Option<E::Value>>>
);
mode!(Waterfall, "waterfall", Step<'a, E>, Result<E::Value>);
mode!(
    AsyncWaterfall,
    "waterfall_async",
    AsyncStep<'a, E>,
    ServiceFuture<'a, Result<E::Value>>
);

macro_rules! sync_handler {
    ($kind:ident,|$listener:ident,$ctx:ident,$payload:ident,$next:ident|$body:block) => {
        impl<E: Event<Mode = $kind>> Handler for ListenerFn<E, $kind> {
            fn sync(&self, port: &dyn Portal, v: Value, $next: Option<Next<'_>>) -> Reply {
                let $listener = &self.0;
                let $ctx = Ctx(View::Borrowed(port), PhantomData, self.2.clone());
                let $payload: E::Payload = decode(v)?;
                $body
            }
        }
    };
}
macro_rules! async_handler {
    ($kind:ident,|$listener:ident,$ctx:ident,$payload:ident,$next:ident|$body:block) => {
        impl<E: Event<Mode = $kind>> Handler for ListenerFn<E, $kind> {
            fn run<'a, 'n: 'a>(
                &'a self,
                port: &'a dyn Portal,
                v: Value,
                $next: Option<AsyncNext<'n>>,
            ) -> ServiceFuture<'a, Reply> {
                Box::pin(async move {
                    let $listener = &self.0;
                    let $ctx = Ctx(View::Borrowed(port), PhantomData, self.2.clone());
                    let $payload: E::Payload = decode(v)?;
                    $body
                })
            }
        }
    };
}
sync_handler!(Emit, |f, c, p, _next| {
    f(&c, &p)?;
    Ok(None)
});
sync_handler!(Bail, |f, c, p, _next| {
    f(&c, &p)?.map(encode).transpose()
});
sync_handler!(Waterfall, |f, c, p, next| {
    let next = Cell::new(next);
    let step = Step {
        payload: &p,
        next: &next,
    };
    encode(f(&c, &step)?).map(Some)
});
async_handler!(Parallel, |f, c, p, _next| {
    f(&c, &p).await?;
    Ok(None)
});
async_handler!(Serial, |f, c, p, _next| {
    f(&c, &p).await?.map(encode).transpose()
});
async_handler!(AsyncWaterfall, |f, c, p, next| {
    let next = Mutex::new(next);
    let step = AsyncStep {
        payload: &p,
        next: &next,
    };
    encode(f(&c, &step).await?).map(Some)
});

fn registration<E: Event>(
    opts: impl Into<EventOptions>,
    f: Listener<E>,
    layers: crate::view::Layers,
) -> Registration {
    Registration {
        event: EventShape::of::<E>(),
        options: opts.into(),
        handler: E::Mode::wrap(f, layers),
        disposer: ListenerDisposer::default(),
    }
}

impl Ctx<'_, Setup> {
    pub fn on_with_ctx_options<E: Event>(
        &mut self,
        opts: impl Into<EventOptions>,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Result<ListenerDisposer> {
        let View::Setup(setup, scopes) = &mut self.0 else {
            unreachable!()
        };
        let spec = &setup.description;
        let entry = registration::<E>(opts, Box::new(handler), self.2.clone());
        if !spec
            .observes
            .iter()
            .chain(&spec.hooks)
            .any(|s| s.compatible(&entry.event))
        {
            return Err(format!("undeclared listener {}", E::TOPIC));
        }
        let token = entry.disposer.clone();
        setup
            .batch
            .0
            .push_back((scopes.clone(), Action::Listen(entry)));
        Ok(token)
    }
}
impl Ctx<'_, Call> {
    pub async fn on_with_ctx_options<E: Event>(
        &self,
        opts: impl Into<EventOptions>,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber> {
        self.portal()?
            .register(registration::<E>(opts, Box::new(handler), self.2.clone()))
            .await
    }
}
macro_rules! listen {
    ($phase:ident, $me:ident, ($($recv:tt)*), $tok:ty, ($($async:tt)*), ($($wait:tt)*)) => {
        impl Ctx<'_,$phase>{
            pub $($async)* fn on<E:Event>($($recv)*,
                handler:impl for<'a> Fn(&'a Input<'a,E>)->Output<'a,E>+Send+Sync+'static
            )->Result<$tok>{
                $me.on_with_options::<E>(EventOptions::default(),handler)$($wait)*
            }
            pub $($async)* fn once<E:Event>($($recv)*,
                handler:impl for<'a> Fn(&'a Input<'a,E>)->Output<'a,E>+Send+Sync+'static
            )->Result<$tok>{
                $me.on_with_options::<E>(EventOptions{once:true,..Default::default()},handler)$($wait)*
            }
            pub $($async)* fn on_global<E:Event>($($recv)*,
                handler:impl for<'a> Fn(&'a Input<'a,E>)->Output<'a,E>+Send+Sync+'static
            )->Result<$tok>{
                $me.on_with_options::<E>(EventOptions{global:true,..Default::default()},handler)$($wait)*
            }
            pub $($async)* fn on_with_options<E:Event>($($recv)*,opts:impl Into<EventOptions>,
                handler:impl for<'a> Fn(&'a Input<'a,E>)->Output<'a,E>+Send+Sync+'static
            )->Result<$tok>{
                $me.on_with_ctx_options::<E>(opts,move |_,p|handler(p))$($wait)*
            }
            pub $($async)* fn on_with_ctx<E:Event>($($recv)*,
                handler:impl for<'a> Fn(&'a Ctx<'a,Call>,&'a Input<'a,E>)->Output<'a,E>+Send+Sync+'static
            )->Result<$tok>{
                $me.on_with_ctx_options::<E>(EventOptions::default(),handler)$($wait)*
            }
            pub $($async)* fn once_with_ctx<E:Event>($($recv)*,
                handler:impl for<'a> Fn(&'a Ctx<'a,Call>,&'a Input<'a,E>)->Output<'a,E>+Send+Sync+'static
            )->Result<$tok>{
                $me.on_with_ctx_options::<E>(EventOptions{once:true,..Default::default()},handler)$($wait)*
            }
        }
    };
}
listen!(Setup, self, (&mut self), ListenerDisposer, (), ());
listen!(Call,self,(&self),Fiber,(async),(.await));

pub struct Events<'a>(&'a Ctx<'a, Call>);
pub struct Callback<'a, E: Event>(Box<dyn Endpoint + 'a>, PhantomData<fn() -> E>);
impl<'a> Events<'a> {
    pub fn dispatch<E: Event>(&self) -> Result<Vec<Callback<'a, E>>> {
        let host = self.0.portal()?;
        Ok(host
            .snapshot(&EventShape::of::<E>())?
            .into_iter()
            .map(|item| Callback(item, PhantomData))
            .collect())
    }
}
impl<E: Event> Callback<'_, E> {
    pub fn component(&self) -> &'static str {
        self.0.component()
    }
}
impl<E: Event<Mode = Emit>> Callback<'_, E> {
    pub fn emit(&self, p: &E::Payload) -> StartResult {
        self.0.sync(encode(p)?, None)?;
        Ok(())
    }
}
impl<E: Event<Mode = Bail>> Callback<'_, E> {
    pub fn bail(&self, p: &E::Payload) -> Result<Option<E::Value>> {
        self.0.sync(encode(p)?, None)?.map(decode).transpose()
    }
}
impl<E: Event<Mode = Serial>> Callback<'_, E> {
    pub async fn serial(&self, p: &E::Payload) -> Result<Option<E::Value>> {
        self.0.run(encode(p)?, None).await?.map(decode).transpose()
    }
}
impl<E: Event<Mode = Parallel>> Callback<'_, E> {
    pub async fn parallel(&self, p: &E::Payload) -> StartResult {
        self.0.run(encode(p)?, None).await?;
        Ok(())
    }
}
impl<E: Event<Mode = Waterfall>> Callback<'_, E> {
    pub fn waterfall(
        &self,
        p: &E::Payload,
        next: impl FnOnce() -> Result<E::Value>,
    ) -> Result<E::Value> {
        let n = Box::new(move || encode(next()?));
        decode(
            self.0
                .sync(encode(p)?, Some(n))?
                .ok_or("missing waterfall result")?,
        )
    }
}
impl<E: Event<Mode = AsyncWaterfall>> Callback<'_, E> {
    pub async fn waterfall_async<'t>(
        &self,
        p: &E::Payload,
        next: impl FnOnce() -> ServiceFuture<'t, Result<E::Value>> + Send,
    ) -> Result<E::Value> {
        let n: AsyncNext<'_> = Box::new(move || Box::pin(async move { encode(next().await?) }));
        decode(
            self.0
                .run(encode(p)?, Some(n))
                .await?
                .ok_or("missing waterfall result")?,
        )
    }
}

impl Ctx<'_, Call> {
    fn event<E: Event>(&self) -> Result<Callback<'_, E>> {
        Ok(Callback(
            self.portal()?.endpoint(&EventShape::of::<E>())?,
            PhantomData,
        ))
    }
    pub fn events(&self) -> Events<'_> {
        Events(self)
    }
    pub fn component(&self) -> &'static str {
        match &self.0 {
            View::Owner(p, ..) => p.info.instance.component(),
            View::Invalid(component, _) => component.component(),
            _ => self.portal().expect("call").component(),
        }
    }
    pub fn scope(&self) -> Option<&str> {
        Some(match &self.0 {
            View::Owner(p, ..) => p.info.instance.scope(),
            _ => self.portal().ok()?.scope(),
        })
    }
    pub fn receiver_ref(&self) -> Option<&(dyn Any + Send + Sync)> {
        match &self.0 {
            View::Owner(_, value, _) => value.as_deref(),
            _ => self.portal().ok()?.receiver(),
        }
    }
    pub fn receiver<T: 'static>(&self) -> Option<&T> {
        match &self.0 {
            View::Owner(_, value, _) => value.as_deref()?.downcast_ref(),
            _ => self.portal().ok()?.receiver()?.downcast_ref(),
        }
    }
    pub fn with_receiver<T: Send + Sync + 'static>(&self, value: T) -> Ctx<'_, Call> {
        match &self.0 {
            View::Invalid(component, reason) => Ctx(
                View::Invalid(component.clone(), reason.clone()),
                PhantomData,
                self.2.clone(),
            ),
            View::Owner(p, _, scopes) => Ctx(
                View::Owner(p, Some(Arc::new(value)), scopes.clone()),
                PhantomData,
                self.2.clone(),
            ),
            _ => Ctx(
                View::Derived(self.portal().expect("call").received(Arc::new(value))),
                PhantomData,
                self.2.clone(),
            ),
        }
    }
    pub fn filter(
        &self,
        predicate: impl Fn(&Identity) -> bool + Send + Sync + 'static,
    ) -> Ctx<'_, Call> {
        match &self.0 {
            View::Invalid(component, reason) => Ctx(
                View::Invalid(component.clone(), reason.clone()),
                PhantomData,
                self.2.clone(),
            ),
            View::Owner(p, receiver, scopes) => Ctx(
                View::Owner(p, receiver.clone(), scopes.clone()),
                PhantomData,
                self.2.clone(),
            ),
            _ => Ctx(
                View::Derived(self.portal().expect("call").filtered(Box::new(predicate))),
                PhantomData,
                self.2.clone(),
            ),
        }
    }
    pub fn emit<E: Event<Mode = Emit>>(&self, p: &E::Payload) -> StartResult {
        self.event::<E>()?.emit(p)
    }
    pub fn bail<E: Event<Mode = Bail>>(&self, p: &E::Payload) -> Result<Option<E::Value>> {
        self.event::<E>()?.bail(p)
    }
    pub async fn parallel<E: Event<Mode = Parallel>>(&self, p: &E::Payload) -> StartResult {
        self.event::<E>()?.parallel(p).await
    }
    pub async fn serial<E: Event<Mode = Serial>>(
        &self,
        p: &E::Payload,
    ) -> Result<Option<E::Value>> {
        self.event::<E>()?.serial(p).await
    }
    pub fn waterfall<E: Event<Mode = Waterfall>>(
        &self,
        p: &E::Payload,
        next: impl FnOnce() -> Result<E::Value>,
    ) -> Result<E::Value> {
        self.event::<E>()?.waterfall(p, next)
    }
    pub async fn waterfall_async<'t, E: Event<Mode = AsyncWaterfall>>(
        &self,
        p: &E::Payload,
        next: impl FnOnce() -> ServiceFuture<'t, Result<E::Value>> + Send,
    ) -> Result<E::Value> {
        self.event::<E>()?.waterfall_async(p, next).await
    }
    pub fn publish<E: Event<Mode = Emit>>(&self, p: E::Payload) -> Result<u64> {
        self.event::<E>()?.0.publish(encode(p)?)
    }
    pub fn subscribe<E: Event<Mode = Emit>>(&self) -> Result<MessageSubscription<E>> {
        Ok(MessageSubscription(
            self.event::<E>()?.0.subscribe()?,
            PhantomData,
        ))
    }
}
#[doc(hidden)]
pub trait Cursor: Send + Sync {
    fn poll(&mut self) -> Result<Records>;
    fn wait(&mut self, budget: Duration) -> Result<Records>;
    fn wait_async(&mut self) -> ServiceFuture<'_, Result<Records>>;
}
#[doc(hidden)]
pub type Records = (bool, Vec<(u64, u64, &'static str, Value)>);
pub struct MessageSubscription<E: Event>(Box<dyn Cursor>, PhantomData<fn() -> E>);
pub struct MessageBatch<E: Event> {
    pub lagged: bool,
    pub messages: Vec<Message<E>>,
}
pub struct Message<E: Event> {
    pub sequence: u64,
    pub revision: u64,
    pub publisher: &'static str,
    pub payload: Arc<E::Payload>,
}
impl<E: Event> MessageSubscription<E> {
    fn decode(records: Records) -> Result<MessageBatch<E>> {
        let (lagged, records) = records;
        let messages = records
            .into_iter()
            .map(|(sequence, revision, publisher, payload)| {
                Ok(Message {
                    sequence,
                    revision,
                    publisher,
                    payload: Arc::new(decode(payload)?),
                })
            })
            .collect::<Result<_>>()?;
        Ok(MessageBatch { lagged, messages })
    }
    pub fn poll(&mut self) -> Result<MessageBatch<E>> {
        Self::decode(self.0.poll()?)
    }
    pub fn wait(&mut self, budget: Duration) -> Result<MessageBatch<E>> {
        Self::decode(self.0.wait(budget)?)
    }
    pub async fn wait_async(&mut self) -> Result<MessageBatch<E>> {
        Self::decode(self.0.wait_async().await?)
    }
}
