//! Versioned adapters publish ordinary kernel slots. The wire carrier is optional.
mod channel;
#[cfg(feature = "async-ipc")]
mod cooperative;
pub mod dsh;
mod gateway;
mod process;
#[cfg(feature = "code-update")]
pub mod reload;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aios_kernel::{
    CallContext, ComponentBatch, Kernel, KernelBuilder, Manifest, StartContext, StartResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::delegation::{ChildTransportGate, DelegationScope};
use crate::gateway_lifecycle::{GatewayLifecycle, GatewayLifecycleSlot};
use crate::ports::{model_transport_subscriptions, transform_model_transport};
use crate::{
    AcceptedTurn, Cancelled, CompactionInput, CompactionOutcome, ContextEngine, ContextFragment,
    ContextInput, ContextModelRoute, ContextProjection, ContextProjector, ContextReceipt,
    ContinueTool, Control, ControlCaller, ControlOutcome, ControlProvider, ControlRequest,
    ControlSpec, ControlTarget, Delegation, FinishDecision, FinishEffect, Gate, HookContext,
    HookProvider, Hooks, InferenceResult, Loop, Message, ModelCallEvent, ModelCompletion,
    ModelHistory, ModelRequest, ModelTransportGate, ModelTransportRequest, Observation,
    PostToolEffect, PreToolEffect, PreparedTools, PromptEffect, Result, RunStop, SessionReset,
    SessionView, TextCompletionRequest, Tool, ToolCall, ToolCatalog, ToolDispatchReport,
    ToolExecution, ToolInvocation, ToolListing, ToolOutcome, ToolProvider, ToolSpec, TurnEnd,
    TurnLoop, TurnPorts, TurnToolRouting, Workspace, loop_manifest,
};

pub use channel::WorkerChannel;
use process::Peer;
pub use process::WorkerCommand;
#[cfg(feature = "async-ipc")]
#[doc(hidden)]
pub use process::WorkerLane;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Tool,
    TurnTools,
    ToolDelegation,
    BackgroundDelegation,
    BackgroundControl,
    BackgroundInbox,
    CancellableTool,
    Loop,
    LoopIdentity,
    Observe,
    BeforePrompt,
    BeforeRun,
    BeforeFinish,
    TurnEnd,
    #[serde(alias = "client_stop")]
    RunStopped,
    BeforeSessionReset,
    SessionEnd,
    GatewayStart,
    GatewayStop,
    BeforeModel,
    BeforeModelTransport,
    ModelCallStarted,
    ModelCallEnded,
    AroundModel,
    BeforeTool,
    GuardTool,
    AroundTool,
    AfterTool,
    SessionWorkspace,
    SessionTurnEvents,
    SessionArchive,
    ContextEngine,
    ContextCommit,
    ContextMaintain,
    ContextModelCompletion,
    ContextCompaction,
    ContextManualCompaction,
    ContextModelSwitch,
    Control,
}

#[derive(Clone, Debug)]
pub struct Adapter {
    pub component: &'static str,
    pub binding: &'static str,
    pub capabilities: BTreeSet<Capability>,
    /// Operator-granted tool names resolved in the Agent's admitted assembly.
    pub delegate_external_tools: BTreeSet<String>,
    pub command: WorkerCommand,
}

#[derive(Clone)]
struct ForeignPlugin {
    peer: Arc<Peer>,
    capabilities: BTreeSet<Capability>,
    instance: Option<u64>,
    context: Option<ContextDescription>,
    controls: Vec<ControlSpec>,
    turn_tools: Option<BTreeSet<String>>,
    delegate_tools: BTreeSet<String>,
    delegate_external_tools: BTreeSet<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextDescription {
    consumer: String,
    #[serde(default)]
    project_once_per_turn: bool,
}

pub fn register(builder: &mut KernelBuilder, adapter: Adapter) -> Result<()> {
    register_with_channel(builder, adapter, WorkerChannel::default())
}

pub fn register_with_channel(
    builder: &mut KernelBuilder,
    adapter: Adapter,
    channel: WorkerChannel,
) -> Result<()> {
    let (manifest, start) = factory(adapter, channel)?;
    builder.register(manifest, start)?;
    Ok(())
}

/// Apply the S3 provider budget before acquiring a transport slot. The
/// connection's separately negotiated limit still protects the worker.
#[cfg(feature = "scheduling")]
pub fn register_scheduled(
    builder: &mut KernelBuilder,
    adapter: Adapter,
    worker: WorkerChannel,
    channel: crate::channel_policy::SingleInstanceChannel,
) -> Result<()> {
    let (manifest, start) = factory(adapter, worker)?;
    builder.register(manifest.scheduled(channel.schedule()), start)?;
    Ok(())
}

/// Make a new plug-in selectable by an already running kernel. Only a later
/// assembly commit enables its slots in a destination scope.
pub fn install(kernel: &Kernel, adapter: Adapter) -> Result<()> {
    install_with_channel(kernel, adapter, WorkerChannel::default())
}

pub fn install_with_channel(
    kernel: &Kernel,
    adapter: Adapter,
    channel: WorkerChannel,
) -> Result<()> {
    let (manifest, start) = factory(adapter, channel)?;
    let mut batch = ComponentBatch::new();
    batch.register(manifest, start)?;
    kernel.register_components(batch)?;
    Ok(())
}

fn factory(
    adapter: Adapter,
    channel: WorkerChannel,
) -> Result<(
    Manifest,
    impl for<'a> Fn(&mut StartContext<'a>) -> StartResult + Send + Sync + 'static,
)> {
    channel.validate()?;
    if !channel.plugin_limits.is_empty() {
        return Err("plugin_limits requires a shared runtime".into());
    }
    if adapter.capabilities.contains(&Capability::SessionWorkspace) {
        return Err("session workspace requires the native DSH adapter".into());
    }
    if adapter
        .capabilities
        .contains(&Capability::SessionTurnEvents)
    {
        return Err("session turn events require the native DSH adapter".into());
    }
    if adapter
        .capabilities
        .contains(&Capability::ContextModelSwitch)
    {
        return Err("context model switch requires the native DSH adapter".into());
    }
    if adapter
        .capabilities
        .contains(&Capability::BackgroundDelegation)
        || adapter
            .capabilities
            .contains(&Capability::BackgroundControl)
        || adapter.capabilities.contains(&Capability::BackgroundInbox)
    {
        return Err("background delegation requires a native managed adapter".into());
    }
    if adapter.capabilities.contains(&Capability::SessionArchive) {
        return Err("session archive requires the native DSH adapter".into());
    }
    let has_loop = adapter.capabilities.contains(&Capability::Loop);
    if adapter.capabilities.contains(&Capability::LoopIdentity) && !has_loop {
        return Err("admitted turn identity requires a Loop slot".into());
    }
    let has_tool = adapter.capabilities.contains(&Capability::Tool);
    let has_delegation = adapter.capabilities.contains(&Capability::ToolDelegation);
    let has_turn_tools = adapter.capabilities.contains(&Capability::TurnTools);
    let has_context_engine = adapter.capabilities.contains(&Capability::ContextEngine);
    let has_context_commit = adapter.capabilities.contains(&Capability::ContextCommit);
    let has_context_maintenance = adapter.capabilities.contains(&Capability::ContextMaintain);
    let has_completion = adapter
        .capabilities
        .contains(&Capability::ContextModelCompletion);
    let has_compaction = adapter
        .capabilities
        .contains(&Capability::ContextCompaction)
        || adapter
            .capabilities
            .contains(&Capability::ContextManualCompaction);
    let has_control = adapter.capabilities.contains(&Capability::Control);
    let has_gateway_hooks = adapter.capabilities.contains(&Capability::GatewayStart)
        || adapter.capabilities.contains(&Capability::GatewayStop);
    if has_context_commit && !has_context_engine {
        return Err("accepted-turn delivery requires a context engine slot".into());
    }
    if has_context_maintenance && !has_context_commit {
        return Err("accepted-turn maintenance requires durable context delivery".into());
    }
    if (has_completion || has_compaction) && !has_context_commit {
        return Err(
            "context compaction and session-bound completion require durable context delivery"
                .into(),
        );
    }
    if has_delegation && !has_turn_tools {
        return Err("delegation requires turn-scoped tools".into());
    }
    if !adapter.delegate_external_tools.is_empty()
        && (!has_delegation || adapter.delegate_external_tools.iter().any(String::is_empty))
    {
        return Err("external delegated grants require tool delegation and valid names".into());
    }
    if has_turn_tools && !has_tool {
        return Err("turn-scoped tools require a tool slot".into());
    }
    let has_hook = adapter.capabilities.iter().any(|item| {
        !matches!(
            item,
            Capability::Tool
                | Capability::TurnTools
                | Capability::ToolDelegation
                | Capability::CancellableTool
                | Capability::Loop
                | Capability::LoopIdentity
                | Capability::ContextEngine
                | Capability::ContextCommit
                | Capability::ContextMaintain
                | Capability::ContextModelCompletion
                | Capability::ContextCompaction
                | Capability::Control
        )
    });
    let mut manifest = if has_loop {
        loop_manifest(adapter.component, adapter.binding)
    } else {
        Manifest::new(adapter.component)
    };
    if has_tool {
        manifest = manifest
            .provides_named::<Tool>(adapter.binding, 0)
            .provides_named::<ToolCatalog>(adapter.binding, 0);
    }
    if has_hook {
        manifest = manifest.provides_named::<Hooks>(adapter.binding, 0);
    }
    if has_delegation {
        manifest = manifest.requires::<Delegation>(0);
    }
    if has_context_engine {
        manifest = manifest.provides_named::<ContextEngine>(adapter.binding, 0);
    }
    if has_control {
        manifest = manifest.provides_named::<Control>(adapter.binding, 0);
    }
    if has_completion {
        manifest = manifest.requires::<ModelCompletion>(0);
    }
    if has_gateway_hooks {
        manifest = manifest.requires::<GatewayLifecycleSlot>(0);
    }
    if adapter.capabilities.contains(&Capability::CancellableTool) && !has_tool {
        return Err("cancellation support requires a tool slot".into());
    }
    if adapter.capabilities.is_empty() {
        return Err("adapter must declare a slot or hook".into());
    }
    // One dedicated worker represents exactly one adapter. Explicitly
    // negotiated multiplexing must not be shadowed by the serial fallback.
    #[cfg(feature = "scheduling")]
    if channel != WorkerChannel::default() {
        manifest = manifest.scheduled(channel.schedule(channel.max_in_flight)?);
    }
    Ok((manifest, move |ctx: &mut StartContext<'_>| {
        let lifecycle = has_gateway_hooks
            .then(|| ctx.with_dependency::<GatewayLifecycleSlot, _>(|source, _| source.clone()))
            .transpose()?;
        let peer = start_peer(ctx, &adapter.command, lifecycle, channel.clone())?;
        let claimed: BTreeSet<Capability> = serde_json::from_value(peer.request(
            "describe",
            Value::Null,
            || false,
            |_, _| Err("callbacks unavailable in describe".into()),
        )?)?;
        if claimed != adapter.capabilities {
            return Err(format!(
                "{} advertised a different capability set",
                adapter.component
            )
            .into());
        }
        let context = if has_context_commit {
            let description: ContextDescription = serde_json::from_value(peer.request(
                "context.describe",
                Value::Null,
                || false,
                |_, _| Err("callbacks unavailable in context.describe".into()),
            )?)?;
            if description.consumer.is_empty()
                || description.consumer.len() > 128
                || !description
                    .consumer
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:@".contains(&byte))
            {
                return Err("invalid context consumer identity".into());
            }
            Some(description)
        } else {
            None
        };
        let controls = if has_control {
            let specs: Vec<ControlSpec> = serde_json::from_value(peer.request(
                "control.list",
                Value::Null,
                || false,
                |_, _| Err("callbacks unavailable in control.list".into()),
            )?)?;
            if specs.is_empty() {
                return Err("adapter declared control operations without descriptors".into());
            }
            specs
        } else {
            Vec::new()
        };
        let turn_tools = if has_turn_tools {
            let declared: Vec<String> = serde_json::from_value(peer.request(
                "tool.names",
                Value::Null,
                || false,
                |_, _| Err("no callback authorized for tool declarations".into()),
            )?)?;
            let names: BTreeSet<_> = declared.iter().cloned().collect();
            if names.is_empty()
                || names.len() != declared.len()
                || names.iter().any(String::is_empty)
            {
                return Err("invalid turn-scoped tool declarations".into());
            }
            Some(names)
        } else {
            None
        };
        let delegate_tools = if has_delegation {
            let declared: Vec<String> = serde_json::from_value(peer.request(
                "delegate.describe",
                Value::Null,
                || false,
                |_, _| Err("callbacks unavailable in delegate.describe".into()),
            )?)?;
            let names: BTreeSet<_> = declared.iter().cloned().collect();
            if (names.is_empty() && adapter.delegate_external_tools.is_empty())
                || names.len() != declared.len()
                || !turn_tools
                    .as_ref()
                    .is_some_and(|parent| names.is_subset(parent))
            {
                return Err("delegated tool grant contains undeclared package tools".into());
            }
            names
        } else {
            BTreeSet::new()
        };
        let service = ForeignPlugin {
            peer,
            capabilities: claimed,
            instance: None,
            context,
            controls,
            turn_tools,
            delegate_tools,
            delegate_external_tools: adapter.delegate_external_tools.clone(),
        };
        if has_tool {
            ctx.publish_named::<Tool>(adapter.binding, Box::new(service.clone()))?;
            ctx.publish_named::<ToolCatalog>(adapter.binding, Box::new(service.clone()))?;
        }
        if has_hook {
            ctx.publish_named::<Hooks>(adapter.binding, Box::new(service.clone()))?;
        }
        if has_context_engine {
            ctx.publish_named::<ContextEngine>(adapter.binding, Box::new(service.clone()))?;
        }
        if has_control {
            ctx.publish_named::<Control>(adapter.binding, Box::new(service.clone()))?;
        }
        if has_loop {
            ctx.publish_named::<Loop>(adapter.binding, Box::new(service))?;
        }
        Ok(())
    }))
}

impl ControlProvider for ForeignPlugin {
    fn list(&self) -> Result<Vec<ControlSpec>> {
        Ok(self.controls.clone())
    }

    fn invoke(
        &self,
        target: &ControlTarget<'_>,
        caller: &ControlCaller<'_>,
        request: &ControlRequest,
    ) -> Result<Value> {
        Ok(self.invoke_recorded(target, caller, request)?.result)
    }

    fn invoke_recorded(
        &self,
        target: &ControlTarget<'_>,
        caller: &ControlCaller<'_>,
        request: &ControlRequest,
    ) -> Result<ControlOutcome> {
        let response = self.leaf(
            "control.invoke",
            json!({"target":target,"caller":caller,"request":request}),
            || false,
        )?;
        if self.instance.is_some() {
            return Ok(serde_json::from_value(response)?);
        }
        Ok(ControlOutcome {
            result: response,
            events: Vec::new(),
        })
    }
}

impl ContextProjector for ForeignPlugin {
    fn consumer(&self) -> Option<&str> {
        self.context
            .as_ref()
            .map(|context| context.consumer.as_str())
    }

    fn project_once_per_turn(&self) -> bool {
        self.context
            .as_ref()
            .is_some_and(|context| context.project_once_per_turn)
    }

    fn owns_compaction(&self) -> bool {
        self.capabilities
            .contains(&Capability::ContextManualCompaction)
            || self.recovers_context_overflow()
    }

    fn recovers_context_overflow(&self) -> bool {
        self.capabilities.contains(&Capability::ContextCompaction)
    }

    fn compact(
        &self,
        ctx: &CallContext<'_>,
        input: &CompactionInput<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<CompactionOutcome> {
        if !self.owns_compaction() {
            return Err("context compaction is unsupported by the selected engine".into());
        }
        Ok(serde_json::from_value(self.context_request(
            ctx,
            "context.compact",
            serde_json::to_value(input)?,
            cancelled,
            None,
            input.transport_gate,
        )?)?)
    }

    fn maintains_accepted_turns(&self) -> bool {
        self.capabilities.contains(&Capability::ContextMaintain)
    }

    fn project(
        &self,
        ctx: &CallContext<'_>,
        input: &ContextInput<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<ContextProjection> {
        let previous = input.previous_model_route.filter(|previous| {
            self.capabilities.contains(&Capability::ContextModelSwitch)
                && !input.after_overflow
                && input.model_route.as_ref().is_some_and(|target| {
                    previous.provider != target.provider || previous.model != target.model
                })
        });
        Ok(serde_json::from_value(self.context_request(
            ctx,
            "context.project",
            serde_json::to_value(input)?,
            cancelled,
            previous,
            input.transport_gate,
        )?)?)
    }

    fn commit(&self, ctx: &CallContext<'_>, turn: &AcceptedTurn) -> Result<ContextReceipt> {
        self.commit_with_transport_gate(ctx, turn, None)
    }

    fn commit_with_transport_gate(
        &self,
        ctx: &CallContext<'_>,
        turn: &AcceptedTurn,
        gate: Option<&ModelTransportGate<'_>>,
    ) -> Result<ContextReceipt> {
        if self.context.is_none() {
            return Err("context engine does not support accepted-turn delivery".into());
        }
        Ok(serde_json::from_value(self.context_request(
            ctx,
            "context.commit",
            serde_json::to_value(turn)?,
            &|| false,
            None,
            gate,
        )?)?)
    }

    fn maintain(&self, ctx: &CallContext<'_>, turn: &AcceptedTurn) -> Result<()> {
        self.maintain_with_transport_gate(ctx, turn, None)
    }

    fn maintain_with_transport_gate(
        &self,
        ctx: &CallContext<'_>,
        turn: &AcceptedTurn,
        gate: Option<&ModelTransportGate<'_>>,
    ) -> Result<()> {
        if !self.maintains_accepted_turns() {
            return Err("context engine does not support accepted-turn maintenance".into());
        }
        self.context_request(
            ctx,
            "context.maintain",
            serde_json::to_value(turn)?,
            &|| false,
            None,
            gate,
        )?;
        Ok(())
    }
}

impl ForeignPlugin {
    fn context_request(
        &self,
        ctx: &CallContext<'_>,
        method: &str,
        input: Value,
        cancelled: &Cancelled<'_>,
        previous: Option<&ContextModelRoute>,
        gate: Option<&ModelTransportGate<'_>>,
    ) -> Result<Value> {
        let (method, input) = self.wire_request(method, input);
        self.peer.request_scoped(
            method,
            input,
            cancelled,
            |callback, input, remaining, cancelled| {
                if !self
                    .capabilities
                    .contains(&Capability::ContextModelCompletion)
                {
                    return Err("callback is outside the context engine grant".into());
                }
                let request: TextCompletionRequest = serde_json::from_value(input)?;
                // Leave time for the worker to receive the result before the outer deadline.
                let timeout = remaining.saturating_sub(Duration::from_millis(250));
                if cancelled() || timeout.is_zero() {
                    return Err("text completion cancelled or timed out".into());
                }
                let result = match callback {
                    "model.complete" => {
                        ctx.with_dependency::<ModelCompletion, _>(|model, _| match gate {
                            Some(gate) => model
                                .complete_with_transport_gate(request, timeout, cancelled, gate),
                            None => model.complete(request, timeout, cancelled),
                        })??
                    }
                    "model.complete_previous" if request.model.is_none() => {
                        let route =
                            previous.ok_or("callback is outside the context engine grant")?;
                        ctx.with_dependency::<ModelHistory, _>(|models, _| {
                            models.complete_previous(route, request, timeout, cancelled, gate)
                        })??
                    }
                    _ => return Err("callback is outside the context engine grant".into()),
                };
                if cancelled() {
                    return Err("text completion cancelled".into());
                }
                Ok(serde_json::to_value(result)?)
            },
        )
    }
}

fn start_peer(
    ctx: &mut StartContext<'_>,
    command: &WorkerCommand,
    lifecycle: Option<Arc<GatewayLifecycle>>,
    channel: WorkerChannel,
) -> Result<Arc<Peer>> {
    let peer = Arc::new(Peer::start(command, channel)?);
    let cleanup = peer.clone();
    ctx.defer(move |_| cleanup.shutdown());
    let health = Arc::downgrade(&peer);
    ctx.spawn_critical_on_activation("plugin process health", move |task| {
        let Some(peer) = health.upgrade() else {
            return Ok(());
        };
        let mut gateway = lifecycle
            .map(|source| source.observe().map(gateway::GatewayHooks::new))
            .transpose()?;
        loop {
            peer.check_alive()?;
            if let Some(hooks) = &mut gateway {
                hooks.dispatch_ready(&peer, &task);
            }
            if task.wait(Duration::from_millis(50)) {
                break;
            }
        }
        if let Some(hooks) = gateway {
            hooks.retire(&peer);
        }
        Ok(())
    })?;
    Ok(peer)
}

impl ForeignPlugin {
    fn invoke(
        &self,
        method: &str,
        input: Value,
        cancelled: impl Fn() -> bool,
        callback: impl FnMut(&str, Value) -> Result<Value>,
    ) -> Result<Value> {
        let (wire_method, input) = self.wire_request(method, input);
        self.peer.request(wire_method, input, cancelled, callback)
    }

    fn wire_request<'a>(&self, method: &'a str, input: Value) -> (&'a str, Value) {
        match self.instance {
            Some(instance) => (
                "plugin.call",
                json!({"instance":instance,"method":method,"input":input}),
            ),
            None => (method, input),
        }
    }

    fn leaf(&self, method: &str, input: Value, cancelled: impl Fn() -> bool) -> Result<Value> {
        self.invoke(method, input, cancelled, |_, _| {
            Err("no callback authorized for this request".into())
        })
    }

    fn workspace_call<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        mut input: Value,
        session: &SessionView<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<(T, Vec<ContextFragment>)> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reply<T> {
            result: T,
            workspace: Workspace,
            context: Vec<ContextFragment>,
        }

        let before = session.workspace()?;
        input["workspace"] = serde_json::to_value(&before)?;
        let (method, input) = self.wire_request(method, input);
        let reply: Reply<T> = serde_json::from_value(self.peer.request_controlled(
            method,
            input,
            cancelled,
            |_, _, _| Err("no callback authorized for a workspace operation".into()),
        )?)?;
        if cancelled() {
            return Err("session workspace operation cancelled".into());
        }
        if before.as_ref() != Some(&reply.workspace) {
            session.set_workspace(before.as_ref(), reply.workspace)?;
        }
        Ok((reply.result, reply.context))
    }
}

impl ToolListing for ForeignPlugin {
    #[cfg(feature = "async-ipc")]
    fn catalog_lane(&self) -> Option<WorkerLane> {
        self.shared_lane()
    }

    #[cfg(feature = "async-ipc")]
    fn cooperative_listing(&self) -> bool {
        self.supports_isolated_call()
    }

    #[cfg(feature = "async-ipc")]
    fn prepare_async<'a>(
        &'a self,
        _: &'a HookContext,
        cancelled: &'a std::sync::atomic::AtomicBool,
    ) -> aios_kernel::ServiceFuture<'a, Result<PreparedTools>> {
        Box::pin(async move {
            if !self.supports_isolated_call() || cancelled.load(Ordering::Acquire) {
                return Err("unavailable async tool catalog".into());
            }
            let value = self
                .start_async("tool.list", Value::Null, false)
                .await?
                .leaf()
                .await?;
            Ok(PreparedTools::new(serde_json::from_value(value)?))
        })
    }

    fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(serde_json::from_value(self.leaf(
            "tool.list",
            Value::Null,
            || false,
        )?)?)
    }

    fn requires_model_context(&self) -> bool {
        self.capabilities.contains(&Capability::SessionWorkspace)
    }

    fn registered_names(&self) -> Result<Vec<String>> {
        match &self.turn_tools {
            Some(names) => Ok(names.iter().cloned().collect()),
            None => crate::ports::validated_tool_names(ToolListing::list(self)?),
        }
    }

    fn prepare_for_turn(
        &self,
        identity: &HookContext,
        cancelled: &Cancelled<'_>,
    ) -> Result<PreparedTools> {
        let Some(names) = &self.turn_tools else {
            return Ok(PreparedTools::new(ToolListing::list(self)?));
        };
        let input = serde_json::to_value(identity)?;
        let release = self.clone();
        let release_input = input.clone();
        let mut prepared = PreparedTools::new(Vec::new()).with_release(move || {
            if let Err(error) = release.leaf("tool.release", release_input, || false) {
                eprintln!("Unable to release turn-scoped tools: {error}");
            }
        });
        let (method, input) = self.wire_request("tool.prepare", input);
        prepared.specs = serde_json::from_value(self.peer.request_cancellable(
            method,
            input,
            cancelled,
            |_, _| Err("no callback authorized for tool preparation".into()),
        )?)?;
        if prepared
            .specs
            .iter()
            .any(|spec| !names.contains(&spec.name))
        {
            return Err("turn-scoped tools advertised an undeclared name".into());
        }
        Ok(prepared)
    }
}

impl ForeignPlugin {
    fn background_control(
        &self,
        session: &SessionView<'_>,
        method: &str,
        input: &Value,
        cancelled: &Cancelled<'_>,
    ) -> Result<Option<Value>> {
        if !matches!(
            method,
            "delegate.background_members" | "delegate.interrupt_background"
        ) {
            return Ok(None);
        }
        if cancelled() || !self.capabilities.contains(&Capability::BackgroundControl) {
            return Err("background control is unavailable in this invocation".into());
        }
        if method == "delegate.background_members" {
            if !input.is_null() {
                return Err("background discovery takes no arguments".into());
            }
            return Ok(Some(serde_json::to_value(session.background_members()?)?));
        }
        session.interrupt_background(input.as_str().ok_or("expected a child identifier")?)?;
        Ok(Some(Value::Null))
    }

    fn execute_with_delegation(
        &self,
        ctx: &CallContext<'_>,
        invocation: &ToolInvocation<'_>,
        routing: &TurnToolRouting<'_>,
        session: &SessionView<'_>,
        method: &str,
        input: Value,
    ) -> Result<Value> {
        let tools = routing.delegated_specs(&self.delegate_tools, &self.delegate_external_tools)?;
        let route = routing.context();
        let gate = |identity: &HookContext,
                    request: &ModelTransportRequest<'_>,
                    cancelled: &Cancelled<'_>| {
            transform_model_transport(route, identity, request, cancelled, None)
        };
        let subscriptions = model_transport_subscriptions(route)?;
        let gate = subscriptions
            .transforms
            .then_some(&gate as &ChildTransportGate<'_>);
        ctx.with_dependency::<Delegation, _>(|runtime, child| {
            runtime.with_model(&child, |model| {
                std::thread::scope(|threads| {
                    let mut scope = DelegationScope::new(
                        runtime, threads, model, &tools, invocation.context,
                        subscriptions.observes.then_some(route),
                    );
                    self.peer.request_scoped(method, input, invocation.cancelled, |callback, input, remaining, cancelled| {
                        if callback == "delegate.background" {
                            if cancelled() || !self.capabilities.contains(&Capability::BackgroundDelegation) {
                                return Err("background delegation is unavailable in this invocation".into());
                            }
                            let request = serde_json::from_value(input)?;
                            return Ok(serde_json::to_value(routing.start_background(
                                session, invocation, request, &self.delegate_external_tools, remaining,
                            )?)?);
                        }
                        if let Some(reply) = self.background_control(session, callback, &input, cancelled)? {
                            return Ok(reply);
                        }
                        scope.callback(callback, input, remaining, cancelled, gate, |child_identity, tool_call, cancelled| {
                            if cancelled() {
                                return Err("delegated tool call cancelled before authorization".into());
                            }
                            routing.dispatch_delegated(ToolInvocation {
                                context: child_identity,
                                call: &tool_call,
                                tools: &tools,
                                cancelled,
                            }, |call| Ok(serde_json::from_value(self.peer.request_cancellable(
                                "tool.execute_delegated",
                                json!({"identity":invocation.context,"parent_call_id":invocation.call.id,
                                    "child_identity":child_identity,"call":call.call}),
                                call.cancelled,
                                |_, _| Err("no callbacks are authorized for delegated tool dispatch".into()),
                            )?)?))
                        })
                    })
                })
            })
        })?
    }

    fn wait_for_inbox_notification(
        &self,
        invocation: &ToolInvocation<'_>,
        session: &SessionView<'_>,
    ) -> Result<ToolExecution> {
        let duration = invocation.call.arguments.as_object().and_then(|args| {
            if args.keys().any(|name| name != "timeout_ms") {
                return None;
            }
            match args.get("timeout_ms") {
                None => Some(30_000),
                Some(value) => value
                    .as_u64()
                    .filter(|ms| (10_000..=3_600_000).contains(ms)),
            }
        });
        let outcome = if let Some(ms) = duration {
            // Wait before taking the worker transport so the child can still
            // call tools mounted in the same native runtime.
            let requested = Duration::from_millis(ms);
            let available = session.tool_time_remaining().map_or(requested, |budget| {
                requested.min(budget.saturating_sub(Duration::from_millis(750)))
            });
            let notice = session.wait_for_input(available, invocation.cancelled)?;
            if (invocation.cancelled)() {
                return Err("background inbox wait cancelled".into());
            }
            if let Some(notice) = notice {
                let (method, input) = self.wire_request(
                    "tool.wait_with_notice",
                    json!({"call": invocation.call, "notice": notice}),
                );
                let outcome: ToolOutcome = serde_json::from_value(self.peer.request_cancellable(
                    method,
                    input,
                    invocation.cancelled,
                    |_, _| Err("background inbox delivery does not grant callbacks".into()),
                )?)?;
                if !outcome.failed && outcome.data.get("timedOut") == Some(&Value::Bool(false)) {
                    session.accept_inbox_notification(&notice)?;
                }
                outcome
            } else if available < requested {
                ToolOutcome {
                    failed: true,
                    data: json!(
                        "the current Loop request cannot cover the requested wait duration"
                    ),
                    code: Some("WAIT_UNAVAILABLE".into()),
                }
            } else {
                ToolOutcome {
                    failed: false,
                    data: json!({"timedOut": true}),
                    code: None,
                }
            }
        } else {
            ToolOutcome {
                failed: true,
                data: json!("wait_agent requires an integer timeout_ms from 10000 through 3600000"),
                code: Some("WAIT_INVALID_TIMEOUT".into()),
            }
        };
        Ok(ToolExecution {
            outcome,
            context: Vec::new(),
        })
    }
}

impl ToolProvider for ForeignPlugin {
    #[cfg(feature = "async-ipc")]
    fn async_tool(&self) -> Option<&dyn crate::AsyncTool> {
        self.supports_isolated_call().then_some(self)
    }

    fn supports_isolated_call(&self) -> bool {
        self.turn_tools.is_none()
            && !self.capabilities.contains(&Capability::SessionWorkspace)
            && !self.capabilities.contains(&Capability::ToolDelegation)
            && !self.capabilities.contains(&Capability::BackgroundControl)
            && !self.capabilities.contains(&Capability::BackgroundInbox)
    }

    fn execute(&self, call: ToolCall, cancelled: &Cancelled<'_>) -> Result<ToolOutcome> {
        let input = serde_json::to_value(call)?;
        let value = if self.capabilities.contains(&Capability::CancellableTool) {
            let (method, input) = self.wire_request("tool.execute", input);
            self.peer
                .request_controlled(method, input, cancelled, |_, _, _| {
                    Err("no callback authorized for a tool handler".into())
                })?
        } else {
            self.leaf("tool.execute", input, cancelled)?
        };
        Ok(serde_json::from_value(value)?)
    }

    fn execute_in_turn(
        &self,
        ctx: &CallContext<'_>,
        invocation: &ToolInvocation<'_>,
        session: &SessionView<'_>,
        routing: &TurnToolRouting<'_>,
    ) -> Result<ToolExecution> {
        let can_delegate = self.capabilities.contains(&Capability::ToolDelegation);
        if self.instance.is_some()
            && invocation.call.name == "wait_agent"
            && self.capabilities.contains(&Capability::BackgroundInbox)
        {
            return self.wait_for_inbox_notification(invocation, session);
        }
        if self.instance.is_some()
            && (can_delegate || self.capabilities.contains(&Capability::BackgroundControl))
        {
            let (method, input) = self.wire_request(
                "tool.execute_with_subagents",
                json!({"identity":invocation.context,"call":invocation.call}),
            );
            let value = if can_delegate {
                self.execute_with_delegation(ctx, invocation, routing, session, method, input)?
            } else {
                self.peer.request_scoped(
                    method,
                    input,
                    invocation.cancelled,
                    |callback, input, _, cancelled| {
                        self.background_control(session, callback, &input, cancelled)?
                            .ok_or_else(|| {
                                "no callback authorized for this background control tool".into()
                            })
                    },
                )?
            };
            return Ok(ToolExecution {
                outcome: serde_json::from_value(value)?,
                context: Vec::new(),
            });
        }
        if self.turn_tools.is_some() {
            let input = json!({"identity":invocation.context,"call":invocation.call});
            let (method, input) = self.wire_request("tool.execute_turn", input);
            let value = if can_delegate {
                self.execute_with_delegation(ctx, invocation, routing, session, method, input)?
            } else {
                self.peer
                    .request_cancellable(method, input, invocation.cancelled, |_, _| {
                        Err("no callback authorized for a turn-scoped tool".into())
                    })?
            };
            let outcome = serde_json::from_value(value)?;
            return Ok(ToolExecution {
                outcome,
                context: Vec::new(),
            });
        }
        if !self.capabilities.contains(&Capability::SessionWorkspace) {
            return Ok(ToolExecution {
                outcome: self.execute(invocation.call.clone(), invocation.cancelled)?,
                context: Vec::new(),
            });
        }
        let (outcome, context) = self.workspace_call(
            "tool.execute_workspace",
            json!({"context":invocation.context,"call":invocation.call}),
            session,
            invocation.cancelled,
        )?;
        Ok(ToolExecution { outcome, context })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelTransportEffect {
    replacement: Option<Value>,
}

impl HookProvider for ForeignPlugin {
    #[cfg(feature = "async-ipc")]
    fn async_hooks(&self) -> Option<&dyn crate::AsyncHooks> {
        (!self.capabilities.contains(&Capability::SessionWorkspace)
            && !self.transforms_model_transport()
            && !self.observes_model_calls()
            && !self.observes_turn_end())
        .then_some(self)
    }

    fn wraps_model(&self) -> bool {
        self.capabilities.contains(&Capability::AroundModel)
    }

    fn wraps_tool(&self) -> bool {
        self.capabilities.contains(&Capability::AroundTool)
    }

    fn observes_turn_end(&self) -> bool {
        self.capabilities.contains(&Capability::TurnEnd)
            || self.capabilities.contains(&Capability::SessionTurnEvents)
    }

    fn after_turn_end(&self, event: &TurnEnd<'_>) -> Result<()> {
        if self.capabilities.contains(&Capability::SessionTurnEvents) {
            let instance = self
                .instance
                .ok_or("missing DSH session observer instance")?;
            self.peer.notify(
                "plugin.session_turn_events",
                json!({"instance": instance, "event": event}),
            )?;
        } else if self.capabilities.contains(&Capability::TurnEnd) {
            self.peer
                .notify("hook.turn_end", serde_json::to_value(event)?)?;
        }
        Ok(())
    }

    fn on_run_stop(&self, event: &RunStop<'_>) -> Result<()> {
        if self.capabilities.contains(&Capability::RunStopped) {
            self.peer
                .notify("hook.run_stopped", serde_json::to_value(event)?)?;
        }
        Ok(())
    }

    fn transforms_model_transport(&self) -> bool {
        self.capabilities
            .contains(&Capability::BeforeModelTransport)
    }

    fn before_model_transport(
        &self,
        context: &HookContext,
        request: &ModelTransportRequest<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<Option<Value>> {
        if !self.transforms_model_transport() {
            return Ok(None);
        }
        let reply = self.leaf(
            "hook.before_model_transport",
            json!({"context": context, "request": request}),
            cancelled,
        )?;
        Ok(serde_json::from_value::<ModelTransportEffect>(reply)?.replacement)
    }

    fn observes_model_calls(&self) -> bool {
        self.capabilities.contains(&Capability::ModelCallStarted)
            || self.capabilities.contains(&Capability::ModelCallEnded)
    }

    fn observe_model_call(&self, context: &HookContext, event: &ModelCallEvent<'_>) -> Result<()> {
        let (capability, method) = match event {
            ModelCallEvent::Started { .. } => {
                (Capability::ModelCallStarted, "hook.model_call_started")
            }
            ModelCallEvent::Ended { .. } => (Capability::ModelCallEnded, "hook.model_call_ended"),
        };
        if self.capabilities.contains(&capability) {
            self.peer
                .notify(method, json!({"context": context, "event": event}))?;
        }
        Ok(())
    }

    fn observes_session_reset(&self) -> bool {
        self.capabilities.contains(&Capability::BeforeSessionReset)
            || self.capabilities.contains(&Capability::SessionEnd)
    }

    fn before_session_reset(&self, event: &SessionReset<'_>) -> Result<()> {
        if self.capabilities.contains(&Capability::BeforeSessionReset) {
            self.leaf(
                "hook.before_session_reset",
                serde_json::to_value(event)?,
                || false,
            )?;
        }
        Ok(())
    }

    fn after_session_reset(&self, event: &SessionReset<'_>) -> Result<()> {
        if self.capabilities.contains(&Capability::SessionEnd) {
            self.leaf("hook.session_end", serde_json::to_value(event)?, || false)?;
        }
        Ok(())
    }

    fn model_context(
        &self,
        context: &HookContext,
        session: &SessionView<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<Vec<ContextFragment>> {
        if !self.capabilities.contains(&Capability::SessionWorkspace) {
            return Ok(Vec::new());
        }
        let (fragments, mut notices): (Vec<ContextFragment>, _) = self.workspace_call(
            "hook.workspace_context",
            json!({"context":context}),
            session,
            cancelled,
        )?;
        notices.extend(fragments);
        Ok(notices)
    }

    fn before_prompt(
        &self,
        context: &HookContext,
        input: &str,
        history: &[Message],
    ) -> Result<PromptEffect> {
        let sees_history = self.capabilities.contains(&Capability::BeforeRun);
        if !sees_history && !self.capabilities.contains(&Capability::BeforePrompt) {
            return Ok(PromptEffect::default());
        }
        let mut request = json!({"context": context, "input": input});
        if sees_history {
            request["history"] = serde_json::to_value(history)?;
        }
        Ok(serde_json::from_value(self.leaf(
            "hook.before_prompt",
            request,
            || false,
        )?)?)
    }

    fn before_finish(
        &self,
        context: &HookContext,
        answer: &str,
        continued: bool,
        cancelled: &Cancelled<'_>,
    ) -> Result<FinishEffect> {
        if !self.capabilities.contains(&Capability::BeforeFinish) {
            return Ok(FinishEffect::default());
        }
        Ok(serde_json::from_value(self.leaf(
            "hook.before_finish",
            json!({"context": context, "answer":answer, "continued":continued}),
            cancelled,
        )?)?)
    }

    fn observe(&self, context: &HookContext, event: &Observation) -> Result<()> {
        if self.capabilities.contains(&Capability::Observe) {
            self.leaf(
                "hook.observe",
                json!({"context":context,"event":event}),
                || false,
            )?;
        }
        Ok(())
    }

    fn before_model(
        &self,
        context: &HookContext,
        request: &ModelRequest,
    ) -> Result<Gate<ModelRequest>> {
        if !self.capabilities.contains(&Capability::BeforeModel) {
            return Ok(Gate::Pass);
        }
        Ok(serde_json::from_value(self.leaf(
            "hook.before_model",
            json!({"context":context,"request":request}),
            || false,
        )?)?)
    }

    fn around_model(
        &self,
        context: &HookContext,
        request: ModelRequest,
        next: &mut dyn FnMut(ModelRequest) -> Result<InferenceResult>,
    ) -> Result<InferenceResult> {
        if !self.capabilities.contains(&Capability::AroundModel) {
            return next(request);
        }
        Ok(serde_json::from_value(self.invoke(
            "hook.around_model",
            json!({"context":context,"request":request}),
            || false,
            |method, args| match method {
                "hook.next" => Ok(serde_json::to_value(next(serde_json::from_value(args)?)?)?),
                _ => Err("callback is outside the hook grant".into()),
            },
        )?)?)
    }

    fn before_tool_effect(&self, invocation: &ToolInvocation<'_>) -> Result<PreToolEffect> {
        if !self.capabilities.contains(&Capability::BeforeTool) {
            return Ok(PreToolEffect {
                gate: Gate::Pass,
                context: Vec::new(),
                cancel_call: false,
            });
        }
        let value = self.leaf(
            "hook.before_tool",
            json!({"context":invocation.context,"call":invocation.call,"tools":invocation.tools}),
            invocation.cancelled,
        )?;
        pre_tool_response(value)
    }

    fn guard_tool(&self, invocation: &ToolInvocation<'_>) -> Result<Option<ToolOutcome>> {
        if !self.capabilities.contains(&Capability::GuardTool) {
            return Ok(None);
        }
        Ok(serde_json::from_value(self.leaf(
            "hook.guard_tool",
            json!({
                "context":invocation.context,"call":invocation.call,"tools":invocation.tools,
            }),
            invocation.cancelled,
        )?)?)
    }

    fn around_tool(
        &self,
        invocation: &ToolInvocation<'_>,
        next: &mut ContinueTool<'_>,
    ) -> Result<ToolOutcome> {
        if !self.capabilities.contains(&Capability::AroundTool) {
            return next(&|| false);
        }
        let (method, input) = self.wire_request(
            "hook.around_tool",
            json!({
                "context":invocation.context,
                "call":invocation.call,
                "tools":invocation.tools,
            }),
        );
        Ok(serde_json::from_value(self.peer.request_controlled(
            method,
            input,
            invocation.cancelled,
            |method, _, cancelled| match method {
                "hook.next" => Ok(serde_json::to_value(next(&|| {
                    cancelled.load(Ordering::Acquire)
                })?)?),
                _ => Err("callback is outside the hook grant".into()),
            },
        )?)?)
    }

    fn after_tool_effect(
        &self,
        invocation: &ToolInvocation<'_>,
        dispatch: ToolDispatchReport<'_>,
        outcome: &ToolOutcome,
    ) -> Result<PostToolEffect> {
        if !self.capabilities.contains(&Capability::AfterTool) {
            return Ok(PostToolEffect::default());
        }
        let value = self.leaf(
            "hook.after_tool",
            json!({
                "context":invocation.context,"call":invocation.call,"tools":invocation.tools,
                "outcome":outcome,"observed":dispatch.initial,"handler_called":dispatch.handler_called,
            }),
            invocation.cancelled,
        )?;
        post_tool_response(value)
    }
}

fn pre_tool_response(value: Value) -> Result<PreToolEffect> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Response {
        Effect(PreToolEffect),
        Gate(Gate<Value>),
    }
    Ok(match serde_json::from_value(value)? {
        Response::Effect(effect) => effect,
        Response::Gate(gate) => PreToolEffect {
            gate,
            context: Vec::new(),
            cancel_call: false,
        },
    })
}

fn post_tool_response(value: Value) -> Result<PostToolEffect> {
    if value.is_null() {
        return Ok(PostToolEffect::default());
    }
    if value.get("failed").is_some() {
        return Ok(PostToolEffect {
            outcome: Some(serde_json::from_value(value)?),
            ..PostToolEffect::default()
        });
    }
    Ok(serde_json::from_value(value)?)
}

#[derive(Deserialize)]
struct LoopResult {
    answer: String,
    appended: Vec<Message>,
}

impl TurnLoop for ForeignPlugin {
    #[cfg(feature = "async-ipc")]
    fn async_loop(&self) -> Option<&dyn crate::AsyncTurnLoop> {
        self.capabilities
            .iter()
            .all(|c| matches!(c, Capability::Loop | Capability::LoopIdentity))
            .then_some(self)
    }

    fn run(&self, ports: &TurnPorts<'_>, history: &mut Vec<Message>) -> Result<String> {
        let request = ports.request(history)?;
        let mut observed = Vec::new();
        let mut input = serde_json::to_value(&request)?;
        if self.capabilities.contains(&Capability::LoopIdentity) {
            input["identity"] = serde_json::to_value(ports.identity())?;
        }
        let (method, request) = self.wire_request("loop.run", input);
        let result: LoopResult =
            serde_json::from_value(self.peer.request_cancellable_with_budget(
                method,
                request,
                || ports.check_cancelled().is_err(),
                |method, args, remaining| match method {
                    "model.infer" => {
                        let result = ports.infer(serde_json::from_value(args)?)?;
                        observed.push(match &result {
                            InferenceResult::Answer(answer) => Message::Assistant(answer.clone()),
                            InferenceResult::Calls(calls) => Message::Calls(calls.clone()),
                        });
                        Ok(serde_json::to_value(result)?)
                    }
                    "tool.execute" => {
                        let call: ToolCall = serde_json::from_value(args)?;
                        let id = call.id.clone();
                        let outcome = ports.invoke_with_budget(call, remaining)?;
                        observed.push(Message::ToolResult {
                            id,
                            outcome: outcome.clone(),
                        });
                        Ok(serde_json::to_value(outcome)?)
                    }
                    "loop.before_finish" => {
                        let answer: String = serde_json::from_value(args)?;
                        let decision = ports.before_finish(&answer)?;
                        match &decision {
                            FinishDecision::Complete => {}
                            FinishDecision::Continue(feedback) => {
                                observed.push(Message::Steering(feedback.clone()))
                            }
                            FinishDecision::ContinueUser(input) => {
                                observed.extend(input.iter().cloned().map(Message::User))
                            }
                        }
                        Ok(serde_json::to_value(decision)?)
                    }
                    _ => Err("callback is outside the Loop grant".into()),
                },
            )?)?;
        accept_loop_result(ports, history, result, observed)
    }
}

fn accept_loop_result(
    ports: &TurnPorts<'_>,
    history: &mut Vec<Message>,
    result: LoopResult,
    observed: Vec<Message>,
) -> Result<String> {
    ports.verify_turn_complete()?;
    if result.appended != observed
        || observed.last() != Some(&Message::Assistant(result.answer.clone()))
    {
        return Err(
            "Loop history differs from the model calls and tool results observed by Rust".into(),
        );
    }
    history.extend(observed);
    Ok(result.answer)
}
