use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread::Scope;
use std::time::{Duration, Instant};

use aios_kernel::CallContext;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ports::observe_model_call;
use crate::{
    Cancelled, ContextModelRoute, DelegatedIdentity, HookContext, Inference, InferenceResult,
    Message, Model, ModelCallEvent, ModelRequest, ModelRequestKind, ModelTransportGate,
    ModelTransportHooks, ModelTransportRequest, Result, ToolCall, ToolExecution, ToolSpec, slot,
};

slot!(Delegation, "agent.delegate", DelegationRuntime);

pub(crate) const COMPONENT: &str = "agent-delegation";
const POLL: Duration = Duration::from_millis(25);
const RPC_RESERVE: Duration = Duration::from_millis(250);
const MAX_CHILDREN: usize = 8;
const MAX_CONCURRENT_CHILDREN: usize = 4;
const MAX_STEPS: usize = 8;
const MAX_TOOL_CALLS: usize = 16;

#[derive(Default)]
pub struct DelegationRuntime {
    sequence: AtomicU64,
    running: AtomicUsize,
}

impl DelegationRuntime {
    fn admit(&self) -> Result<RunningChild<'_>> {
        self.running
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_CONCURRENT_CHILDREN).then_some(current + 1)
            })
            .map_err(|_| "Agent reached its concurrent delegated run limit")?;
        Ok(RunningChild(&self.running))
    }

    pub(crate) fn with_model<R>(
        &self,
        ctx: &CallContext<'_>,
        operation: impl FnOnce(&dyn Inference) -> Result<R>,
    ) -> Result<R> {
        ctx.with_dependency::<Model, _>(|model, _| operation(model))?
    }
}

struct RunningChild<'a>(&'a AtomicUsize);

impl Drop for RunningChild<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct ChildRequest {
    session_key: String,
    message: String,
    system_prompt: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    idempotency_key: Option<String>,
    #[serde(default)]
    disable_tools: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitRequest {
    run_id: String,
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildTarget {
    session_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRequest {
    session_key: String,
    limit: Option<usize>,
}

enum Event {
    Tool(ToolCall, SyncSender<Result<ToolExecution>>),
    Transform(Box<TransportEvent>, SyncSender<Result<Option<Value>>>),
    Finished(Result<Vec<Message>>),
}

struct TransportEvent {
    route: ContextModelRoute,
    kind: ModelRequestKind,
    payload: Value,
    messages: Option<Vec<Message>>,
    token_budget: Option<u64>,
}

pub(crate) type ChildTransportGate<'a> =
    dyn Fn(&HookContext, &ModelTransportRequest<'_>, &Cancelled<'_>) -> Result<Option<Value>> + 'a;

struct Child {
    request: ChildRequest,
    identity: HookContext,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    events: Receiver<Event>,
    finished: Option<Result<Vec<Message>>>,
    deleted: bool,
}

/// An invocation holds child capabilities until all accepted work settles.
pub(crate) struct DelegationScope<'scope, 'env: 'scope> {
    runtime: &'scope DelegationRuntime,
    threads: &'scope Scope<'scope, 'env>,
    model: &'scope dyn Inference,
    tools: &'scope [ToolSpec],
    parent: &'scope HookContext,
    observation_host: Option<&'scope CallContext<'scope>>,
    runs: BTreeMap<String, Child>,
}

impl<'scope, 'env: 'scope> DelegationScope<'scope, 'env> {
    pub(crate) fn new(
        runtime: &'scope DelegationRuntime,
        threads: &'scope Scope<'scope, 'env>,
        model: &'scope dyn Inference,
        tools: &'scope [ToolSpec],
        parent: &'scope HookContext,
        observation_host: Option<&'scope CallContext<'scope>>,
    ) -> Self {
        Self {
            runtime,
            threads,
            model,
            tools,
            parent,
            observation_host,
            runs: BTreeMap::new(),
        }
    }

    pub(crate) fn callback(
        &mut self,
        method: &str,
        input: Value,
        remaining: Duration,
        cancelled: &Cancelled<'_>,
        gate: Option<&ChildTransportGate<'_>>,
        mut dispatch: impl FnMut(&HookContext, ToolCall, &Cancelled<'_>) -> Result<ToolExecution>,
    ) -> Result<Value> {
        if cancelled() && method != "delegate.delete" {
            return Err("delegation invocation cancelled".into());
        }
        match method {
            "delegate.run" => self.start(serde_json::from_value(input)?, remaining, gate.is_some()),
            "delegate.wait" | "delegate.progress" => {
                let WaitRequest { run_id, timeout_ms } = serde_json::from_value(input)?;
                let child = self
                    .runs
                    .get_mut(&run_id)
                    .filter(|child| !child.deleted)
                    .ok_or("unknown delegated run in this invocation")?;
                let limit = remaining.saturating_sub(RPC_RESERVE);
                let limit = timeout_ms.map_or(limit, |ms| limit.min(Duration::from_millis(ms)));
                child.wait(
                    limit,
                    method == "delegate.progress",
                    cancelled,
                    gate,
                    &mut dispatch,
                )
            }
            "delegate.messages" => {
                let ReadRequest { session_key, limit } = serde_json::from_value(input)?;
                let child = self.child(&session_key)?;
                let Some(Ok(history)) = &child.finished else {
                    return Err("delegated transcript requires a completed child run".into());
                };
                let limit = limit.unwrap_or(history.len());
                Ok(json!({"messages": &history[history.len().saturating_sub(limit)..]}))
            }
            "delegate.delete" => {
                let ChildTarget { session_key } = serde_json::from_value(input)?;
                let child = self.child(&session_key)?;
                child.dispose(remaining.saturating_sub(RPC_RESERVE))?;
                Ok(Value::Null)
            }
            _ => Err("callback is outside the delegated tool grant".into()),
        }
    }

    fn child(&mut self, session_key: &str) -> Result<&mut Child> {
        self.runs
            .values_mut()
            .find(|child| !child.deleted && child.request.session_key == session_key)
            .ok_or_else(|| "unknown delegated session in this invocation".into())
    }

    fn start(
        &mut self,
        request: ChildRequest,
        remaining: Duration,
        transform: bool,
    ) -> Result<Value> {
        if request.session_key.is_empty()
            || request.session_key.len() > 256
            || request.message.trim().is_empty()
            || request
                .idempotency_key
                .as_ref()
                .is_some_and(|key| key.is_empty() || key.len() > 128)
        {
            return Err("invalid delegated run request".into());
        }
        if let Some((id, existing)) = self.runs.iter().find(|(_, child)| {
            child.request.session_key == request.session_key
                || request
                    .idempotency_key
                    .as_ref()
                    .is_some_and(|key| child.request.idempotency_key.as_ref() == Some(key))
        }) {
            return if request.idempotency_key.is_some()
                && !existing.deleted
                && existing.request == request
            {
                Ok(
                    json!({"runId": id, "sessionKey": request.session_key, "identity": existing.identity}),
                )
            } else {
                Err(
                    "delegated run conflicts with a child already admitted in this invocation"
                        .into(),
                )
            };
        }
        if self.runs.len() >= MAX_CHILDREN {
            return Err("delegation invocation reached its child limit".into());
        }
        let (provider, model) = self
            .model
            .delegated_model()
            .ok_or("model does not support delegated inference")?;
        let reference = format!("{provider}/{model}");
        if request
            .provider
            .as_deref()
            .is_some_and(|name| name != provider)
            || request
                .model
                .as_deref()
                .is_some_and(|name| name != model && name != reference)
        {
            return Err("delegated model is outside the Agent's configured binding".into());
        }
        let timeout = remaining.saturating_sub(RPC_RESERVE);
        if timeout.is_zero() {
            return Err("delegated run admission timed out".into());
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("invalid delegated deadline")?;
        let permit = self.runtime.admit()?;
        let sequence = self.runtime.sequence.fetch_add(1, Ordering::Relaxed);
        let id = format!("aios-child-{sequence}");
        let identity = HookContext {
            session: format!("aios-child:{}:{sequence}", self.parent.turn),
            delegation: Some(DelegatedIdentity {
                parent_session: self.parent.session.clone(),
                run_id: id.clone(),
                session_key: request.session_key.clone(),
            }),
            ..self.parent.clone()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (send, events) = mpsc::sync_channel(1);
        let worker_cancel = cancel.clone();
        let task = request.clone();
        let model = self.model;
        let observation = self.observation_host.map(|host| (host, identity.clone()));
        let tools = if task.disable_tools {
            Vec::new()
        } else {
            self.tools.to_vec()
        };
        std::thread::Builder::new()
            .name("aios-delegated-run".into())
            .spawn_scoped(self.threads, move || {
                let transport = ChildModelTransport {
                    events: &send,
                    transform,
                    observation,
                };
                let result = run_child(
                    model,
                    ChildInput {
                        message: task.message,
                        system_prompt: task.system_prompt.as_deref(),
                        tools: &tools,
                    },
                    deadline,
                    &|| worker_cancel.load(Ordering::Acquire),
                    transport.enabled(),
                    |call, cancelled| dispatch_scoped_tool(&send, call, cancelled),
                );
                drop(permit);
                let _ = send.send(Event::Finished(result));
            })?;
        let reply = json!({"runId": id, "sessionKey": request.session_key, "identity": identity});
        self.runs.insert(
            id,
            Child {
                request,
                identity,
                cancel,
                deadline,
                events,
                finished: None,
                deleted: false,
            },
        );
        Ok(reply)
    }
}

struct ChildModelTransport<'a, 'view> {
    events: &'a SyncSender<Event>,
    transform: bool,
    observation: Option<(&'a CallContext<'view>, HookContext)>,
}

impl ChildModelTransport<'_, '_> {
    fn enabled(&self) -> Option<&ModelTransportGate<'_>> {
        (self.transform || self.observation.is_some()).then_some(self as &ModelTransportGate<'_>)
    }
}

impl ModelTransportHooks for ChildModelTransport<'_, '_> {
    fn modifies_requests(&self) -> bool {
        self.transform
    }

    fn transform(
        &self,
        request: &ModelTransportRequest<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<Option<Value>> {
        if !self.transform {
            return Ok(None);
        }
        dispatch_scoped_transform(self.events, request, cancelled)
    }

    fn watches_calls(&self) -> bool {
        self.observation.is_some()
    }

    fn observe(&self, event: &ModelCallEvent<'_>) {
        if let Some((ctx, identity)) = &self.observation {
            observe_model_call(ctx, identity, event, None);
        }
    }
}

impl Drop for DelegationScope<'_, '_> {
    fn drop(&mut self) {
        for child in self.runs.values() {
            child.cancel.store(true, Ordering::Release);
        }
    }
}

impl Child {
    fn dispose(&mut self, duration: Duration) -> Result<()> {
        self.cancel.store(true, Ordering::Release);
        let deadline = Instant::now()
            .checked_add(duration)
            .ok_or("invalid delegated disposal deadline")?;
        while self.finished.is_none() {
            match self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Event::Tool(_, respond)) => {
                    let _ = respond.send(Err("delegated run cancelled".into()));
                }
                Ok(Event::Transform(_, respond)) => {
                    let _ = respond.send(Err("delegated run cancelled".into()));
                }
                Ok(Event::Finished(result)) => self.finished = Some(result),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    return Err("delegated run did not stop before disposal deadline".into());
                }
            }
        }
        self.deleted = true;
        self.finished = None;
        Ok(())
    }

    fn wait(
        &mut self,
        duration: Duration,
        poll: bool,
        cancelled: &Cancelled<'_>,
        gate: Option<&ChildTransportGate<'_>>,
        dispatch: &mut impl FnMut(&HookContext, ToolCall, &Cancelled<'_>) -> Result<ToolExecution>,
    ) -> Result<Value> {
        let deadline = self.deadline.min(
            Instant::now()
                .checked_add(duration)
                .ok_or("invalid delegated wait deadline")?,
        );
        loop {
            if let Some(result) = &self.finished {
                return Ok(match result {
                    Ok(_) => json!({"status":"ok"}),
                    Err(error) => json!({"status":"error","error":error.to_string()}),
                });
            }
            if cancelled() {
                self.cancel.store(true, Ordering::Release);
                return Err("delegated wait cancelled".into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(json!({"status":"timeout"}));
            }
            let slice = if poll {
                Duration::ZERO
            } else {
                remaining.min(POLL)
            };
            match self.events.recv_timeout(slice) {
                Ok(Event::Tool(call, respond)) => {
                    let result = dispatch(&self.identity, call, &|| {
                        cancelled()
                            || self.cancel.load(Ordering::Acquire)
                            || Instant::now() >= deadline
                    });
                    let _ = respond.send(result);
                }
                Ok(Event::Transform(event, respond)) => {
                    let result = gate
                        .ok_or_else(|| "delegated model request gate is unavailable".into())
                        .and_then(|gate| {
                            gate(
                                &self.identity,
                                &ModelTransportRequest {
                                    route: &event.route,
                                    kind: event.kind,
                                    payload: &event.payload,
                                    messages: event.messages.as_deref(),
                                    token_budget: event.token_budget,
                                },
                                &|| {
                                    cancelled()
                                        || self.cancel.load(Ordering::Acquire)
                                        || Instant::now() >= self.deadline
                                },
                            )
                        });
                    let _ = respond.send(result);
                }
                Ok(Event::Finished(result)) => self.finished = Some(result),
                Err(RecvTimeoutError::Timeout) if poll => return Ok(json!({"status":"running"})),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("delegated run stopped without a result".into());
                }
            }
        }
    }
}

fn dispatch_scoped_tool(
    events: &SyncSender<Event>,
    call: ToolCall,
    cancelled: &Cancelled<'_>,
) -> Result<ToolExecution> {
    let (respond, response) = mpsc::sync_channel(1);
    events
        .send(Event::Tool(call, respond))
        .map_err(|_| "delegation invocation closed")?;
    loop {
        if cancelled() {
            return Err("delegated tool call cancelled or out of time".into());
        }
        match response.recv_timeout(POLL) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err("delegated tool did not settle".into());
            }
        }
    }
}

fn dispatch_scoped_transform(
    events: &SyncSender<Event>,
    request: &ModelTransportRequest<'_>,
    cancelled: &Cancelled<'_>,
) -> Result<Option<Value>> {
    let (respond, response) = mpsc::sync_channel(1);
    events
        .send(Event::Transform(
            Box::new(TransportEvent {
                route: request.route.clone(),
                kind: request.kind,
                payload: request.payload.clone(),
                messages: request.messages.map(<[Message]>::to_vec),
                token_budget: request.token_budget,
            }),
            respond,
        ))
        .map_err(|_| "delegation invocation closed")?;
    loop {
        if cancelled() {
            return Err("delegated model request cancelled or out of time".into());
        }
        match response.recv_timeout(POLL) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err("delegated model request did not settle".into());
            }
        }
    }
}

pub(crate) struct ChildInput<'a> {
    pub message: String,
    pub system_prompt: Option<&'a str>,
    pub tools: &'a [ToolSpec],
}

pub(crate) fn run_child(
    model: &dyn Inference,
    input: ChildInput<'_>,
    deadline: Instant,
    cancel: &Cancelled<'_>,
    gate: Option<&ModelTransportGate<'_>>,
    mut dispatch: impl FnMut(ToolCall, &Cancelled<'_>) -> Result<ToolExecution>,
) -> Result<Vec<Message>> {
    let ChildInput {
        message,
        system_prompt,
        tools,
    } = input;
    let mut history = vec![Message::User(message)];
    let mut context = Vec::new();
    let mut seen = BTreeSet::new();
    let cancelled = || cancel() || Instant::now() >= deadline;
    for _ in 0..MAX_STEPS {
        if cancelled() {
            return Err("delegated run cancelled or out of time".into());
        }
        let request = ModelRequest {
            messages: history.clone(),
            tools: tools.to_vec(),
            context: std::mem::take(&mut context),
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let reply = match gate {
            Some(gate) => model.infer_delegated_with_transport_gate(
                request,
                system_prompt,
                remaining,
                &cancelled,
                gate,
            ),
            None => model.infer_delegated(request, system_prompt, remaining, &cancelled),
        }?;
        if cancelled() {
            return Err("delegated run cancelled or out of time".into());
        }
        match reply {
            InferenceResult::Answer(answer) => {
                history.push(Message::Assistant(answer));
                return Ok(history);
            }
            InferenceResult::Calls(calls) => {
                if calls.is_empty() || seen.len().saturating_add(calls.len()) > MAX_TOOL_CALLS {
                    return Err("invalid batch or tool-call limit in delegated run".into());
                }
                for call in &calls {
                    if call.id.is_empty()
                        || !seen.insert(call.id.clone())
                        || !call.arguments.is_object()
                        || !tools.iter().any(|tool| tool.name == call.name)
                    {
                        return Err("delegated tool call is invalid or outside its grant".into());
                    }
                }
                history.push(Message::Calls(calls.clone()));
                for call in calls {
                    let id = call.id.clone();
                    if cancelled() {
                        return Err("delegated tool call cancelled or out of time".into());
                    }
                    let execution = dispatch(call, &cancelled)?;
                    context.extend(execution.context);
                    history.push(Message::ToolResult {
                        id,
                        outcome: execution.outcome,
                    });
                }
            }
        }
    }
    Err("delegated run reached its model-step limit".into())
}
