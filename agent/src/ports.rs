#[cfg(feature = "async-turns")]
mod cooperative;
#[cfg(feature = "async-ipc")]
pub(crate) use cooperative::Outbound;
#[cfg(feature = "async-turns")]
pub use cooperative::{
    AsyncHooks, AsyncInference, AsyncTool, AsyncToolView, AsyncTurnLoop, HookSubscriptions,
    NextModel,
};
#[cfg(feature = "async-turns")]
pub(crate) use cooperative::{AsyncPlan, cooperative_bindings};

use std::cell::{Cell, Ref, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use aios_kernel::{CallContext, DependencyMember, Manifest, ServiceContinuation};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::entry::{BackgroundReceipt, BackgroundRequest};
use crate::{
    CompactionInput, CompactionTrigger, ContextEngine, ContextInput, ContextModelRoute,
    ContextOverflow, ContextProjection, Result, SessionView, TurnStatus, slot,
};

slot!(Loop, "loop", dyn TurnLoop);
slot!(Context, "context", dyn ContextBuilder);
slot!(Model, "model", dyn Inference);
slot!(ToolHandler, "tool.handler", dyn ToolProvider);
slot!(ToolExecutor, "tool.executor", dyn ToolDispatcher);
pub type Tool = ToolHandler;
slot!(ToolCatalog, "tool.catalog", dyn ToolListing);
slot!(Hooks, "agent.hooks", dyn HookProvider);
slot!(Policy, "policy", dyn ToolPolicy);
slot!(Approval, "approval", dyn ApprovalProvider);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Message {
    User(String),
    Assistant(String),
    Steering(Vec<ContextFragment>),
    Calls(Vec<ToolCall>),
    ToolResult { id: String, outcome: ToolOutcome },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub data: Value,
    pub failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl ToolOutcome {
    pub fn denied(reason: String) -> Self {
        Self {
            data: Value::String(reason),
            failed: true,
            code: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cooperative_cancel: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<ContextFragment>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRequestKind {
    Turn,
    Compaction,
}

/// The provider payload after encoding and before authorization headers or network I/O.
#[derive(Serialize)]
pub struct ModelTransportRequest<'a> {
    pub route: &'a ContextModelRoute,
    pub kind: ModelRequestKind,
    pub payload: &'a Value,
    pub messages: Option<&'a [Message]>,
    pub token_budget: Option<u64>,
}

pub trait ModelTransportHooks {
    fn modifies_requests(&self) -> bool {
        true
    }

    fn transform(
        &self,
        request: &ModelTransportRequest<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<Option<Value>>;

    fn watches_calls(&self) -> bool {
        false
    }

    fn observe(&self, _event: &ModelCallEvent<'_>) {}
}

pub type ModelTransportGate<'a> = dyn ModelTransportHooks + 'a;

#[derive(Serialize)]
pub struct ModelCall<'a> {
    pub id: &'a str,
    pub route: &'a ContextModelRoute,
    pub kind: ModelRequestKind,
    pub api: &'static str,
    pub transport: &'static str,
    pub token_budget: Option<u64>,
}

#[derive(Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ModelCallEvent<'a> {
    Started {
        call: &'a ModelCall<'a>,
    },
    Ended {
        call: &'a ModelCall<'a>,
        duration_ms: u64,
        request_payload_bytes: usize,
        #[serde(flatten)]
        outcome: ModelCallOutcome,
    },
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ModelCallOutcome {
    Completed,
    Error {
        error_category: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        failure_kind: Option<&'static str>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextFragment {
    pub source: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptEffect {
    #[serde(default)]
    pub context: Vec<String>,
    pub deny: Option<String>,
    #[serde(default)]
    pub cancel: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct FinishEffect {
    #[serde(default)]
    pub feedback: Vec<String>,
    #[serde(default)]
    pub cancel: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FinishDecision {
    Complete,
    Continue(Vec<ContextFragment>),
    ContinueUser(Vec<String>),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum InferenceResult {
    Answer(String),
    Calls(Vec<ToolCall>),
}

pub trait ContextBuilder: Send + Sync {
    /// Listing is nonblocking, either directly or via prepare_async.
    #[cfg(feature = "async-turns")]
    fn cooperative_build(&self) -> bool {
        false
    }

    fn build(&self, history: &[Message], tools: Vec<ToolSpec>) -> Result<ModelRequest>;
}

pub trait Inference: Send + Sync {
    /// Opt in only when the complete operation can yield without blocking the host.
    #[cfg(feature = "async-turns")]
    fn async_inference(&self) -> Option<&dyn AsyncInference> {
        None
    }

    fn prompt_token_budget(&self) -> Option<u64> {
        None
    }

    fn context_model_route(&self) -> Option<ContextModelRoute> {
        None
    }

    fn infer(&self, request: ModelRequest, cancelled: &AtomicBool) -> Result<InferenceResult>;

    fn supports_transport_gate(&self) -> bool {
        false
    }

    fn infer_with_transport_gate(
        &self,
        _request: ModelRequest,
        _cancelled: &AtomicBool,
        _gate: &ModelTransportGate<'_>,
    ) -> Result<InferenceResult> {
        Err("provider request hooks are unsupported by the selected model".into())
    }

    fn delegated_model(&self) -> Option<(&str, &str)> {
        None
    }

    fn infer_delegated(
        &self,
        _request: ModelRequest,
        _system_prompt: Option<&str>,
        _timeout: Duration,
        _cancelled: &Cancelled<'_>,
    ) -> Result<InferenceResult> {
        Err("delegated inference is unsupported by the selected model".into())
    }

    fn infer_delegated_with_transport_gate(
        &self,
        _request: ModelRequest,
        _system_prompt: Option<&str>,
        _timeout: Duration,
        _cancelled: &Cancelled<'_>,
        _gate: &ModelTransportGate<'_>,
    ) -> Result<InferenceResult> {
        Err("provider request hooks are unsupported by the selected delegated model".into())
    }
}

pub trait ToolListing: Send + Sync {
    #[cfg(feature = "async-ipc")]
    #[doc(hidden)]
    fn catalog_lane(&self) -> Option<crate::adapter::WorkerLane> {
        None
    }

    /// This short synchronous step performs no blocking I/O.
    #[cfg(feature = "async-turns")]
    fn cooperative_listing(&self) -> bool {
        false
    }

    #[cfg(feature = "async-turns")]
    fn prepare_async<'a>(
        &'a self,
        identity: &'a HookContext,
        cancelled: &'a AtomicBool,
    ) -> aios_kernel::ServiceFuture<'a, Result<PreparedTools>> {
        Box::pin(async move {
            if !self.cooperative_listing() {
                return Err("tool catalog lost async support".into());
            }
            self.prepare_for_turn(identity, &|| cancelled.load(Ordering::Acquire))
        })
    }

    fn list(&self) -> Result<Vec<ToolSpec>>;

    /// Names reserved in the Agent's assembly, including factories that need a turn.
    fn registered_names(&self) -> Result<Vec<String>> {
        validated_tool_names(self.list()?)
    }

    fn prepare_for_turn(
        &self,
        _identity: &HookContext,
        _cancelled: &Cancelled<'_>,
    ) -> Result<PreparedTools> {
        Ok(PreparedTools::new(self.list()?))
    }

    fn requires_model_context(&self) -> bool {
        false
    }
}

pub struct PreparedTools {
    pub(crate) specs: Vec<ToolSpec>,
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl PreparedTools {
    pub fn new(specs: Vec<ToolSpec>) -> Self {
        Self {
            specs,
            release: None,
        }
    }

    pub fn with_release(mut self, release: impl FnOnce() + Send + 'static) -> Self {
        self.release = Some(Box::new(release));
        self
    }
}

impl Drop for PreparedTools {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

pub type Cancelled<'a> = dyn Fn() -> bool + 'a;

pub trait ToolProvider: Send + Sync {
    /// Opt in only when the complete operation can yield without blocking the host.
    #[cfg(feature = "async-turns")]
    fn async_tool(&self) -> Option<&dyn AsyncTool> {
        None
    }

    fn execute(&self, call: ToolCall, cancelled: &Cancelled<'_>) -> Result<ToolOutcome>;

    /// Whether the handler's context-free entry point can run in a child.
    fn supports_isolated_call(&self) -> bool {
        true
    }

    fn execute_in_turn(
        &self,
        _ctx: &CallContext<'_>,
        invocation: &ToolInvocation<'_>,
        _session: &SessionView<'_>,
        _routing: &TurnToolRouting<'_>,
    ) -> Result<ToolExecution> {
        Ok(ToolExecution {
            outcome: self.execute(invocation.call.clone(), invocation.cancelled)?,
            context: Vec::new(),
        })
    }
}

pub struct ToolExecution {
    pub outcome: ToolOutcome,
    pub context: Vec<ContextFragment>,
}

#[derive(Clone, Copy)]
pub struct ToolInvocation<'a> {
    pub context: &'a HookContext,
    pub call: &'a ToolCall,
    /// The tool definitions from the bindings admitted for this invocation.
    pub tools: &'a [ToolSpec],
    pub cancelled: &'a Cancelled<'a>,
}

/// Captured before the post-tool hook chain, so a protocol adapter can select its
/// post-execution event based on dispatch facts rather than a preceding hook's effect.
#[derive(Clone, Copy)]
pub struct ToolDispatchReport<'a> {
    pub handler_called: bool,
    pub initial: &'a ToolOutcome,
}

pub trait ToolDispatcher: Send + Sync {
    /// Only the built-in direct dispatcher authorizes a straight pass through
    /// to an async handler. Wrapping dispatchers keep their complete sync path.
    #[cfg(feature = "async-turns")]
    fn direct_async(&self) -> bool {
        false
    }

    fn dispatch(
        &self,
        invocation: &ToolInvocation<'_>,
        handler: &mut dyn FnMut() -> Result<ToolOutcome>,
    ) -> Result<ToolOutcome>;
}

pub(crate) struct DirectToolExecutor;

impl ToolDispatcher for DirectToolExecutor {
    #[cfg(feature = "async-turns")]
    fn direct_async(&self) -> bool {
        true
    }

    fn dispatch(
        &self,
        _invocation: &ToolInvocation<'_>,
        handler: &mut dyn FnMut() -> Result<ToolOutcome>,
    ) -> Result<ToolOutcome> {
        handler()
    }
}

pub type ContinueTool<'a> = dyn FnMut(&Cancelled<'_>) -> Result<ToolOutcome> + 'a;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Gate<T> {
    Pass,
    Replace(T),
    Deny(String),
    Ask {
        reason: String,
        replacement: Option<T>,
    },
    AskFrozen {
        reason: String,
        replacement: Option<T>,
    },
    Cancel,
}

#[derive(Deserialize)]
pub struct PreToolEffect {
    pub gate: Gate<Value>,
    #[serde(default)]
    pub context: Vec<String>,
    #[serde(default)]
    pub cancel_call: bool,
}

#[derive(Default, Deserialize)]
pub struct PostToolEffect {
    pub outcome: Option<ToolOutcome>,
    #[serde(default)]
    pub context: Vec<String>,
    #[serde(default)]
    pub cancel: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Observation {
    Step(u32),
    ToolFinished { id: String, failed: bool },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HookContext {
    pub agent: String,
    pub session: String,
    pub epoch: u64,
    pub turn: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegatedIdentity>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DelegatedIdentity {
    pub parent_session: String,
    pub run_id: String,
    /// Alias used by the requesting adapter. This value provides no host authority.
    pub session_key: String,
}

#[derive(Serialize)]
pub struct SessionReset<'a> {
    pub agent: &'a str,
    pub session: &'a str,
    pub epoch: u64,
    pub next_epoch: u64,
    pub history: &'a [Message],
}

/// Observation of a terminal status accepted by the session coordinator.
#[derive(Serialize)]
pub struct TurnEnd<'a> {
    pub identity: &'a HookContext,
    pub status: &'a TurnStatus,
    pub messages: &'a [Message],
    /// Length of the committed prefix at admission.
    pub cursor: usize,
    pub duration_ms: u64,
    pub model_route: Option<&'a ContextModelRoute>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopSource {
    Client,
    Channel,
}

#[derive(Serialize)]
pub struct RunStop<'a> {
    pub source: StopSource,
    pub runs: &'a [HookContext],
}

pub enum PolicyDecision {
    Allow,
    Deny(String),
    Ask(String),
}

pub trait ToolPolicy: Send + Sync {
    /// This short synchronous step performs no blocking I/O.
    #[cfg(feature = "async-turns")]
    fn cooperative_policy(&self) -> bool {
        false
    }

    fn authorize(&self, context: &HookContext, final_call: &ToolCall) -> Result<PolicyDecision>;
}

pub(crate) struct ConfiguredToolPolicy;

impl ToolPolicy for ConfiguredToolPolicy {
    #[cfg(feature = "async-turns")]
    fn cooperative_policy(&self) -> bool {
        true
    }

    fn authorize(&self, _context: &HookContext, _final_call: &ToolCall) -> Result<PolicyDecision> {
        Ok(PolicyDecision::Allow)
    }
}

pub trait ApprovalProvider: Send + Sync {
    fn approve(&self, context: &HookContext, call: &ToolCall, reasons: &[String]) -> Result<bool>;
}

fn authorize_tool(
    ctx: &CallContext<'_>,
    identity: &HookContext,
    call: &ToolCall,
    approvals: Vec<String>,
) -> Result<Option<ToolOutcome>> {
    let decision =
        ctx.with_dependency::<Policy, _>(|policy, _| policy.authorize(identity, call))??;
    resolve_policy(ctx, identity, call, approvals, decision)
}

fn resolve_policy(
    ctx: &CallContext<'_>,
    identity: &HookContext,
    call: &ToolCall,
    mut approvals: Vec<String>,
    decision: PolicyDecision,
) -> Result<Option<ToolOutcome>> {
    match decision {
        PolicyDecision::Allow => {}
        PolicyDecision::Deny(reason) => return Ok(Some(ToolOutcome::denied(reason))),
        PolicyDecision::Ask(reason) => approvals.push(reason),
    }
    if approvals.is_empty() {
        return Ok(None);
    }
    match ctx
        .with_dependency::<Approval, _>(|provider, _| provider.approve(identity, call, &approvals))
    {
        Ok(Ok(true)) => Ok(None),
        Ok(Ok(false)) => Ok(Some(ToolOutcome::denied("approval denied".into()))),
        Err(aios_kernel::CallError::Unavailable(_)) => Ok(Some(ToolOutcome::denied(
            "approval provider unavailable".into(),
        ))),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(error.into()),
    }
}

/// Hooks run in binding order. Only the host interprets decisions or executes tools.
pub trait HookProvider: Send + Sync {
    /// Explicit opt-in. A synchronous hook must never be dropped to select
    /// an asynchronous turn.
    #[cfg(feature = "async-turns")]
    fn async_hooks(&self) -> Option<&dyn AsyncHooks> {
        None
    }

    /// Keep existing Rust wrappers active. Adapters that know the exact
    /// registrations can avoid holding their service slot across an unrelated
    /// continuation (for example, a guard that also exports the tool).
    fn wraps_model(&self) -> bool {
        true
    }

    fn wraps_tool(&self) -> bool {
        true
    }

    fn transforms_model_transport(&self) -> bool {
        false
    }

    fn before_model_transport(
        &self,
        _context: &HookContext,
        _request: &ModelTransportRequest<'_>,
        _cancelled: &Cancelled<'_>,
    ) -> Result<Option<Value>> {
        Ok(None)
    }

    fn observes_model_calls(&self) -> bool {
        false
    }

    fn observe_model_call(
        &self,
        _context: &HookContext,
        _event: &ModelCallEvent<'_>,
    ) -> Result<()> {
        Ok(())
    }

    fn observes_session_reset(&self) -> bool {
        false
    }

    fn before_session_reset(&self, _event: &SessionReset<'_>) -> Result<()> {
        Ok(())
    }

    fn after_session_reset(&self, _event: &SessionReset<'_>) -> Result<()> {
        Ok(())
    }

    fn observes_turn_end(&self) -> bool {
        false
    }

    fn after_turn_end(&self, _event: &TurnEnd<'_>) -> Result<()> {
        Ok(())
    }

    /// An explicit stop from an entry, independent of the final turn result.
    fn on_run_stop(&self, _event: &RunStop<'_>) -> Result<()> {
        Ok(())
    }

    fn model_context(
        &self,
        _context: &HookContext,
        _session: &SessionView<'_>,
        _cancelled: &Cancelled<'_>,
    ) -> Result<Vec<ContextFragment>> {
        Ok(Vec::new())
    }

    fn before_prompt(
        &self,
        _context: &HookContext,
        _input: &str,
        _history: &[Message],
    ) -> Result<PromptEffect> {
        Ok(PromptEffect::default())
    }

    fn before_finish(
        &self,
        _context: &HookContext,
        _answer: &str,
        _continued: bool,
        _cancelled: &Cancelled<'_>,
    ) -> Result<FinishEffect> {
        Ok(FinishEffect::default())
    }

    fn observe(&self, _context: &HookContext, _event: &Observation) -> Result<()> {
        Ok(())
    }
    fn before_model(
        &self,
        _context: &HookContext,
        _request: &ModelRequest,
    ) -> Result<Gate<ModelRequest>> {
        Ok(Gate::Pass)
    }
    fn around_model(
        &self,
        _context: &HookContext,
        request: ModelRequest,
        next: &mut dyn FnMut(ModelRequest) -> Result<InferenceResult>,
    ) -> Result<InferenceResult> {
        next(request)
    }
    fn before_tool(&self, _context: &HookContext, _call: &ToolCall) -> Result<Gate<Value>> {
        Ok(Gate::Pass)
    }
    fn before_tool_effect(&self, invocation: &ToolInvocation<'_>) -> Result<PreToolEffect> {
        Ok(PreToolEffect {
            gate: self.before_tool(invocation.context, invocation.call)?,
            context: Vec::new(),
            cancel_call: false,
        })
    }
    fn guard_tool(&self, _invocation: &ToolInvocation<'_>) -> Result<Option<ToolOutcome>> {
        Ok(None)
    }
    fn around_tool(
        &self,
        _invocation: &ToolInvocation<'_>,
        next: &mut ContinueTool<'_>,
    ) -> Result<ToolOutcome> {
        next(&|| false)
    }
    fn after_tool(
        &self,
        _context: &HookContext,
        _call: &ToolCall,
        _outcome: &ToolOutcome,
    ) -> Result<Option<ToolOutcome>> {
        Ok(None)
    }

    fn after_tool_effect(
        &self,
        invocation: &ToolInvocation<'_>,
        _dispatch: ToolDispatchReport<'_>,
        outcome: &ToolOutcome,
    ) -> Result<PostToolEffect> {
        Ok(PostToolEffect {
            outcome: self.after_tool(invocation.context, invocation.call, outcome)?,
            ..PostToolEffect::default()
        })
    }
}

pub(crate) fn transform_model_transport(
    ctx: &CallContext<'_>,
    context: &HookContext,
    request: &ModelTransportRequest<'_>,
    cancelled: &Cancelled<'_>,
    parent: Option<&ServiceContinuation<'_>>,
) -> Result<Option<Value>> {
    let mut replacement = None;
    for hook in ctx.dependency_group::<Hooks>("hooks")? {
        let payload = replacement.as_ref().unwrap_or(request.payload);
        let request = ModelTransportRequest {
            payload,
            ..*request
        };
        if let Some(effect) = hook.call_continued(parent, |provider, _| {
            provider.before_model_transport(context, &request, cancelled)
        })?? {
            replacement = Some(effect);
        }
    }
    Ok(replacement)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ModelTransportSubscriptions {
    pub(crate) transforms: bool,
    pub(crate) observes: bool,
}

pub(crate) fn model_transport_subscriptions(
    ctx: &CallContext<'_>,
) -> Result<ModelTransportSubscriptions> {
    let mut subscriptions = ModelTransportSubscriptions::default();
    for hook in ctx.dependency_group::<Hooks>("hooks")? {
        let (transforms, observes) = hook.call(|provider, _| {
            (
                provider.transforms_model_transport(),
                provider.observes_model_calls(),
            )
        })?;
        subscriptions.transforms |= transforms;
        subscriptions.observes |= observes;
    }
    Ok(subscriptions)
}

pub(crate) fn observe_model_call(
    ctx: &CallContext<'_>,
    identity: &HookContext,
    event: &ModelCallEvent<'_>,
    parent: Option<&ServiceContinuation<'_>>,
) {
    let hooks = match ctx.dependency_group::<Hooks>("hooks") {
        Ok(hooks) => hooks,
        Err(error) => {
            eprintln!("Unable to route model call event: {error}");
            return;
        }
    };
    for hook in hooks {
        match hook.call_continued(parent, |provider, _| {
            provider.observe_model_call(identity, event)
        }) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("Model call observer failed: {error}"),
            Err(error) => eprintln!("Model call observer unavailable: {error}"),
        }
    }
}

pub(crate) struct BoundModelTransport<'a, 'view> {
    pub(crate) ctx: &'a CallContext<'view>,
    pub(crate) identity: &'a HookContext,
    pub(crate) subscriptions: ModelTransportSubscriptions,
    pub(crate) parent: Option<&'a ServiceContinuation<'a>>,
}

impl BoundModelTransport<'_, '_> {
    pub(crate) fn enabled(&self) -> Option<&ModelTransportGate<'_>> {
        (self.subscriptions.transforms || self.subscriptions.observes)
            .then_some(self as &ModelTransportGate<'_>)
    }
}

impl ModelTransportHooks for BoundModelTransport<'_, '_> {
    fn modifies_requests(&self) -> bool {
        self.subscriptions.transforms
    }

    fn transform(
        &self,
        request: &ModelTransportRequest<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<Option<Value>> {
        if !self.subscriptions.transforms {
            return Ok(None);
        }
        transform_model_transport(self.ctx, self.identity, request, cancelled, self.parent)
    }

    fn watches_calls(&self) -> bool {
        self.subscriptions.observes
    }

    fn observe(&self, event: &ModelCallEvent<'_>) {
        observe_model_call(self.ctx, self.identity, event, self.parent);
    }
}

pub trait TurnLoop: Send + Sync {
    /// Opt in only when the complete operation can yield without blocking the host.
    #[cfg(feature = "async-turns")]
    fn async_loop(&self) -> Option<&dyn AsyncTurnLoop> {
        None
    }

    fn run(&self, ports: &TurnPorts<'_>, history: &mut Vec<Message>) -> Result<String>;
}

#[derive(Default)]
struct ToolIntents {
    pending: BTreeMap<String, ToolCall>,
    seen: BTreeSet<String>,
}

type ToolBindings = BTreeMap<String, (ToolSpec, Option<&'static str>)>;

/// Access to the handler addresses in the admitted turn's assembly.
pub struct TurnToolRouting<'a> {
    ctx: &'a CallContext<'a>,
    bindings: &'a ToolBindings,
    owner: Option<&'static str>,
}

impl TurnToolRouting<'_> {
    pub(crate) fn start_background(
        &self,
        session: &SessionView<'_>,
        parent: &ToolInvocation<'_>,
        request: BackgroundRequest,
        external: &BTreeSet<String>,
        remaining: Duration,
    ) -> Result<BackgroundReceipt> {
        let tools = self.delegated_specs(&BTreeSet::new(), external)?;
        let bindings: ToolBindings = tools
            .iter()
            .map(|spec| (spec.name.clone(), self.bindings[&spec.name].clone()))
            .collect();
        let (receipt, work) = session.reserve_background(&parent.call.id, &request)?;
        let Some(mut work) = work else {
            return Ok(receipt);
        };
        let identity = receipt.child_identity(parent.context);
        let revision = self.ctx.revision();
        let owner = self.owner;
        let (admitted, admission) = mpsc::sync_channel(0);
        self.ctx.spawn_task("background subagent", move |task| {
            let result = task.with_services(|ctx| -> Result<Vec<Message>> {
                if ctx.revision() != revision {
                    return Err("background delegation could not pin its admission assembly".into());
                }
                let route = TurnToolRouting {
                    ctx: &ctx,
                    bindings: &bindings,
                    owner,
                };
                ctx.with_dependency::<Model, _>(|model, _| {
                    if model.delegated_model().is_none() {
                        return Err("selected model does not support delegation".into());
                    }
                    work.publish(|| admitted.send(()).is_ok())?;
                    let transport = BoundModelTransport {
                        ctx: &ctx,
                        identity: &identity,
                        subscriptions: model_transport_subscriptions(&ctx)?,
                        parent: None,
                    };
                    crate::delegation::run_child(
                        model,
                        crate::delegation::ChildInput {
                            message: request.message,
                            system_prompt: None,
                            tools: &tools,
                        },
                        Instant::now() + Duration::from_secs(45),
                        &|| work.cancelled(),
                        transport.enabled(),
                        |call, cancelled| {
                            route.dispatch_delegated(
                                ToolInvocation {
                                    context: &identity,
                                    call: &call,
                                    tools: &tools,
                                    cancelled,
                                },
                                |_| Err("background delegation has no private parent tools".into()),
                            )
                        },
                    )
                })?
            });
            let status = match result {
                Ok(Ok(mut history)) => match history.pop() {
                    Some(Message::Assistant(answer)) => TurnStatus::Completed(answer),
                    _ => TurnStatus::Failed("background child returned no answer".into()),
                },
                Ok(Err(error)) => TurnStatus::Failed(error.to_string()),
                Err(error) => TurnStatus::Failed(error.to_string()),
            };
            work.finish(status)
        })?;
        admission
            .recv_timeout(remaining.saturating_sub(Duration::from_millis(250)))
            .map_err(|_| "background delegation could not be admitted")?;
        Ok(receipt)
    }

    pub(crate) fn context(&self) -> &CallContext<'_> {
        self.ctx
    }

    pub(crate) fn delegated_specs(
        &self,
        local: &BTreeSet<String>,
        external: &BTreeSet<String>,
    ) -> Result<Vec<ToolSpec>> {
        let mut specs = Vec::new();
        for (name, (spec, binding)) in self.bindings {
            if *binding == self.owner {
                if local.contains(name) {
                    specs.push(spec.clone());
                }
            } else if external.contains(name) {
                let handler = self.handler(*binding)?;
                if !handler.call(|provider, _| provider.supports_isolated_call())? {
                    return Err(format!(
                        "delegated tool {name} requires a session or turn factory"
                    )
                    .into());
                }
                specs.push(spec.clone());
            }
        }
        Ok(specs)
    }

    pub(crate) fn dispatch_delegated(
        &self,
        invocation: ToolInvocation<'_>,
        mut execute_local: impl FnMut(&ToolInvocation<'_>) -> Result<ToolOutcome>,
    ) -> Result<ToolExecution> {
        let (_, binding) = self
            .bindings
            .get(&invocation.call.name)
            .ok_or("delegated tool is not bound in this turn")?;
        let mut context = Vec::new();
        let outcome = run_tool_call(
            self.ctx,
            invocation,
            None,
            |source, input| {
                context.extend(context_fragments(source, input));
            },
            |invocation, called, parent| {
                dispatch_tool(self.ctx, &invocation, called, parent, || {
                    if *binding == self.owner {
                        return execute_local(&invocation);
                    }
                    self.handler(*binding)?
                        .call_continued(parent, |provider, _| {
                            if !provider.supports_isolated_call() {
                                return Err("tool does not support isolated dispatch".into());
                            }
                            provider.execute(invocation.call.clone(), invocation.cancelled)
                        })?
                })
            },
        )?;
        observe_for(
            self.ctx,
            invocation.context,
            &Observation::ToolFinished {
                id: invocation.call.id.clone(),
                failed: outcome.failed,
            },
        );
        Ok(ToolExecution { outcome, context })
    }

    fn handler(
        &self,
        binding: Option<&'static str>,
    ) -> Result<aios_kernel::DependencyMember<'_, Tool>> {
        self.ctx
            .dependency_group::<Tool>("tools")?
            .find(|member| member.key().name == binding)
            .ok_or_else(|| "listed tool has no matching handler binding".into())
    }
}

fn context_fragments(
    source: Option<&str>,
    input: Vec<String>,
) -> impl Iterator<Item = ContextFragment> {
    let source = source.unwrap_or("unnamed").to_owned();
    input.into_iter().map(move |text| ContextFragment {
        source: source.clone(),
        text,
    })
}

fn dispatch_tool(
    ctx: &CallContext<'_>,
    invocation: &ToolInvocation<'_>,
    handler_called: &Cell<bool>,
    parent: Option<&ServiceContinuation<'_>>,
    mut execute: impl FnMut() -> Result<ToolOutcome>,
) -> Result<ToolOutcome> {
    if (invocation.cancelled)() {
        return Ok(ToolOutcome {
            failed: true,
            code: Some("TOOL_CANCELLED".into()),
            data: Value::String("tool cancelled before dispatch".into()),
        });
    }
    ctx.with_continuation::<ToolExecutor, _>(parent, |dispatcher, _| {
        dispatcher.dispatch(invocation, &mut || {
            if handler_called.replace(true) {
                return Err("tool handler requested twice for one admitted invocation".into());
            }
            execute()
        })
    })?
}

/// Both drivers authorize the final arguments, after the same freeze and
/// cancellation checks. A turn cannot silently change an approved request.
#[derive(Default)]
struct ToolEdits {
    approvals: Vec<String>,
    frozen: bool,
}

impl ToolEdits {
    fn apply(
        &mut self,
        call: &mut ToolCall,
        gate: Gate<Value>,
        cancel_call: bool,
        cancel_parent: Option<&AtomicBool>,
    ) -> Result<Option<ToolOutcome>> {
        if cancel_call {
            return Ok(Some(ToolOutcome {
                failed: true,
                code: Some("TOOL_CANCELLED".into()),
                data: Value::String("tool call cancelled before dispatch by a hook".into()),
            }));
        }

        let freeze = matches!(&gate, Gate::AskFrozen { .. });
        let replacement = match gate {
            Gate::Pass => None,
            Gate::Replace(arguments) => Some(arguments),
            Gate::Deny(reason) => return Ok(Some(ToolOutcome::denied(reason))),
            Gate::Ask {
                reason,
                replacement,
            }
            | Gate::AskFrozen {
                reason,
                replacement,
            } => {
                self.approvals.push(reason);
                replacement
            }
            Gate::Cancel => {
                if let Some(cancelled) = cancel_parent {
                    cancelled.store(true, Ordering::Release);
                }
                return Err("turn cancelled by tool hook".into());
            }
        };
        if let Some(arguments) = replacement {
            if self.frozen && call.arguments != arguments {
                let reason = "tool arguments changed after an approval request froze them";
                return Ok(Some(ToolOutcome::denied(reason.into())));
            }
            call.arguments = arguments;
        }
        self.frozen |= freeze;
        Ok(None)
    }
}

fn run_tool_call(
    ctx: &CallContext<'_>,
    invocation: ToolInvocation<'_>,
    cancel_parent: Option<&AtomicBool>,
    mut contribute: impl FnMut(Option<&str>, Vec<String>),
    mut execute: impl FnMut(
        ToolInvocation<'_>,
        &Cell<bool>,
        Option<&ServiceContinuation<'_>>,
    ) -> Result<ToolOutcome>,
) -> Result<ToolOutcome> {
    let mut call = invocation.call.clone();
    let mut edits = ToolEdits::default();
    for hook in ctx.dependency_group::<Hooks>("hooks")? {
        let effect = hook.call(|handler, _| {
            handler.before_tool_effect(&ToolInvocation {
                call: &call,
                ..invocation
            })
        })??;
        contribute(hook.key().name, effect.context);
        if let Some(denial) =
            edits.apply(&mut call, effect.gate, effect.cancel_call, cancel_parent)?
        {
            return Ok(denial);
        }
    }
    if let Some(denial) = authorize_tool(ctx, invocation.context, &call, edits.approvals)? {
        return Ok(denial);
    }
    let invocation = ToolInvocation {
        call: &call,
        ..invocation
    };
    let mut wrappers = Vec::new();
    for hook in ctx.dependency_group::<Hooks>("hooks")? {
        let (guard, wraps) =
            hook.call(|handler, _| (handler.guard_tool(&invocation), handler.wraps_tool()))?;
        if let Some(denial) = guard? {
            if !denial.failed {
                return Err("a tool guard can only deny".into());
            }
            return Ok(denial);
        }
        if wraps {
            wrappers.push(hook);
        }
    }
    let handler_called = Cell::new(false);
    let initial = wrap_tool(
        &mut wrappers.into_iter(),
        invocation,
        None,
        &mut |invoke, parent| execute(invoke, &handler_called, parent),
    )?;
    let dispatch = ToolDispatchReport {
        handler_called: handler_called.get(),
        initial: &initial,
    };
    let mut outcome = initial.clone();
    for hook in ctx.dependency_group::<Hooks>("hooks")? {
        let effect =
            hook.call(|handler, _| handler.after_tool_effect(&invocation, dispatch, &outcome))??;
        if effect.cancel {
            if let Some(cancelled) = cancel_parent {
                cancelled.store(true, Ordering::Release);
            }
            return Err("turn cancelled by tool result hook".into());
        }
        contribute(hook.key().name, effect.context);
        if let Some(replacement) = effect.outcome {
            outcome = replacement;
        }
    }
    Ok(outcome)
}

fn wrap_tool<'a>(
    hooks: &mut impl Iterator<Item = aios_kernel::DependencyMember<'a, Hooks>>,
    invocation: ToolInvocation<'_>,
    parent: Option<&ServiceContinuation<'_>>,
    execute: &mut impl FnMut(
        ToolInvocation<'_>,
        Option<&ServiceContinuation<'_>>,
    ) -> Result<ToolOutcome>,
) -> Result<ToolOutcome> {
    let Some(hook) = hooks.next() else {
        return execute(invocation, parent);
    };
    let mut started = false;
    hook.call_wrapped(parent, |handler, frame| {
        handler.around_tool(&invocation, &mut |local_cancelled| {
            if std::mem::replace(&mut started, true) {
                return Err("hook continuation used twice".into());
            }
            let cancelled = || (invocation.cancelled)() || local_cancelled();
            wrap_tool(
                hooks,
                ToolInvocation {
                    cancelled: &cancelled,
                    ..invocation
                },
                Some(frame),
                execute,
            )
        })
    })?
}

fn observe_for(ctx: &CallContext<'_>, identity: &HookContext, event: &Observation) {
    if let Ok(hooks) = ctx.dependency_group::<Hooks>("hooks") {
        for hook in hooks {
            let _ = hook.call(|handler, _| handler.observe(identity, event));
        }
    }
}

#[derive(Default)]
struct BoundTools {
    bindings: ToolBindings,
    prepared: Vec<PreparedTools>,
}

impl BoundTools {
    fn add(&mut self, binding: Option<&'static str>, mut prepared: PreparedTools) -> Result<()> {
        for spec in std::mem::take(&mut prepared.specs) {
            validate_tool_spec(&spec)?;
            let name = spec.name.clone();
            if self
                .bindings
                .insert(name.clone(), (spec, binding))
                .is_some()
            {
                return Err(format!("duplicate tool name in active bindings: {name}").into());
            }
        }
        self.prepared.push(prepared);
        Ok(())
    }
}

fn validate_tool_spec(spec: &ToolSpec) -> Result<()> {
    if spec
        .timeout_ms
        .is_some_and(|timeout| timeout == 0 || !spec.cooperative_cancel)
    {
        return Err(format!(
            "tool {} advertises a deadline without cooperative cancellation",
            spec.name
        )
        .into());
    }
    Ok(())
}

pub(crate) fn validated_tool_names(specs: Vec<ToolSpec>) -> Result<Vec<String>> {
    specs
        .into_iter()
        .map(|spec| {
            validate_tool_spec(&spec)?;
            Ok(spec.name)
        })
        .collect()
}

pub(crate) fn validate_tool_bindings<'a>(
    members: impl Iterator<Item = DependencyMember<'a, ToolCatalog>>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for member in members {
        for name in member.call(|provider, _| provider.registered_names())?? {
            if !seen.insert(name.clone()) {
                return Err(format!("duplicate tool name in active bindings: {name}").into());
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct FinishState {
    candidate: Option<String>,
    accepted: Option<String>,
    continuations: u32,
}

enum PreparedCall {
    Bound(Option<&'static str>),
    Denied(ToolOutcome),
}

pub struct TurnPorts<'a> {
    #[cfg(feature = "async-turns")]
    pub(crate) async_plan: &'a AsyncPlan,
    // Borrow the Agent's admitted bindings. A Loop can use these operations
    // only during run() and never retains the plugin generation or its code.
    ctx: &'a CallContext<'a>,
    cancelled: &'a AtomicBool,
    identity: &'a HookContext,
    pub(crate) session: SessionView<'a>,
    committed: &'a [Message],
    current: RefCell<Vec<Message>>,
    projected_prefix: RefCell<Option<ContextProjection>>,
    // None means no successful inference. Some(None) means an unlabelled model was used.
    observed_model_route: RefCell<Option<Option<ContextModelRoute>>>,
    hook_context: RefCell<Vec<ContextFragment>>,
    intents: RefCell<ToolIntents>,
    tools: RefCell<Option<BoundTools>>,
    finish: RefCell<FinishState>,
}

/// A Loop drives a call through borrowed ports. Services used by the ports
/// belong to the entry, so changing their implementations keeps the driver.
pub fn loop_manifest(component: &'static str, name: &'static str) -> Manifest {
    Manifest::new(component).provides_named::<Loop>(name, 0)
}

/// The transport translates data into these same operations, for a foreign or native Loop.
impl<'a> TurnPorts<'a> {
    pub(crate) fn new(
        ctx: &'a CallContext<'a>,
        cancelled: &'a AtomicBool,
        identity: &'a HookContext,
        session: SessionView<'a>,
        committed: &'a [Message],
        input: String,
    ) -> Self {
        #[cfg(feature = "async-turns")]
        static SYNC: AsyncPlan = AsyncPlan::EMPTY;
        Self {
            ctx,
            cancelled,
            identity,
            session,
            committed,
            #[cfg(feature = "async-turns")]
            async_plan: &SYNC,
            current: RefCell::new(vec![Message::User(input)]),
            projected_prefix: RefCell::new(None),
            observed_model_route: RefCell::new(None),
            hook_context: RefCell::new(Vec::new()),
            intents: RefCell::new(ToolIntents::default()),
            tools: RefCell::new(None),
            finish: RefCell::new(FinishState::default()),
        }
    }

    pub(crate) fn observed_model_route(&self) -> Option<Option<ContextModelRoute>> {
        self.observed_model_route.take()
    }

    pub(crate) fn prepare_prompt(&self, input: &str, history: &[Message]) -> Result<()> {
        if let Some(reason) = self.apply_prompt_hooks(input, history)? {
            return Err(reason.into());
        }
        Ok(())
    }

    fn apply_prompt_hooks(&self, input: &str, history: &[Message]) -> Result<Option<String>> {
        self.check_cancelled()?;
        let mut context = Vec::new();
        for hook in self.ctx.dependency_group::<Hooks>("hooks")? {
            let effect =
                hook.call(|provider, _| provider.before_prompt(self.identity, input, history))??;
            if effect.cancel {
                self.cancelled.store(true, Ordering::Release);
                return Err("turn cancelled by prompt hook".into());
            }
            if let Some(reason) = effect.deny {
                return Ok(Some(reason));
            }
            context.extend(context_fragments(hook.key().name, effect.context));
        }
        self.hook_context.borrow_mut().extend(context);
        Ok(None)
    }

    fn prepare_steering(&self, inputs: Vec<(usize, String)>) -> Result<Vec<String>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let mut history = self.steering_history();
        let mut approved = Vec::new();
        for (index, input) in inputs {
            if let Some(reason) = self.apply_prompt_hooks(&input, &history)? {
                self.session.reject_steering(index, reason);
            } else {
                history.push(Message::User(input.clone()));
                approved.push(input);
            }
        }
        Ok(approved)
    }

    fn steering_history(&self) -> Vec<Message> {
        let mut history = self.committed.to_vec();
        let current = self.current.borrow();
        history.extend_from_slice(&current);
        self.session.project_inbox(&mut history, &current);
        history
    }

    fn contribute(&self, source: Option<&str>, context: Vec<String>) {
        self.hook_context
            .borrow_mut()
            .extend(context_fragments(source, context));
    }

    pub fn check_cancelled(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("turn cancelled".into());
        }
        Ok(())
    }

    pub fn tool_specs(&self) -> Result<Vec<ToolSpec>> {
        Ok(self
            .bound_tools()?
            .values()
            .map(|(spec, _)| spec.clone())
            .collect())
    }

    fn bound_tools(&self) -> Result<Ref<'_, ToolBindings>> {
        if self.tools.borrow().is_none() {
            let mut bound = BoundTools::default();
            let cancelled = || self.cancelled.load(Ordering::Acquire);
            for member in self.ctx.dependency_group::<ToolCatalog>("catalogs")? {
                let prepared = member
                    .call(|provider, _| provider.prepare_for_turn(self.identity, &cancelled))??;
                bound.add(member.key().name, prepared)?;
            }
            self.tools.replace(Some(bound));
        }
        Ok(Ref::map(self.tools.borrow(), |tools| {
            &tools.as_ref().expect("tool catalog resolved").bindings
        }))
    }

    pub(crate) fn identity(&self) -> &HookContext {
        self.identity
    }

    pub fn request(&self, history: &[Message]) -> Result<ModelRequest> {
        let tools = self.tool_specs()?;
        self.ctx
            .with_dependency::<Context, _>(|context, _| context.build(history, tools))?
    }

    pub fn infer(&self, request: ModelRequest) -> Result<InferenceResult> {
        self.begin_inference()?;
        let engine = self
            .ctx
            .dependency_group::<ContextEngine>("context-engine")?
            .next();
        let recovers_overflow = match &engine {
            Some(binding) => binding.call(|provider, _| provider.recovers_context_overflow())?,
            None => false,
        };
        let result = if recovers_overflow && !self.committed.is_empty() {
            let engine = engine.as_ref().expect("compaction engine");
            match self.model_attempt(request.clone(), Some(engine), false) {
                Err(error) if error.is::<ContextOverflow>() => {
                    let overflow = error
                        .downcast_ref::<ContextOverflow>()
                        .expect("classified overflow");
                    if !self.compact_overflow(engine, overflow)? {
                        return Err(error);
                    }
                    self.projected_prefix.replace(None);
                    self.model_attempt(request, Some(engine), true)?
                }
                attempt => attempt?,
            }
        } else {
            self.model_attempt(request, engine.as_ref(), false)?
        };
        self.accept_inference(result)
    }

    fn check_inference(&self) -> Result<()> {
        self.check_cancelled()?;
        {
            let finish = self.finish.borrow();
            if finish.candidate.is_some() || finish.accepted.is_some() {
                return Err("Loop requested inference beyond its current ending decision".into());
            }
        }
        if !self.intents.borrow().pending.is_empty() {
            return Err(
                "Loop requested further inference before settling the prior tool intents".into(),
            );
        }
        Ok(())
    }

    fn begin_inference(&self) -> Result<()> {
        self.check_inference()?;
        let steering = self.prepare_steering(self.session.take_steering(false)?)?;
        self.session
            .prepare_inbox_projection(self.current.borrow().len(), steering);
        Ok(())
    }

    fn accept_inference(&self, result: InferenceResult) -> Result<InferenceResult> {
        let mut intents = self.intents.borrow_mut();
        if let InferenceResult::Answer(answer) = &result {
            self.finish.borrow_mut().candidate = Some(answer.clone());
            self.current
                .borrow_mut()
                .push(Message::Assistant(answer.clone()));
        }
        if let InferenceResult::Calls(calls) = &result {
            if calls.is_empty()
                || calls
                    .iter()
                    .any(|call| call.id.is_empty() || !intents.seen.insert(call.id.clone()))
            {
                return Err("empty tool-call batch or repeated call identifier".into());
            }
            intents
                .pending
                .extend(calls.iter().map(|call| (call.id.clone(), call.clone())));
            self.current
                .borrow_mut()
                .push(Message::Calls(calls.clone()));
        }
        Ok(result)
    }

    fn model_attempt(
        &self,
        mut request: ModelRequest,
        engine: Option<&DependencyMember<'_, ContextEngine>>,
        after_overflow: bool,
    ) -> Result<InferenceResult> {
        let cancelled = || self.cancelled.load(Ordering::Acquire);
        if let Some(engine) = engine {
            let current = self.current.borrow();
            let mut model_current = current.clone();
            self.session.project_inbox(&mut model_current, &current);
            let tools = self.tool_specs()?;
            let cached = self.projected_prefix.borrow().clone();
            let projected = if let Some(projected) = cached {
                projected
            } else {
                let previous_model_route = self.session.last_model_route()?;
                let transport = self.model_transport()?;
                let (projection, once) = engine.call(|provider, ctx| -> Result<_> {
                    let (token_budget, model_route) =
                        self.ctx.with_dependency::<Model, _>(|model, _| {
                            (model.prompt_token_budget(), model.context_model_route())
                        })?;
                    let projection = provider.project(
                        &ctx,
                        &ContextInput {
                            identity: self.identity,
                            committed: self.committed,
                            cursor: self.committed.len(),
                            current: &model_current,
                            tools: &tools,
                            token_budget,
                            model_route,
                            previous_model_route: previous_model_route.as_ref(),
                            after_overflow,
                            transport_gate: transport.enabled(),
                        },
                        &cancelled,
                    )?;
                    Ok((projection, provider.project_once_per_turn()))
                })??;
                if once {
                    self.projected_prefix.replace(Some(projection.clone()));
                }
                projection
            };
            request.messages = projected.previous;
            request.messages.extend(model_current);
            request.tools = tools;
            request
                .context
                .extend(projected.context.into_iter().map(|text| ContextFragment {
                    source: engine.key().name.unwrap_or("context.engine").to_owned(),
                    text,
                }));
        } else {
            self.session
                .project_inbox(&mut request.messages, &self.current.borrow());
        }
        request
            .context
            .extend(self.hook_context.borrow().iter().cloned());
        for hook in self.ctx.dependency_group::<Hooks>("hooks")? {
            request.context.extend(hook.call(|handler, _| {
                handler.model_context(self.identity, &self.session, &cancelled)
            })??);
        }
        let mut wrappers = Vec::new();
        for hook in self.ctx.dependency_group::<Hooks>("hooks")? {
            let (gate, wraps) = hook.call(|handler, _| {
                (
                    handler.before_model(self.identity, &request),
                    handler.wraps_model(),
                )
            })?;
            self.apply_model_gate(&mut request, gate?)?;
            if wraps {
                wrappers.push(hook);
            }
        }
        // Resolve subscriptions before a wrapper can hold a serial channel.
        let transport = self.model_transport()?;
        self.wrap_model(&mut wrappers.into_iter(), request, &transport)
    }

    fn apply_model_gate(&self, request: &mut ModelRequest, gate: Gate<ModelRequest>) -> Result<()> {
        match gate {
            Gate::Pass => {}
            Gate::Replace(replacement) => *request = replacement,
            Gate::Deny(reason) => return Err(reason.into()),
            Gate::Ask { .. } | Gate::AskFrozen { .. } => {
                return Err("model approval is not a tool approval".into());
            }
            Gate::Cancel => {
                self.cancelled.store(true, Ordering::Release);
                return Err("turn cancelled by model hook".into());
            }
        }
        Ok(())
    }

    fn compact_overflow(
        &self,
        engine: &DependencyMember<'_, ContextEngine>,
        overflow: &ContextOverflow,
    ) -> Result<bool> {
        self.check_cancelled()?;
        let transport = self.model_transport()?;
        engine.call(|provider, ctx| -> Result<bool> {
            let outcome = provider.compact(
                &ctx,
                &CompactionInput {
                    identity: self.identity,
                    committed: self.committed,
                    token_budget: overflow.token_budget.min(overflow.estimated_tokens.max(1)),
                    transport_gate: transport.enabled(),
                    trigger: CompactionTrigger::Overflow {
                        estimated_tokens: overflow.estimated_tokens,
                        source: overflow.source,
                    },
                },
                &|| self.cancelled.load(Ordering::Acquire),
            )?;
            if !outcome.ok {
                return Err(format!(
                    "context compaction failed: {}",
                    outcome.reason.as_deref().unwrap_or("no engine reason")
                )
                .into());
            }
            Ok(outcome.compacted)
        })?
    }

    pub(crate) fn verify_turn_complete(&self) -> Result<()> {
        if self.intents.borrow().pending.is_empty() {
            Ok(())
        } else {
            Err("Loop completed with unsettled model tool intents".into())
        }
    }

    /// Decide an ending proposed by the active Loop. Only a model answer
    /// observed for this turn may be proposed, and it can be proposed once.
    pub fn before_finish(&self, answer: &str) -> Result<FinishDecision> {
        let continued = self.check_finish(answer)?;
        let mut feedback = Vec::new();
        let cancelled = || self.cancelled.load(Ordering::Acquire);
        for hook in self.ctx.dependency_group::<Hooks>("hooks")? {
            let effect = hook.call(|provider, _| {
                provider.before_finish(self.identity, answer, continued, &cancelled)
            })??;
            self.collect_feedback(&mut feedback, hook.key().name, effect)?;
        }
        if let Some(decision) = self.apply_feedback(feedback)? {
            return Ok(decision);
        }
        loop {
            let inputs = self.session.take_steering(true)?;
            if inputs.is_empty() {
                return Ok(self.accept_answer());
            }
            let messages = self.prepare_steering(inputs)?;
            if !messages.is_empty() {
                return Ok(self.continue_user(messages));
            }
        }
    }

    fn check_finish(&self, answer: &str) -> Result<bool> {
        self.check_cancelled()?;
        self.verify_turn_complete()?;
        let state = self.finish.borrow();
        if state.candidate.as_deref() != Some(answer) || state.accepted.is_some() {
            return Err("Loop proposed an unknown or already settled answer".into());
        }
        Ok(state.continuations > 0)
    }

    fn collect_feedback(
        &self,
        feedback: &mut Vec<ContextFragment>,
        source: Option<&str>,
        effect: FinishEffect,
    ) -> Result<()> {
        if effect.cancel {
            self.cancelled.store(true, Ordering::Release);
            return Err("turn cancelled by a finish hook".into());
        }
        feedback.extend(context_fragments(source, effect.feedback));
        Ok(())
    }

    fn apply_feedback(&self, feedback: Vec<ContextFragment>) -> Result<Option<FinishDecision>> {
        const MAX_HOOK_CONTINUATIONS: u32 = 4;
        self.check_cancelled()?;
        if feedback.is_empty() {
            return Ok(None);
        }
        let mut state = self.finish.borrow_mut();
        if state.continuations == MAX_HOOK_CONTINUATIONS {
            return Err("turn exceeded the finish-hook continuation limit".into());
        }
        state.candidate.take();
        state.continuations += 1;
        self.current
            .borrow_mut()
            .push(Message::Steering(feedback.clone()));
        Ok(Some(FinishDecision::Continue(feedback)))
    }

    fn accept_answer(&self) -> FinishDecision {
        let mut state = self.finish.borrow_mut();
        state.accepted = state.candidate.take();
        FinishDecision::Complete
    }

    fn continue_user(&self, messages: Vec<String>) -> FinishDecision {
        self.finish.borrow_mut().candidate.take();
        self.current
            .borrow_mut()
            .extend(messages.iter().cloned().map(Message::User));
        FinishDecision::ContinueUser(messages)
    }

    fn advance(&self, history: &mut Vec<Message>, answer: String) -> Result<Option<String>> {
        history.push(Message::Assistant(answer.clone()));
        let decision = self.before_finish(&answer)?;
        Self::advance_history(history, answer, decision)
    }

    fn advance_history(
        history: &mut Vec<Message>,
        answer: String,
        decision: FinishDecision,
    ) -> Result<Option<String>> {
        match decision {
            FinishDecision::Complete => return Ok(Some(answer)),
            FinishDecision::Continue(feedback) => history.push(Message::Steering(feedback)),
            FinishDecision::ContinueUser(input) => {
                history.extend(input.into_iter().map(Message::User))
            }
        }
        Ok(None)
    }

    pub(crate) fn verify_final_answer(&self, answer: &str) -> Result<()> {
        self.verify_turn_complete()?;
        if self.finish.borrow().accepted.as_deref() == Some(answer) {
            return Ok(());
        }
        // A legacy driver can still complete when no bound hook needs it to
        // continue. If a hook requests another step, the driver must support it.
        if let FinishDecision::Complete = self.before_finish(answer)? {
            return Ok(());
        }
        Err("selected Loop did not negotiate turn continuation".into())
    }

    pub(crate) fn verify_history(&self, history: &[Message]) -> Result<()> {
        if history.strip_prefix(self.committed) != Some(self.current.borrow().as_slice()) {
            return Err("Loop history differs from the transcript observed by the Agent".into());
        }
        Ok(())
    }

    pub(crate) fn observed_history(&self) -> Vec<Message> {
        [self.committed, self.current.borrow().as_slice()].concat()
    }

    fn model_transport(&self) -> Result<BoundModelTransport<'_, 'a>> {
        Ok(BoundModelTransport {
            ctx: self.ctx,
            identity: self.identity,
            subscriptions: model_transport_subscriptions(self.ctx)?,
            parent: None,
        })
    }

    fn wrap_model(
        &self,
        hooks: &mut impl Iterator<Item = aios_kernel::DependencyMember<'a, Hooks>>,
        request: ModelRequest,
        transport: &BoundModelTransport<'_, '_>,
    ) -> Result<InferenceResult> {
        let Some(hook) = hooks.next() else {
            self.check_cancelled()?;
            return self
                .ctx
                .with_continuation::<Model, _>(transport.parent, |model, _| {
                    let result = match transport.enabled() {
                        Some(gate) => {
                            model.infer_with_transport_gate(request, self.cancelled, gate)
                        }
                        None => model.infer(request, self.cancelled),
                    }?;
                    self.observed_model_route
                        .replace(Some(model.context_model_route()));
                    Ok(result)
                })?;
        };
        let mut started = false;
        hook.call_wrapped(transport.parent, |handler, frame| {
            handler.around_model(self.identity, request, &mut |request| {
                if std::mem::replace(&mut started, true) {
                    return Err("model continuation used twice".into());
                }
                self.wrap_model(
                    hooks,
                    request,
                    &BoundModelTransport {
                        parent: Some(frame),
                        ..*transport
                    },
                )
            })
        })?
    }

    fn prepare_tool(&self, call: &ToolCall) -> Result<PreparedCall> {
        self.check_cancelled()?;
        let mut intents = self.intents.borrow_mut();
        if intents.pending.get(&call.id) != Some(call) {
            return Err("tool call does not match an outstanding model intent in this turn".into());
        }
        intents.pending.remove(&call.id);
        drop(intents);
        let bound = self.bound_tools()?;
        let Some((_, binding)) = bound.get(&call.name) else {
            let denied = ToolOutcome::denied(format!("unknown tool {}", call.name));
            return Ok(PreparedCall::Denied(denied));
        };
        Ok(PreparedCall::Bound(*binding))
    }

    pub fn invoke(&self, call: ToolCall) -> Result<ToolOutcome> {
        let binding = match self.prepare_tool(&call)? {
            PreparedCall::Bound(binding) => binding,
            PreparedCall::Denied(denied) => return Ok(self.report(&call, denied)),
        };
        let tools = self.tool_specs()?;
        let cancelled = || self.cancelled.load(Ordering::Acquire);
        let invocation = ToolInvocation {
            context: self.identity,
            call: &call,
            tools: &tools,
            cancelled: &cancelled,
        };
        let outcome = run_tool_call(
            self.ctx,
            invocation,
            Some(self.cancelled),
            |source, context| self.contribute(source, context),
            |invocation, handler_called, parent| {
                self.execute(&invocation, binding, handler_called, parent)
            },
        )?;
        Ok(self.report(&call, outcome))
    }

    pub(crate) fn invoke_with_budget(
        &self,
        call: ToolCall,
        budget: Duration,
    ) -> Result<ToolOutcome> {
        self.session.with_tool_budget(budget, || self.invoke(call))
    }

    fn report(&self, call: &ToolCall, outcome: ToolOutcome) -> ToolOutcome {
        self.current.borrow_mut().push(Message::ToolResult {
            id: call.id.clone(),
            outcome: outcome.clone(),
        });
        self.observe(&Observation::ToolFinished {
            id: call.id.clone(),
            failed: outcome.failed,
        });
        outcome
    }

    fn execute(
        &self,
        invocation: &ToolInvocation<'_>,
        binding: Option<&'static str>,
        handler_called: &Cell<bool>,
        parent: Option<&ServiceContinuation<'_>>,
    ) -> Result<ToolOutcome> {
        let bound = self.bound_tools()?;
        let routing = TurnToolRouting {
            ctx: self.ctx,
            bindings: &bound,
            owner: binding,
        };
        let handler = routing.handler(binding)?;
        dispatch_tool(self.ctx, invocation, handler_called, parent, || {
            let effect = handler.call_continued(parent, |provider, ctx| {
                provider.execute_in_turn(&ctx, invocation, &self.session, &routing)
            })??;
            self.hook_context.borrow_mut().extend(effect.context);
            Ok(effect.outcome)
        })
    }

    pub fn observe(&self, event: &Observation) {
        observe_for(self.ctx, self.identity, event);
    }
}

pub struct HistoryContext;

impl ContextBuilder for HistoryContext {
    #[cfg(feature = "async-turns")]
    fn cooperative_build(&self) -> bool {
        true
    }

    fn build(&self, history: &[Message], tools: Vec<ToolSpec>) -> Result<ModelRequest> {
        Ok(ModelRequest {
            messages: history.to_vec(),
            tools,
            context: Vec::new(),
        })
    }
}

pub struct RustLoop {
    pub max_steps: u32,
}

impl TurnLoop for RustLoop {
    #[cfg(feature = "async-turns")]
    fn async_loop(&self) -> Option<&dyn AsyncTurnLoop> {
        Some(self)
    }

    fn run(&self, ports: &TurnPorts<'_>, history: &mut Vec<Message>) -> Result<String> {
        for step in 0..self.max_steps {
            ports.check_cancelled()?;
            ports.observe(&Observation::Step(step));
            match ports.infer(ports.request(history)?)? {
                InferenceResult::Answer(answer) => {
                    if let Some(answer) = ports.advance(history, answer)? {
                        return Ok(answer);
                    }
                }
                InferenceResult::Calls(calls) => {
                    history.push(Message::Calls(calls.clone()));
                    for call in calls {
                        let id = call.id.clone();
                        let outcome = ports.invoke(call)?;
                        history.push(Message::ToolResult { id, outcome });
                    }
                }
            }
        }
        Err("agent reached its step limit".into())
    }
}
