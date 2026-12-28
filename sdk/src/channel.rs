//! Service calls across an authenticated connection. The host chooses the
//! handle, identity and method grant. The kernel still owns all execution
//! permits, queue accounting, replica selection and generation checks.
use crate::{
    CallError, Contract, Result, ScheduleError, ServiceFuture,
    envelope::{
        Body, Envelope, Failure, Outcome, PROTOCOL_VERSION, ReceivedEnvelope, Stage, Value,
    },
    host::{CallOptions, ServiceHandle},
};
mod fault;
pub use fault::ApplicationError;
mod local;
pub use local::LocalGrant;
mod codec;
pub mod events;
pub use codec::{Inbound, ProxyBinding, ServiceCodec};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    task::{Poll, Waker},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// A private host endpoint for async methods whose consumer and provider
/// share a Cordis realm. Bind a separate endpoint for each governed target.
/// Only a one-use reference crosses the pipe. The original arguments, result
/// and exception remain in JS. The remote callback must use the same peer.
#[crate::service(key = "aios.admission", version = "1.0", accessor = "admission", wire)]
pub trait Admission {
    async fn run(&self, ticket: String) -> Result<()>;
}

/// One endpoint identity obtained from the host, never from the incoming JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    source: String,
    scope: String,
    revision: u64,
}
impl Identity {
    pub fn new(source: impl Into<String>, scope: impl Into<String>, revision: u64) -> Result<Self> {
        let value = Self {
            source: source.into(),
            scope: scope.into(),
            revision,
        };
        if value.source.trim().is_empty()
            || value.scope.trim().is_empty()
            || revision > 9_007_199_254_740_991
        {
            return Err("invalid connection identity".into());
        }
        Ok(value)
    }
    fn accepts(&self, frame: &Envelope) -> bool {
        self.source == frame.source
            && self.scope == frame.scope_id
            && self.revision == frame.revision
    }
    fn message(&self, version: String, body: Body) -> Envelope {
        Envelope {
            protocol_version: PROTOCOL_VERSION.into(),
            source: self.source.clone(),
            scope_id: self.scope.clone(),
            revision: self.revision,
            version,
            body,
        }
    }
}

const STARTED: u8 = 1;
const CANCELLED: u8 = 2;

// The plain byte entry never needs to allocate a transport hand-off box.
// Both representations are consumed before the first suspension.
enum Ingress<'a> {
    Bytes(&'a [u8]),
    Decoded(ReceivedEnvelope),
}

impl Ingress<'_> {
    fn unpack(self) -> Result<(Envelope, usize)> {
        match self {
            Self::Bytes(bytes) => Ok((Envelope::decode(bytes)?, bytes.len())),
            Self::Decoded(frame) => {
                let size = frame.wire_len();
                Ok((frame.into_message(), size))
            }
        }
    }
}

struct State {
    request_id: Arc<str>,
    local: Arc<Identity>,
    peer: Arc<Identity>,
    flags: AtomicU8,
    wake: Mutex<Option<Waker>>,
}
/// The generated dispatch code marks entry only after the kernel grants a slot.
#[doc(hidden)]
#[derive(Clone)]
pub struct Invocation(Arc<State>);
impl Invocation {
    pub(crate) fn id(&self) -> &str {
        &self.0.request_id
    }
    pub fn begin(&self) -> Result<()> {
        self.0
            .flags
            .compare_exchange(0, STARTED, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| ScheduleError::Cancelled)?;
        Ok(())
    }
    fn started(&self) -> bool {
        self.0.flags.load(Ordering::Acquire) & STARTED != 0
    }
    pub(crate) fn cancelled(&self) -> bool {
        self.0.flags.load(Ordering::Acquire) & CANCELLED != 0
    }
    fn cancel(&self) {
        self.0.flags.fetch_or(CANCELLED, Ordering::AcqRel);
        let wake = self.0.wake.lock().expect("call waker").take();
        if let Some(waker) = wake {
            waker.wake()
        }
    }
}

#[derive(Default)]
enum Submission {
    #[default]
    Unsent,
    Sent(u64),
    Refused(u64, Box<RemoteError>),
    Multiple,
}

thread_local! {
    static ACTIVE_SUBMISSION: RefCell<Option<Submission>> = const { RefCell::new(None) };
}

impl Submission {
    fn poll<T>(&mut self, run: impl FnOnce() -> Poll<T>) -> Poll<T> {
        // The evidence belongs to this invocation's future. Install it only
        // while polling and restore the outer poll on return or unwinding.
        let previous = ACTIVE_SUBMISSION.replace(Some(std::mem::take(self)));
        let _guard = SubmissionPoll {
            current: self,
            previous,
        };
        run()
    }

    fn submit(token: u64) {
        ACTIVE_SUBMISSION.with_borrow_mut(|active| {
            if let Some(active) = active {
                *active = match active {
                    Self::Unsent => Self::Sent(token),
                    Self::Sent(prior) | Self::Refused(prior, _) if *prior == token => return,
                    _ => Self::Multiple,
                };
            }
        });
    }

    fn refuse(token: u64, receipt: &RemoteError) {
        if receipt.confirmed_not_started() {
            ACTIVE_SUBMISSION.with_borrow_mut(|active| {
                if matches!(active, Some(Self::Sent(prior)) if *prior == token) {
                    *active = Some(Self::Refused(
                        token,
                        Box::new(RemoteError(receipt.0.clone())),
                    ));
                }
            });
        }
    }

    fn complete<T, E>(
        self,
        result: std::result::Result<std::result::Result<T, E>, CallError>,
        routed: bool,
    ) -> std::result::Result<T, E>
    where
        E: From<CallError> + From<crate::ComponentError>,
    {
        match result {
            Ok(value) => value,
            Err(error) if Self::interrupted(&error) => match self {
                Self::Refused(_, receipt) => Err(E::from(receipt as crate::ComponentError)),
                Self::Sent(_) | Self::Multiple => {
                    Err(E::from(crate::ComponentError::from(OutcomeUnknown)))
                }
                Self::Unsent if routed => Err(E::from(crate::ComponentError::from(OutcomeUnknown))),
                Self::Unsent => Err(error.into()),
            },
            Err(error) => Err(error.into()),
        }
    }

    fn interrupted(mut error: &CallError) -> bool {
        while let CallError::NamedService { error: inner, .. } = error {
            error = inner;
        }
        matches!(
            error,
            CallError::Scheduling(ScheduleError::DeadlineExceeded | ScheduleError::Cancelled)
        )
    }
}

struct SubmissionPoll<'a> {
    current: &'a mut Submission,
    previous: Option<Submission>,
}

impl Drop for SubmissionPoll<'_> {
    fn drop(&mut self) {
        *self.current = ACTIVE_SUBMISSION
            .replace(self.previous.take())
            .expect("active submission poll");
    }
}

/// Entry point emitted by the resident SDK for an asynchronous wire handle.
#[doc(hidden)]
pub async fn call_wire_handle<S, T, E>(
    handle: &ServiceHandle<S>,
    options: CallOptions,
    run: impl for<'a> FnOnce(
        &'a S::Api,
        kernel::CallContext<'a>,
    ) -> ServiceFuture<'a, std::result::Result<T, E>>,
) -> std::result::Result<T, E>
where
    S: Contract,
    E: From<CallError> + From<crate::ComponentError>,
{
    let mut submission = Submission::Unsent;
    let mut work = std::pin::pin!(handle.call_async_with(options, run));
    let result = std::future::poll_fn(|cx| submission.poll(|| work.as_mut().poll(cx))).await;
    submission.complete(result, false)
}

/// A transport handler can already be running while its declared dependency
/// is still in a different service queue. The parent invocation wakes its
/// dispatch on cancel. Withdraw only a child which has not started, letting
/// the normal kernel reservation drop release its credit and queue position.
/// After entry the handler owns the slot and observes cancellation via ctx.
#[doc(hidden)]
pub async fn invoke_dependency<S, T, E>(
    ctx: Option<&crate::Ctx<'_, crate::Call>>,
    proxy: &kernel::ServiceProxy<'_, S>,
    bytes: usize,
    run: impl for<'a> FnOnce(
        &'a S::Api,
        kernel::CallContext<'a>,
    ) -> ServiceFuture<'a, std::result::Result<T, E>>,
) -> std::result::Result<T, E>
where
    S: Contract,
    T: Send + 'static,
    E: From<CallError> + From<crate::ComponentError> + Send + 'static,
{
    let parent = ctx.and_then(|c| c.0.envelope::<Invocation>());
    let cancelled = || parent.is_some_and(Invocation::cancelled);
    // Per invocation, never per client or activation. A caller can reuse a
    // client concurrently. The kernel deadline can preempt the adapter's
    // own result (including OutcomeUnknown) on either side of a poll.
    const QUEUED: u8 = 0;
    const ENTERED: u8 = 1;
    const ROUTED: u8 = 2;
    let phase = AtomicU8::new(QUEUED);
    let mut work = std::pin::pin!(proxy.invoke_charged_async(bytes, |api, call| {
        if cancelled() {
            return Box::pin(std::future::ready(Err(CallError::from(
                ScheduleError::Cancelled,
            )
            .into())));
        }
        let selected = call
            .call_attachment::<crate::routing::InstanceId>()
            .is_some()
            || call
                .call_attachment::<crate::affinity::BoundCall>()
                .is_some();
        phase.store(if selected { ROUTED } else { ENTERED }, Ordering::Relaxed);
        run(api, call)
    }));
    let mut submission = Submission::Unsent;
    let result = std::future::poll_fn(|cx| {
        if phase.load(Ordering::Relaxed) == QUEUED && cancelled() {
            return Poll::Ready(Err(CallError::from(ScheduleError::Cancelled)));
        }
        submission.poll(|| work.as_mut().poll(cx))
    })
    .await;
    submission.complete(result, phase.load(Ordering::Relaxed) == ROUTED)
}

/// Implemented by the service macro when its wire option is enabled.
pub trait WireService: Contract {
    /// Parameter counts exclude the receiver and the injected ctx.
    const ARITIES: &'static [(&'static str, u8)] = &[];
    /// Methods that must have a synchronous proxy on a foreign runtime.
    const SYNC_METHODS: &'static [&'static str] = &[];
    #[doc(hidden)]
    const LOOKUP_SIGNATURES: &'static [(&'static str, &'static str)] = &[];
    /// Invoke an already declared import through its generated client. No
    /// provider handle is resolved from a caller-supplied string.
    #[doc(hidden)]
    fn invoke_declared<'a>(
        _ctx: &'a crate::Ctx<'_, crate::Call>,
        _method: &'a str,
        _payload: Value,
    ) -> ServiceFuture<'a, Result<Value>> {
        Box::pin(async { Err("no method codec for this service".into()) })
    }
    #[doc(hidden)]
    fn dispatch<'a>(
        handle: &'a ServiceHandle<Self>,
        method: &'a str,
        payload: Value,
        options: CallOptions,
        invocation: Invocation,
    ) -> ServiceFuture<'a, Result<Value>>;
}

/// A resident proxy for an in-process, unloadable implementation. Only the
/// resident host receives the borrowed ctx. Nested calls must go through it.
pub trait LocalDispatch: Send + Sync + 'static {
    fn invoke<'a>(
        &'a self,
        ctx: &'a crate::Ctx<'_, crate::Call>,
        service: &'static str,
        method: &'static str,
        payload: Value,
    ) -> ServiceFuture<'a, Result<Value>>;
}

/// Adapter selection for a previously declared typed service dependency.
#[doc(hidden)]
pub enum LocalTarget<'a> {
    Default,
    Named(&'static str),
    At(&'static str, &'a crate::routing::InstanceId),
    Bound(&'static str, &'a crate::affinity::Binding),
}

/// Generated only for fully asynchronous wire contracts.
pub trait LocalService: WireService {
    const AFFINITY_METHODS: &'static [&'static str] = &[];
    /// Extra compatibility check for an implementation compiled from the
    /// same Rust contract. Never add these spellings to a Cordis envelope.
    const SIGNATURES: &'static [(&'static str, &'static str)];
    #[doc(hidden)]
    fn call_dependency<'a>(
        ctx: &'a crate::Ctx<'_, crate::Call>,
        method: &'a str,
        payload: Value,
    ) -> ServiceFuture<'a, Result<Value>>;
    #[doc(hidden)]
    fn call_selected<'a>(
        ctx: &'a crate::Ctx<'_, crate::Call>,
        target: LocalTarget<'a>,
        method: &'a str,
        payload: Value,
    ) -> ServiceFuture<'a, Result<Value>> {
        match target {
            LocalTarget::Default => Self::call_dependency(ctx, method, payload),
            _ => Box::pin(async { Err("service does not implement routed dispatch".into()) }),
        }
    }
}

pub struct LocalProxy<S>(
    Arc<dyn LocalDispatch>,
    std::marker::PhantomData<fn() -> S>,
    bool,
);
impl<S: LocalService> LocalProxy<S> {
    pub fn new(target: Arc<dyn LocalDispatch>) -> Self {
        Self(target, std::marker::PhantomData, false)
    }
    /// A local implementation behind an adapter must pass the same admission
    /// check as an ordinary compiled provider.
    #[doc(hidden)]
    pub fn implementation(target: Arc<dyn LocalDispatch>) -> Self {
        Self(target, std::marker::PhantomData, true)
    }
    #[doc(hidden)]
    pub async fn request(
        &self,
        method: &'static str,
        payload: Value,
        source: Option<&crate::Ctx<'_, crate::Call>>,
    ) -> Result<Value> {
        let ctx = source.ok_or("native proxy requires a kernel-issued call context")?;
        if self.2 && S::AFFINITY_METHODS.contains(&method) {
            crate::affinity::require_binding(&ctx.0, S::ID, method)?;
        }
        self.0.invoke(ctx, S::ID.name, method, payload).await
    }
}

#[derive(Default)]
struct Connections {
    requests: BTreeMap<Arc<str>, (String, Invocation)>,
    closed: bool,
    drain: BTreeMap<usize, Waker>,
}
type Pending = Mutex<Connections>;
struct Draining<'a>(&'a Pending, Box<u8>);
impl Draining<'_> {
    fn key(&self) -> usize {
        std::ptr::from_ref(&*self.1).addr()
    }
}
impl Drop for Draining<'_> {
    fn drop(&mut self) {
        let old = self
            .0
            .lock()
            .expect("channel requests")
            .drain
            .remove(&self.key());
        drop(old);
    }
}
struct Registered<'a>(&'a Pending, &'a str);
impl Drop for Registered<'_> {
    fn drop(&mut self) {
        // A completion racing close() must not call an executor under the map lock.
        let (old, wake) = {
            let mut state = self.0.lock().expect("channel requests");
            let old = state.requests.remove(self.1);
            let wake = if state.closed && state.requests.is_empty() {
                std::mem::take(&mut state.drain)
            } else {
                BTreeMap::new()
            };
            (old, wake)
        };
        for waker in wake.into_values() {
            waker.wake()
        }
        if let Some((_, invocation)) = old {
            let waker = invocation.0.wake.lock().expect("call waker").take();
            drop(waker);
        }
    }
}

/// Bind one service on one transport connection. Multiplexing is by
/// requestId. A stale or different peer cannot cancel an outstanding call.
pub struct Endpoint<S: WireService> {
    handle: ServiceHandle<S>,
    alias: Option<String>,
    local: Arc<Identity>,
    peer: Arc<Identity>,
    methods: Vec<&'static str>,
    pending: Pending,
}

impl<S: WireService> Endpoint<S> {
    pub fn bind(
        handle: ServiceHandle<S>,
        local: Identity,
        peer: Identity,
        methods: &[&str],
    ) -> Result<Self> {
        if methods.is_empty() {
            return Err("empty method grant".into());
        }
        let mut grant = Vec::new();
        for verb in methods {
            let name = S::METHODS
                .iter()
                .copied()
                .find(|name| name == verb)
                .ok_or("method not in contract")?;
            if grant.contains(&name) {
                return Err("duplicate method grant".into());
            }
            grant.push(name);
        }
        Ok(Self {
            handle,
            alias: None,
            local: Arc::new(local),
            peer: Arc::new(peer),
            methods: grant,
            pending: Mutex::default(),
        })
    }
    pub fn load(&self) -> Result<Option<kernel::Load>> {
        Ok(self.handle.load()?)
    }
    /// Expose this exact handle under a host-selected wire name. The alias
    /// replaces the local name, it does not grant a second address.
    pub fn wire_name(mut self, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        if name.trim().is_empty() || name.chars().any(char::is_control) {
            return Err("invalid endpoint name".into());
        }
        self.alias = Some(name);
        Ok(self)
    }
    fn name(&self) -> Option<&str> {
        self.alias.as_deref().or(self.handle.key().name)
    }
    /// Export this binding's approved methods for a Cordis host. This is
    /// adapter metadata, never a client-supplied authority or a wire field.
    pub fn grant(&self) -> Value {
        let arity: BTreeMap<_, _> = S::ARITIES
            .iter()
            .copied()
            .filter(|(method, _)| self.methods.contains(method))
            .collect();
        let mut grant = serde_json::json!({
            "key": S::ID.name,
            "version": format!("{}.{}", S::ID.major, S::MINOR),
            "methods": self.methods,
            "arity": arity
        });
        if let Some(name) = self.name() {
            grant["name"] = Value::String(name.to_owned());
        }
        grant
    }
    /// Stop admission and notify all existing invocations, without waiting.
    /// Safe to request from a handler. Await close() from outside the handler.
    pub fn shutdown(&self) -> bool {
        let pending = {
            let mut state = self.pending.lock().expect("channel requests");
            if state.closed {
                return false;
            }
            state.closed = true;
            state
                .requests
                .values()
                .map(|(_, job)| job.clone())
                .collect::<Vec<_>>()
        };
        for invocation in pending {
            invocation.cancel()
        }
        true
    }
    /// Wait for pending receive futures to finish, including callbacks that
    /// have already begun. The transport keeps polling them while draining.
    pub async fn close(&self) {
        self.shutdown();
        let waiter = Draining(&self.pending, Box::new(0));
        std::future::poll_fn(|cx| {
            let waker = cx.waker().clone();
            let mut state = self.pending.lock().expect("channel requests");
            if state.requests.is_empty() {
                return Poll::Ready(());
            }
            let old = state.drain.insert(waiter.key(), waker);
            drop(state);
            drop(old);
            Poll::Pending
        })
        .await;
    }
    /// A cancellation stops queued work. A running handler retains its
    /// permit until the returned future terminates or is destroyed.
    pub fn cancel(&self, frame: &[u8]) -> Result<bool> {
        self.cancel_message(Envelope::decode(frame)?)
    }
    /// Cancel a previously decoded frame. Peer, revision and version are
    /// checked here even if the transport already selected this endpoint.
    pub fn cancel_decoded(&self, frame: ReceivedEnvelope) -> Result<bool> {
        self.cancel_message(frame.into_message())
    }
    fn cancel_message(&self, cancel: Envelope) -> Result<bool> {
        if !self.peer.accepts(&cancel) {
            return Err("unexpected channel peer or revision".into());
        }
        let Body::Cancel { request_id } = cancel.body else {
            return Err("expected cancellation".into());
        };
        let invocation = self
            .pending
            .lock()
            .expect("channel requests")
            .requests
            .get(request_id.as_str())
            .filter(|(version, _)| *version == cancel.version)
            .map(|(_, v)| v.clone());
        if let Some(invocation) = invocation {
            invocation.cancel();
            Ok(true)
        } else {
            Ok(false)
        }
    }
    pub async fn receive(&self, frame: &[u8]) -> Result<Envelope> {
        self.process(Ingress::Bytes(frame), CallOptions::default(), None)
            .await
    }
    /// Product policy can impose a shorter deadline or a host-issued route.
    pub async fn receive_with(&self, frame: &[u8], options: CallOptions) -> Result<Envelope> {
        self.process(Ingress::Bytes(frame), options, None).await
    }
    /// Admit a request that the transport has already decoded for routing.
    /// This shares all binding, method, byte budget and lifecycle checks.
    pub async fn receive_decoded(
        &self,
        frame: ReceivedEnvelope,
        options: CallOptions,
    ) -> Result<Envelope> {
        self.process(Ingress::Decoded(frame), options, None).await
    }
    /// Callbacks must also prove that their parent is currently awaiting
    /// this peer. The host provides that evidence from the outgoing call.
    pub async fn receive_callback(
        &self,
        frame: &[u8],
        options: CallOptions,
        parent: &Parent<'_>,
    ) -> Result<Envelope> {
        let options = self.callback_options(options, parent)?;
        self.process(Ingress::Bytes(frame), options, Some(parent.id))
            .await
    }
    /// Reverse calls require the live parent even for a decoded frame.
    pub async fn receive_callback_decoded(
        &self,
        frame: ReceivedEnvelope,
        options: CallOptions,
        parent: &Parent<'_>,
    ) -> Result<Envelope> {
        let options = self.callback_options(options, parent)?;
        self.process(Ingress::Decoded(frame), options, Some(parent.id))
            .await
    }
    fn callback_options(&self, options: CallOptions, parent: &Parent<'_>) -> Result<CallOptions> {
        if parent.peer != self.peer.as_ref() || parent.local != self.local.as_ref() {
            return Err("wrong callback peer".into());
        }
        Ok(match parent.deadline {
            Some(end) => options.with_deadline(end),
            None => options,
        })
    }
    async fn process(
        &self,
        frame: Ingress<'_>,
        mut options: CallOptions,
        parent: Option<&str>,
    ) -> Result<Envelope> {
        // The grant already owns a stable method name. Drop routing fields,
        // peer strings and the decoded envelope before joining the queue.
        let (request_id, version, method, parent_matches, deadline, payload) = {
            let (req, wire_len) = frame.unpack()?;
            if !self.peer.accepts(&req) {
                return Err("unexpected channel peer or revision".into());
            }
            let supported = req.match_service::<S>().is_ok();
            let Body::Request {
                request_id,
                method,
                name,
                parent_request_id,
                deadline,
                payload,
                ..
            } = req.body
            else {
                return Err("expected request".into());
            };
            let granted = self
                .methods
                .iter()
                .copied()
                .find(|&m| m == method)
                .filter(|_| supported && self.name() == name.as_deref());
            options = options.at_least_bytes(wire_len);
            (
                request_id,
                req.version,
                granted,
                parent_request_id.as_deref() == parent,
                deadline,
                payload,
            )
        };
        let error = |code: &str, stage, started| {
            self.local.message(
                version.clone(),
                Body::Response(Outcome::Error {
                    request_id: request_id.clone(),
                    error: Failure {
                        code: code.into(),
                        message: code.into(),
                        stage,
                        started: Some(started),
                    },
                }),
            )
        };
        let Some(method) = method else {
            return Ok(error("unsupported", Stage::Admission, false));
        };
        if !parent_matches {
            return Ok(error("unknown_parent", Stage::Admission, false));
        }
        if let Some(ms) = deadline {
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
            let Some(remaining) = Duration::from_millis(ms)
                .checked_sub(now)
                .filter(|d| !d.is_zero())
            else {
                return Ok(error("deadline_exceeded", Stage::Admission, false));
            };
            options = options.with_deadline(
                Instant::now()
                    .checked_add(remaining)
                    .ok_or("deadline overflow")?,
            );
        }
        let invocation = Invocation(Arc::new(State {
            request_id: Arc::from(request_id.as_str()),
            local: self.local.clone(),
            peer: self.peer.clone(),
            wake: Default::default(),
            flags: AtomicU8::new(0),
        }));
        {
            let mut pending = self.pending.lock().expect("channel requests");
            if pending.closed {
                return Ok(error("closed", Stage::Admission, false));
            }
            let std::collections::btree_map::Entry::Vacant(entry) =
                pending.requests.entry(invocation.0.request_id.clone())
            else {
                return Ok(error("duplicate", Stage::Admission, false));
            };
            entry.insert((version.clone(), invocation.clone()));
        }
        let _entry = Registered(&self.pending, invocation.id());
        let mut work = S::dispatch(&self.handle, method, payload, options, invocation.clone());
        let result = std::future::poll_fn(|cx| {
            let waker = cx.waker().clone();
            let old = invocation.0.wake.lock().expect("call waker").replace(waker);
            drop(old);
            if invocation.cancelled() && !invocation.started() {
                return Poll::Ready(Err(ScheduleError::Cancelled.into()));
            }
            work.as_mut().poll(cx)
        })
        .await;
        let started = invocation.started();
        if invocation.cancelled() {
            return Ok(error(
                "cancelled",
                if started {
                    Stage::Execution
                } else {
                    Stage::Queue
                },
                started,
            ));
        }
        match result {
            Ok(payload) => Ok(self.local.message(
                version,
                Body::Response(Outcome::Ok {
                    request_id,
                    payload,
                }),
            )),
            Err(e) => {
                if started
                    && let Some(public) = e.downcast_ref::<ApplicationError>()
                    && let Some(failure) = public.failure()
                {
                    return Ok(self.local.message(
                        version,
                        Body::Response(Outcome::Error {
                            request_id,
                            error: failure,
                        }),
                    ));
                }
                // Never expose a plugin exception or a host path in a frame.
                let code = match e.downcast_ref::<CallError>() {
                    Some(CallError::Scheduling(s)) => s.to_string(),
                    Some(_) => "unavailable".to_owned(),
                    _ if started && e.is::<OutcomeUnknown>() => "outcome_unknown".to_owned(),
                    _ if started => "service_error".to_owned(),
                    _ => "invalid_payload".to_owned(),
                };
                let stage = if started {
                    Stage::Execution
                } else if matches!(code.as_str(), "queue_full" | "deadline_exceeded" | "busy") {
                    Stage::Queue
                } else {
                    Stage::Admission
                };
                Ok(error(&code, stage, started))
            }
        }
    }
}

/// A transport callback can pass this borrow on to an authorized reverse call.
/// Its lifetime ends at completion of the originating request.
pub struct Parent<'a> {
    local: &'a Identity,
    peer: &'a Identity,
    id: &'a str,
    token: u64,
    deadline: Option<Instant>,
}

impl Parent<'_> {
    /// The caller's local monotonic deadline. It is valid on this host only.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Record that the transport accepted this request for delivery. The
    /// synchronous transition belongs after queue admission and before any
    /// further suspension. A submission alone gives no execution receipt.
    pub fn mark_submitted(&self) {
        Submission::submit(self.token)
    }
}

/// A duplex transport already bound to an authenticated peer. The parent
/// borrow may be used only while this exchange remains outstanding.
pub trait Exchange: Send + Sync + 'static {
    fn exchange<'a>(
        &'a self,
        request: Envelope,
        parent: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>>;
    /// Nonblocking delivery of a cancellation. Transports that use a scoped
    /// exchange future to tear down the operation can keep the default.
    fn cancel(&self, _frame: Envelope) {}
    /// Drive a borrowed synchronous call on the transport's executor. A
    /// transport that cannot safely pump callbacks must fail before sending.
    fn drive(&self, _work: ServiceFuture<'_, Result<Value>>) -> Result<Value> {
        Err("transport has no synchronous driver".into())
    }
}

struct CancelOnDrop<'a> {
    armed: bool,
    transport: &'a dyn Exchange,
    local: &'a Identity,
    id: &'a str,
    version: &'a str,
}
impl CancelOnDrop<'_> {
    fn notify(&mut self) {
        if std::mem::take(&mut self.armed) {
            let frame = self.local.message(
                self.version.into(),
                Body::Cancel {
                    request_id: self.id.into(),
                },
            );
            // A transport cannot turn cancellation during unwinding into a
            // process abort. The original caller sees its own cancellation.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.transport.cancel(frame)
            }));
        }
    }
}
impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        self.notify()
    }
}

/// A service proxy supplied to ctx.provide. A local call through
/// the proxy is charged to the adapter by the normal kernel call path.
pub struct Remote<S> {
    transport: Arc<dyn Exchange>,
    local: Identity,
    peer: Identity,
    name: Option<String>,
    marker: std::marker::PhantomData<fn() -> S>,
}
impl<S: WireService> Remote<S> {
    pub fn new(local: Identity, peer: Identity, transport: impl Exchange) -> Self {
        Self {
            local,
            peer,
            transport: Arc::new(transport),
            name: None,
            marker: Default::default(),
        }
    }
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }
    #[doc(hidden)]
    pub fn request_sync(
        &self,
        method: &str,
        payload: Value,
        source: Option<&crate::Ctx<'_, crate::Call>>,
    ) -> Result<Value> {
        self.transport
            .drive(Box::pin(self.request(method, payload, source)))
    }
    #[doc(hidden)]
    pub async fn request(
        &self,
        method: &str,
        payload: Value,
        source: Option<&crate::Ctx<'_, crate::Call>>,
    ) -> Result<Value> {
        let parent_deadline = source.and_then(|ctx| ctx.deadline());
        let parent_request_id = source
            .and_then(|ctx| ctx.0.envelope::<Invocation>())
            .filter(|call| *call.0.local == self.local && *call.0.peer == self.peer)
            .map(|call| call.id().to_owned());
        static REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = REQUEST
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |x| x.checked_add(1))
            .map_err(|_| "request ids exhausted")?;
        // Each process owns its counter. The first reverse request on a
        // fresh peer may otherwise have exactly the same id as its parent.
        let mut id = format!("sdk-{n}");
        if parent_request_id.as_deref() == Some(id.as_str()) {
            id.push_str("-callback");
        }
        let deadline = parent_deadline
            .map(|end| -> Result<u64> {
                let remain = end
                    .checked_duration_since(Instant::now())
                    .ok_or(ScheduleError::DeadlineExceeded)?;
                Ok(u64::try_from(
                    (SystemTime::now().duration_since(UNIX_EPOCH)? + remain).as_millis(),
                )?)
            })
            .transpose()?;
        let version = format!("{}.{}", S::ID.major, S::MINOR);
        let request = self.local.message(
            version.clone(),
            Body::Request {
                request_id: id.clone(),
                parent_request_id,
                key: S::ID.name.to_owned(),
                method: method.to_owned(),
                name: self.name.clone(),
                deadline,
                payload,
            },
        );
        request.check_service::<S>()?;
        let parent = Parent {
            local: &self.local,
            peer: &self.peer,
            id: &id,
            token: n,
            deadline: parent_deadline,
        };
        if source.is_some_and(|ctx| ctx.cancelled()) {
            return Err(ScheduleError::Cancelled.into());
        }
        let mut response = self.transport.exchange(request, parent);
        let mut on_drop = CancelOnDrop {
            armed: true,
            transport: &*self.transport,
            local: &self.local,
            id: &id,
            version: &version,
        };
        let result = std::future::poll_fn(|cx| {
            // Send cancellation at most once but do not report completion
            // while the exchange still owns a remote operation.
            if source.is_some_and(|ctx| ctx.cancelled()) {
                on_drop.notify()
            }
            response.as_mut().poll(cx)
        })
        .await;
        on_drop.armed = false;
        let reply = result?;
        if !self.peer.accepts(&reply) || reply.version != version {
            return Err("unexpected response peer or version".into());
        }
        reply.validate()?;
        match reply.body {
            Body::Response(Outcome::Ok {
                request_id,
                payload,
            }) if request_id == id => Ok(payload),
            Body::Response(Outcome::Error { request_id, error }) if request_id == id => {
                if error.code == "outcome_unknown"
                    && error.stage == Stage::Execution
                    && error.started != Some(false)
                {
                    return Err(OutcomeUnknown.into());
                }
                let receipt = RemoteError(error);
                Submission::refuse(n, &receipt);
                Err(Box::new(receipt))
            }
            _ => Err("response mismatch".into()),
        }
    }
}

#[derive(Debug)]
pub struct RemoteError(pub Failure);
impl RemoteError {
    /// Only an explicit negative receipt before execution certifies that
    /// the destination did not start. Contradictory receipts are uncertain.
    pub fn confirmed_not_started(&self) -> bool {
        self.0.started == Some(false) && matches!(self.0.stage, Stage::Admission | Stage::Queue)
    }
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0.code, self.0.message)
    }
}
impl std::error::Error for RemoteError {}

/// An error after handing a request to the writer cannot establish whether
/// the peer committed side effects. Retrying requires application knowledge.
#[derive(Debug)]
pub struct OutcomeUnknown;
impl std::fmt::Display for OutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote execution outcome unknown")
    }
}
impl std::error::Error for OutcomeUnknown {}

#[cfg(test)]
mod submission_tests {
    use super::*;

    fn timed(submission: Submission) -> crate::ComponentError {
        submission
            .complete::<(), crate::ComponentError>(
                Err(ScheduleError::DeadlineExceeded.into()),
                false,
            )
            .unwrap_err()
    }

    #[test]
    fn nested_and_interleaved_calls_keep_transport_evidence_on_their_own_poll() {
        let mut active = Submission::Unsent;
        let _ = active.poll(|| {
            Submission::submit(1);
            let mut nested = Submission::Unsent;
            let _ = nested.poll(|| {
                Submission::submit(2);
                Poll::<()>::Pending
            });
            assert!(matches!(nested, Submission::Sent(2)));
            let mut local = Submission::Unsent;
            let _ = local.poll(|| Poll::Ready(()));
            assert!(matches!(local, Submission::Unsent));
            Poll::<()>::Pending
        });
        let mut unrelated = Submission::Unsent;
        let _ = unrelated.poll(|| Poll::<()>::Pending);
        assert!(timed(unrelated).is::<CallError>());
        assert!(matches!(active, Submission::Sent(1)));
        assert!(ACTIVE_SUBMISSION.with_borrow(Option::is_none));
        let result = std::thread::spawn(move || {
            let _ = active.poll(|| Poll::Ready(()));
            assert!(ACTIVE_SUBMISSION.with_borrow(Option::is_none));
            timed(active)
        })
        .join()
        .unwrap();
        assert!(result.is::<OutcomeUnknown>());
    }

    #[test]
    fn known_non_execution_survives_a_local_timeout_and_requires_the_same_call() {
        let rejected = RemoteError(Failure {
            code: "deadline_exceeded".into(),
            message: "expired before admission".into(),
            stage: Stage::Admission,
            started: Some(false),
        });
        let mut delayed = Submission::Unsent;
        let _ = delayed.poll(|| {
            Submission::submit(7);
            Submission::refuse(8, &rejected);
            Poll::<()>::Pending
        });
        assert!(matches!(delayed, Submission::Sent(7)));
        let _ = delayed.poll(|| {
            Submission::refuse(7, &rejected);
            Poll::Ready(())
        });
        let error = timed(delayed);
        assert!(
            error
                .downcast_ref::<RemoteError>()
                .unwrap()
                .confirmed_not_started()
        );
    }
}
