//! Typed Cordis-style dispatch. All modes share the kernel's component
//! grants, ordered listener slots, cancellation and provider budgets.
use crate::{
    Call, Ctx, EmitError, ListenerDisposer, ListenerOptions, MessageError, Result, Setup,
    StartResult, Topic,
};
use kernel::{Delivery, HookFrame, ServiceFuture, TopicId};
use std::{any::Any, cell::Cell, task::Poll};

/// A contract fixes the dispatch mode and output type for each topic.
pub trait Event: Topic + Sized {
    /// Checked on native image admission, never exported in the ctx envelope.
    const SIGNATURE: &'static str = "";
    type Mode: Mode<Self> + 'static;
    type Value: Send + 'static;
}
pub enum Emit {}
pub enum Bail {}
pub enum Serial {}
pub enum Parallel {}
pub enum Waterfall {}

#[doc(hidden)]
pub trait Mode<E: Event>: Sized {
    /// Whether this delivery can suspend. Independent of the traversal
    /// order of handlers within one dispatch.
    const ASYNC: bool = false;
    type Input<'a>;
    type Output<'a>;
    fn listen(
        ctx: &mut Ctx<'_, Setup>,
        options: ListenerOptions,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Self::Input<'a>) -> Self::Output<'a>
        + Send
        + Sync
        + 'static,
    ) -> std::result::Result<ListenerDisposer, MessageError>;

    #[doc(hidden)]
    fn listen_at(
        ctx: &mut Ctx<'_, Setup>,
        topic: TopicId,
        options: ListenerOptions,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Self::Input<'a>) -> Self::Output<'a>
        + Send
        + Sync
        + 'static,
    ) -> Registration {
        if topic == E::ID {
            Self::listen(ctx, options, handler)
        } else {
            Err(MessageError::Forbidden {
                component: ctx.plugin_instance().component(),
                topic,
            })
        }
    }
}
pub type Input<'a, E> = <<E as Event>::Mode as Mode<E>>::Input<'a>;
pub type Output<'a, E> = <<E as Event>::Mode as Mode<E>>::Output<'a>;
type Handled<E> = std::result::Result<E, EmitError>;

// A transparent next() can return a host scheduling failure from a deeper
// service. Let only those typed decisions pass through the listener boundary
// as values. Application failures and panics still get listener attribution.
fn hook_outcome<T>(outcome: Result<T>) -> Result<Result<T>> {
    match outcome {
        Ok(value) => Ok(Ok(value)),
        Err(e)
            if e.is::<crate::ScheduleError>()
                || matches!(
                    e.downcast_ref::<crate::CallError>(),
                    Some(crate::CallError::Scheduling(_))
                )
                || matches!(
                    e.downcast_ref::<EmitError>(),
                    Some(EmitError::Admission(crate::CallError::Scheduling(_)))
                ) =>
        {
            Ok(Err(e))
        }
        Err(e) => Err(e),
    }
}
type Registration = std::result::Result<ListenerDisposer, MessageError>;
type Listener<E> =
    Box<dyn for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E> + Send + Sync>;

impl<E: Event<Mode = Emit>> Mode<E> for Emit {
    type Input<'a> = E::Payload;
    type Output<'a> = StartResult;
    fn listen(
        ctx: &mut Ctx<'_, Setup>,
        options: ListenerOptions,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a E::Payload) -> StartResult
        + Send
        + Sync
        + 'static,
    ) -> Registration {
        <Self as Mode<E>>::listen_at(ctx, E::ID, options, handler)
    }
    fn listen_at(
        ctx: &mut Ctx<'_, Setup>,
        topic: TopicId,
        options: ListenerOptions,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a E::Payload) -> StartResult
        + Send
        + Sync
        + 'static,
    ) -> Registration {
        ctx.0
            .on_scoped_at::<E>(topic, options, move |c, p| handler(&Ctx(c), p))
    }
}
macro_rules! mode {
    ($mode:ty,$input:ty,$out:ty,$can_suspend:literal) => {
        impl<E: Event<Mode = $mode>> Mode<E> for $mode {
            const ASYNC: bool = $can_suspend;
            type Input<'a> = $input;
            type Output<'a> = $out;
            fn listen(
                ctx: &mut Ctx<'_, Setup>,
                options: ListenerOptions,
                handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Self::Input<'a>) -> Self::Output<'a>
                + Send
                + Sync
                + 'static,
            ) -> Registration {
                <Self as Mode<E>>::listen_at(ctx, E::ID, options, handler)
            }
            fn listen_at(
                ctx: &mut Ctx<'_, Setup>,
                topic: TopicId,
                options: ListenerOptions,
                handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Self::Input<'a>) -> Self::Output<'a>
                + Send
                + Sync
                + 'static,
            ) -> Registration {
                let callback: Listener<E> = Box::new(handler);
                ctx.0.on_dispatch_at::<E>(topic, options, callback)
            }
        }
    };
}
mode!(Bail, E::Payload, Result<Option<E::Value>>, false);
mode!(
    Serial,
    E::Payload,
    ServiceFuture<'a, Result<Option<E::Value>>>,
    true
);
mode!(Parallel, E::Payload, ServiceFuture<'a, StartResult>, true);
mode!(Waterfall, Step<'a, E>, Result<E::Value>, false);

impl Ctx<'_, Setup> {
    /// Accept a boolean prepend flag, ListenerOptions or EventOptions.
    pub fn on_with_options<E: Event>(
        &mut self,
        options: impl Into<EventOptions>,
        handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
    ) -> Registration {
        self.on_with_ctx_options::<E>(options, move |_, arg| handler(arg))
    }
    pub fn on<E: Event>(
        &mut self,
        handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
    ) -> Registration {
        self.on_with_options::<E>(ListenerOptions::default(), handler)
    }
    pub fn once<E: Event>(
        &mut self,
        handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
    ) -> Registration {
        self.on_with_options::<E>(
            ListenerOptions {
                once: true,
                prepend: false,
            },
            handler,
        )
    }
    pub fn on_with_ctx<E: Event>(
        &mut self,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Registration {
        E::Mode::listen(self, ListenerOptions::default(), handler)
    }
    pub fn once_with_ctx<E: Event>(
        &mut self,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Registration {
        E::Mode::listen(
            self,
            ListenerOptions {
                once: true,
                prepend: false,
            },
            handler,
        )
    }
}

/// The continuation is consumed once. Skipping it vetoes inner handlers and
/// the terminal action. Applications can inspect and transform the result.
pub struct Step<'a, E: Event> {
    pub payload: &'a E::Payload,
    next: Cell<Option<&'a mut dyn FnMut() -> Result<E::Value>>>,
}
impl<E: Event> Step<'_, E> {
    pub fn next(&self) -> Result<E::Value> {
        let next = self.next.take().ok_or("next() called multiple times")?;
        next()
    }
}

fn decision<R: 'static>(value: &R) -> bool {
    let dynamic = value as &dyn Any;
    if dynamic.downcast_ref::<bool>() == Some(&false) {
        return false;
    }
    #[cfg(feature = "wire")]
    if matches!(
        dynamic.downcast_ref::<serde_json::Value>(),
        Some(serde_json::Value::Null | serde_json::Value::Bool(false))
    ) {
        return false;
    }
    true
}
impl Ctx<'_, Call> {
    pub fn emit<E: Event<Mode = Emit>>(&self, payload: &E::Payload) -> Handled<()> {
        self.emit_at::<E>(E::ID, payload)
    }
    #[doc(hidden)]
    pub fn emit_at<E: Event<Mode = Emit>>(
        &self,
        topic: TopicId,
        payload: &E::Payload,
    ) -> Handled<()> {
        self.0.emit_at::<E>(topic, payload)
    }
    /// An optional return value represents a decision. Empty strings and zero
    /// are valid decisions. A false boolean, None or null means continue.
    pub fn bail<E: Event<Mode = Bail>>(&self, payload: &E::Payload) -> Handled<Option<E::Value>> {
        self.bail_at::<E>(E::ID, payload)
    }
    #[doc(hidden)]
    pub fn bail_at<E: Event<Mode = Bail>>(
        &self,
        topic: TopicId,
        payload: &E::Payload,
    ) -> Handled<Option<E::Value>> {
        for slot in self.0.dispatch_at::<E>(topic)? {
            if let Some(value) = slot
                .invoke::<Listener<E>, _>(|f, c| f(&Ctx(c), payload))?
                .flatten()
                .filter(decision)
            {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }
    pub async fn serial<E: Event<Mode = Serial>>(
        &self,
        payload: &E::Payload,
    ) -> Handled<Option<E::Value>> {
        self.serial_at::<E>(E::ID, payload).await
    }
    #[doc(hidden)]
    pub async fn serial_at<E: Event<Mode = Serial>>(
        &self,
        topic: TopicId,
        payload: &E::Payload,
    ) -> Handled<Option<E::Value>> {
        for slot in self.0.dispatch_at::<E>(topic)? {
            if let Some(value) = slot
                .invoke_async::<Listener<E>, _>(payload, |f, c, p| {
                    Box::pin(async move { f(&Ctx(c), p).await })
                })
                .await?
                .flatten()
                .filter(decision)
            {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }
    pub async fn parallel<E: Event<Mode = Parallel>>(&self, payload: &E::Payload) -> Handled<()> {
        self.parallel_at::<E>(E::ID, payload).await
    }
    #[doc(hidden)]
    pub async fn parallel_at<E: Event<Mode = Parallel>>(
        &self,
        topic: TopicId,
        payload: &E::Payload,
    ) -> Handled<()> {
        let mut pending: Vec<_> = self
            .0
            .dispatch_at::<E>(topic)?
            .map(|slot| {
                Some(Box::pin(async move {
                    slot.invoke_async::<Listener<E>, _>(payload, |f, c, p| {
                        Box::pin(async move { f(&Ctx(c), p).await })
                    })
                    .await
                }))
            })
            .collect();
        let mut errors = Vec::new();
        // Poll on the enclosing task, with no detached work or extra runtime.
        // Keep registration indices because completion order can differ.
        std::future::poll_fn(|cx| {
            let mut more = false;
            for (index, job) in pending.iter_mut().enumerate() {
                let Some(future) = job.as_mut() else { continue };
                match future.as_mut().poll(cx) {
                    Poll::Pending => more = true,
                    Poll::Ready(result) => {
                        *job = None;
                        if let Err(err) = result {
                            errors.push((index, err));
                        }
                    }
                }
            }
            if more { Poll::Pending } else { Poll::Ready(()) }
        })
        .await;
        if errors.is_empty() {
            return Ok(());
        }
        errors.sort_unstable_by_key(|e| e.0);
        Err(EmitError::Aggregate(
            errors.into_iter().map(|e| e.1).collect(),
        ))
    }
    pub fn waterfall<E: Event<Mode = Waterfall>>(
        &self,
        payload: &E::Payload,
        terminal: impl FnOnce() -> Result<E::Value>,
    ) -> Result<E::Value> {
        self.waterfall_at::<E>(E::ID, payload, terminal)
    }
    #[doc(hidden)]
    pub fn waterfall_at<E: Event<Mode = Waterfall>>(
        &self,
        topic: TopicId,
        payload: &E::Payload,
        terminal: impl FnOnce() -> Result<E::Value>,
    ) -> Result<E::Value> {
        fn run<'a, E: Event<Mode = Waterfall>, F: FnOnce() -> Result<E::Value>>(
            slots: &mut impl Iterator<Item = Delivery<'a, E>>,
            payload: &E::Payload,
            terminal: &mut Option<F>,
            parent: Option<&HookFrame<'_>>,
        ) -> Result<E::Value> {
            while let Some(slot) = slots.next() {
                let result = slot.invoke_in::<Listener<E>, _>(parent, |handler, c, here| {
                    let mut next = || run::<E, F>(slots, payload, terminal, Some(here));
                    let step = Step {
                        payload,
                        next: Cell::new(Some(&mut next)),
                    };
                    hook_outcome(handler(&Ctx(c), &step))
                })?;
                if let Some(result) = result {
                    return result;
                }
            }
            terminal.take().ok_or("next() called multiple times")?()
        }
        run::<E, _>(
            &mut self.0.dispatch_at::<E>(topic)?,
            payload,
            &mut Some(terminal),
            None,
        )
    }

    /// Only notifications may be buffered. A decision cannot be downgraded
    /// into a fire-and-forget publication.
    /// ```compile_fail,E0271
    /// use plugin_sdk::prelude::*;
    /// #[event(topic="check", version="1.0", dispatch="bail", payload=String, result=bool)]
    /// struct Check;
    /// fn send(ctx: &Ctx<'_, Call>) {
    ///     let _ = ctx.publish::<Check>("request".into());
    /// }
    /// ```
    pub fn publish<E: Event<Mode = Emit>>(
        &self,
        payload: E::Payload,
    ) -> std::result::Result<u64, MessageError> {
        self.0.publish::<E>(payload)
    }
    pub fn subscribe<E: Event<Mode = Emit>>(
        &self,
    ) -> std::result::Result<kernel::MessageSubscription<E>, MessageError> {
        self.0.subscribe::<E>()
    }
    #[doc(hidden)]
    pub fn publish_at<E: Event<Mode = Emit>>(
        &self,
        topic: TopicId,
        payload: E::Payload,
    ) -> std::result::Result<u64, MessageError> {
        self.0.publish_at::<E>(topic, payload)
    }
    #[doc(hidden)]
    pub fn subscribe_at<E: Event<Mode = Emit>>(
        &self,
        topic: TopicId,
    ) -> std::result::Result<kernel::MessageSubscription<E>, MessageError> {
        self.0.subscribe_at::<E>(topic)
    }
}

pub enum AsyncWaterfall {}
mode!(
    AsyncWaterfall,
    AsyncStep<'a, E>,
    ServiceFuture<'a, Result<E::Value>>,
    true
);

/// A pending next step is dropped with its caller. No detached task owns it.
trait Proceed<R>: Sync {
    fn call(&self) -> ServiceFuture<'_, Result<R>>;
}
struct Continuation<'a, F> {
    factory: std::sync::Mutex<Option<F>>,
    lifetime: std::marker::PhantomData<&'a ()>,
}
impl<F> Continuation<'_, F> {
    fn new(factory: F) -> Self {
        Self {
            factory: std::sync::Mutex::new(Some(factory)),
            lifetime: std::marker::PhantomData,
        }
    }
}
impl<'a, R: Send + 'static, F> Proceed<R> for Continuation<'a, F>
where
    F: FnOnce() -> ServiceFuture<'a, Result<R>> + Send,
{
    fn call(&self) -> ServiceFuture<'_, Result<R>> {
        // The factory may have side effects even before its future is
        // polled. Invoke it only on next(), outside the claim lock.
        let next = self.factory.lock().expect("hook continuation").take();
        match next {
            Some(next) => next(),
            None => Box::pin(async { Err("next() called multiple times".into()) }),
        }
    }
}
pub struct AsyncStep<'a, E: Event> {
    pub payload: &'a E::Payload,
    next: &'a dyn Proceed<E::Value>,
}
impl<E: Event> AsyncStep<'_, E> {
    pub fn next(&self) -> ServiceFuture<'_, Result<E::Value>> {
        self.next.call()
    }
}
impl Ctx<'_, Call> {
    /// The contract selects an async waterfall explicitly; sync callers do
    /// not need an executor and cannot accidentally drop an awaitable hook.
    pub async fn waterfall_async<'t, E: Event<Mode = AsyncWaterfall>>(
        &self,
        payload: &E::Payload,
        terminal: impl FnOnce() -> ServiceFuture<'t, Result<E::Value>> + Send,
    ) -> Result<E::Value> {
        self.waterfall_async_at::<E>(E::ID, payload, terminal).await
    }
    #[doc(hidden)]
    pub async fn waterfall_async_at<'t, E: Event<Mode = AsyncWaterfall>>(
        &self,
        topic: TopicId,
        payload: &E::Payload,
        terminal: impl FnOnce() -> ServiceFuture<'t, Result<E::Value>> + Send,
    ) -> Result<E::Value> {
        fn run<
            'a,
            'g: 'a,
            E: Event<Mode = AsyncWaterfall>,
            F: FnOnce() -> Fut + Send + 'a,
            Fut: Future<Output = Result<E::Value>> + Send + 'a,
        >(
            state: &'a mut (std::vec::IntoIter<Delivery<'g, E>>, Option<F>),
            payload: &'a E::Payload,
            parent: Option<&'a HookFrame<'a>>,
        ) -> ServiceFuture<'a, Result<E::Value>> {
            Box::pin(async move {
                while let Some(slot) = state.0.next() {
                    let result = slot
                        .invoke_with::<Listener<E>, _, _>(
                            payload,
                            state,
                            parent,
                            |handler, c, p, s, here| {
                                Box::pin(async move {
                                    let next = Continuation::new(move || {
                                        let state = s;
                                        run::<E, _, _>(state, p, Some(here))
                                    });
                                    let step = AsyncStep {
                                        payload: p,
                                        next: &next,
                                    };
                                    hook_outcome(handler(&Ctx(c), &step).await)
                                })
                            },
                        )
                        .await?;
                    if let Some(value) = result {
                        return value;
                    }
                }
                state.1.take().ok_or("next() called multiple times")?().await
            })
        }
        let slots = self
            .0
            .dispatch_at::<E>(topic)?
            .collect::<Vec<_>>()
            .into_iter();
        run::<E, _, _>(&mut (slots, Some(terminal)), payload, None).await
    }
}

/// Additive equivalent of the Cordis listener options. Existing code using
/// ListenerOptions { once, prepend } remains source-compatible.
#[derive(Default, Clone, Copy, Debug)]
pub struct EventOptions {
    pub global: bool,
    pub once: bool,
    pub prepend: bool,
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
    fn from(opts: ListenerOptions) -> Self {
        Self {
            global: false,
            once: opts.once,
            prepend: opts.prepend,
        }
    }
}
impl Ctx<'_, Setup> {
    pub fn on_global<E: Event>(
        &mut self,
        handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
    ) -> Registration {
        self.on_with_ctx_options::<E>(
            EventOptions {
                global: true,
                ..Default::default()
            },
            move |_, arg| handler(arg),
        )
    }
    pub fn on_with_ctx_options<E: Event>(
        &mut self,
        options: impl Into<EventOptions>,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Registration {
        self.on_with_ctx_options_at::<E>(E::ID, options, handler)
    }
    #[doc(hidden)]
    pub fn on_with_ctx_options_at<E: Event>(
        &mut self,
        topic: TopicId,
        options: impl Into<EventOptions>,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Registration {
        let options = options.into();
        let old = ListenerOptions {
            once: options.once,
            prepend: options.prepend,
        };
        if options.global {
            E::Mode::listen_at(&mut Ctx(self.0.global_listener()), topic, old, handler)
        } else {
            E::Mode::listen_at(self, topic, old, handler)
        }
    }
}

/// Snapshot of authorized callbacks bound to the current event receiver.
/// Every invocation checks the registration and obtains the normal permit.
pub struct Events<'a>(&'a kernel::CallContext<'a>);
pub struct Callback<'a, E: Event>(Delivery<'a, E>);
// The receiver and its destructor must disappear before its implementation.
struct PinnedReceiver {
    value: std::sync::Arc<dyn Any + Send + Sync>,
    _guard: std::sync::Arc<dyn Any + Send + Sync>,
}
impl Ctx<'_, Call> {
    pub fn events(&self) -> Events<'_> {
        Events(&self.0)
    }
    pub fn with_receiver<T: Send + Sync + 'static>(&self, value: T) -> Ctx<'_, Call> {
        Ctx(self.0.with_receiver(value))
    }
    pub fn receiver<T: 'static>(&self) -> Option<&T> {
        self.receiver_ref()?.downcast_ref()
    }
    /// Read the original receiver for dispatching across several known types.
    /// Prefer `receiver::<T>()` for a single receiver type.
    pub fn receiver_ref(&self) -> Option<&(dyn Any + Send + Sync)> {
        let receiver = self.0.receiver_ref()?;
        Some(
            receiver
                .downcast_ref::<PinnedReceiver>()
                .map_or(receiver, |v| v.value.as_ref()),
        )
    }
    #[doc(hidden)]
    pub fn with_pinned_receiver(
        &self,
        value: std::sync::Arc<dyn Any + Send + Sync>,
        guard: std::sync::Arc<dyn Any + Send + Sync>,
    ) -> Ctx<'_, Call> {
        self.with_receiver(PinnedReceiver {
            value,
            _guard: guard,
        })
    }
    pub fn filter(
        &self,
        allow: impl Fn(&kernel::Context) -> bool + Send + Sync + 'static,
    ) -> Ctx<'_, Call> {
        Ctx(self.0.filter(allow))
    }
}
impl<'a> Events<'a> {
    pub fn dispatch<E: Event>(&self) -> Handled<Vec<Callback<'a, E>>> {
        self.dispatch_at::<E>(E::ID)
    }
    #[doc(hidden)]
    pub fn dispatch_at<E: Event>(&self, topic: TopicId) -> Handled<Vec<Callback<'a, E>>> {
        Ok(self.0.dispatch_at::<E>(topic)?.map(Callback).collect())
    }
}
impl<E: Event> Callback<'_, E> {
    pub fn component(&self) -> &'static str {
        self.0.component()
    }
}
impl<E: Event<Mode = Emit>> Callback<'_, E> {
    pub fn emit(&self, payload: &E::Payload) -> Handled<()> {
        self.0.invoke_notification(payload)
    }
}
impl<E: Event<Mode = Bail>> Callback<'_, E> {
    pub fn bail(&self, payload: &E::Payload) -> Handled<Option<E::Value>> {
        Ok(self
            .0
            .invoke::<Listener<E>, _>(|f, c| f(&Ctx(c), payload))?
            .flatten())
    }
}
impl<E: Event<Mode = Serial>> Callback<'_, E> {
    pub async fn serial(&self, payload: &E::Payload) -> Handled<Option<E::Value>> {
        Ok(self
            .0
            .invoke_async::<Listener<E>, _>(payload, |f, c, p| {
                Box::pin(async move { f(&Ctx(c), p).await })
            })
            .await?
            .flatten())
    }
}
impl<E: Event<Mode = Parallel>> Callback<'_, E> {
    pub async fn parallel(&self, payload: &E::Payload) -> Handled<()> {
        self.0
            .invoke_async::<Listener<E>, _>(payload, |f, c, p| {
                Box::pin(async move { f(&Ctx(c), p).await })
            })
            .await?;
        Ok(())
    }
}
impl<E: Event<Mode = Waterfall>> Callback<'_, E> {
    pub fn waterfall(
        &self,
        payload: &E::Payload,
        next: impl FnOnce() -> Result<E::Value>,
    ) -> Result<E::Value> {
        let mut next = Some(next);
        let mut advance = || next.take().ok_or("next() called multiple times")?();
        if let Some(result) = self.0.invoke::<Listener<E>, _>(|handler, c| {
            let step = Step {
                payload,
                next: Cell::new(Some(&mut advance)),
            };
            hook_outcome(handler(&Ctx(c), &step))
        })? {
            result
        } else {
            advance()
        }
    }
}
impl<E: Event<Mode = AsyncWaterfall>> Callback<'_, E> {
    pub async fn waterfall_async<'t>(
        &self,
        payload: &E::Payload,
        next: impl FnOnce() -> ServiceFuture<'t, Result<E::Value>> + Send,
    ) -> Result<E::Value> {
        let mut next = Some(next);
        if let Some(result) = self
            .0
            .invoke_with::<Listener<E>, _, _>(
                payload,
                &mut next,
                None,
                |handler, c, p, state, _| {
                    Box::pin(async move {
                        let next =
                            Continuation::new(state.take().ok_or("next() called multiple times")?);
                        let step = AsyncStep {
                            payload: p,
                            next: &next,
                        };
                        hook_outcome(handler(&Ctx(c), &step).await)
                    })
                },
            )
            .await?
        {
            result
        } else {
            next.take().ok_or("next() called multiple times")?().await
        }
    }
}

impl Ctx<'_, Call> {
    /// Dynamic subscriptions are local registrations, so changes are visible
    /// to new calls and the current dispatch keeps its original recipient set.
    pub async fn on<E: Event>(
        &self,
        handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
    ) -> Result<crate::Fiber> {
        self.on_with_options::<E>(EventOptions::default(), handler)
            .await
    }
    pub async fn once<E: Event>(
        &self,
        handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
    ) -> Result<crate::Fiber> {
        self.on_with_options::<E>(
            EventOptions {
                once: true,
                ..Default::default()
            },
            handler,
        )
        .await
    }
    pub async fn on_global<E: Event>(
        &self,
        handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
    ) -> Result<crate::Fiber> {
        self.on_with_options::<E>(
            EventOptions {
                global: true,
                ..Default::default()
            },
            handler,
        )
        .await
    }
    pub async fn on_with_options<E: Event>(
        &self,
        options: impl Into<EventOptions>,
        handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
    ) -> Result<crate::Fiber> {
        self.on_with_ctx_options::<E>(options, move |_, input| handler(input))
            .await
    }
    pub async fn on_with_ctx<E: Event>(
        &self,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::Fiber> {
        self.on_with_ctx_options::<E>(EventOptions::default(), handler)
            .await
    }
    pub async fn once_with_ctx<E: Event>(
        &self,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::Fiber> {
        self.on_with_ctx_options::<E>(
            EventOptions {
                once: true,
                ..Default::default()
            },
            handler,
        )
        .await
    }
    pub async fn on_with_ctx_options<E: Event>(
        &self,
        options: impl Into<EventOptions>,
        handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::Fiber> {
        let handler = std::sync::Arc::new(handler);
        let options = options.into();
        self.plugin(move |c| {
            let handler = handler.clone();
            c.on_with_ctx_options::<E>(options, move |ctx, input| handler(ctx, input))?;
            Ok(())
        })
        .await
    }
}
