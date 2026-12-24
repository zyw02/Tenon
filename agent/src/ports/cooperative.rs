//! Opt-in asynchronous ports. A synchronous interceptor owns its continuation:
//! never reinterpret it as an observation, skip it, or replay a partial turn.
use super::*;
use std::sync::Arc;
mod hooks;
pub(crate) use hooks::HookBinding;
pub use hooks::{AsyncHooks, AsyncToolView, HookSubscriptions, NextModel};
pub(crate) struct AsyncPlan {
    pub hooks: Vec<HookBinding>,
    #[cfg(feature = "async-ipc")]
    lanes: Vec<(aios_kernel::ServiceKey, crate::adapter::WorkerLane)>,
}

#[cfg_attr(not(feature = "async-ipc"), allow(dead_code))]
pub(crate) enum Outbound<'a> {
    Catalog,
    Execute(&'a ToolCall),
    Before(AsyncToolView<'a>),
    Guard(AsyncToolView<'a>),
    Around(AsyncToolView<'a>),
    After(AsyncToolView<'a>, ToolDispatchReport<'a>, &'a ToolOutcome),
}

impl AsyncPlan {
    pub const EMPTY: Self = Self {
        hooks: Vec::new(),
        #[cfg(feature = "async-ipc")]
        lanes: Vec::new(),
    };

    // The remaining dispatches share this immutable view. Check its ordered
    // hook keys once, before any prompt, model or tool can be processed.
    pub(crate) fn verify_hooks(&self, ctx: &CallContext<'_>) -> Result<()> {
        let bound = ctx.dependency_group::<Hooks>("hooks")?;
        if !bound
            .map(|m| m.key().name)
            .eq(self.hooks.iter().map(|(name, _)| *name))
        {
            return Err("hook group changed during turn".into());
        }
        Ok(())
    }

    async fn ordered<T>(
        &self,
        key: aios_kernel::ServiceKey,
        outbound: Outbound<'_>,
        operation: impl Future<Output = std::result::Result<Result<T>, aios_kernel::CallError>>,
    ) -> Result<T> {
        #[cfg(feature = "async-ipc")]
        if let Some((_, lane)) = self.lanes.iter().find(|(id, _)| *id == key) {
            return lane.run(outbound, async move { operation.await? }).await;
        }
        #[cfg(not(feature = "async-ipc"))]
        let _ = (key, outbound);
        operation.await?
    }
}
use aios_kernel::{ServiceFuture, ServiceOperation, StartContext};

pub trait AsyncInference: Send + Sync {
    fn infer_async<'a>(
        &'a self,
        request: ModelRequest,
        cancelled: &'a AtomicBool,
    ) -> ServiceFuture<'a, Result<InferenceResult>>;
}

pub trait AsyncTool: Send + Sync {
    #[cfg(feature = "async-ipc")]
    #[doc(hidden)]
    fn tool_lane(&self) -> Option<crate::adapter::WorkerLane> {
        None
    }

    /// Context-free, cancellation-safe equivalent of execute_in_turn.
    /// Stateful tools with their own routing keep the synchronous contract.
    fn execute_async<'a>(
        &'a self,
        call: ToolCall,
        cancelled: &'a AtomicBool,
    ) -> ServiceFuture<'a, Result<ToolOutcome>>;
}

pub trait AsyncTurnLoop: Send + Sync {
    /// The driver honours the async prompt/finish and observation protocols.
    fn supports_async_hooks(&self) -> bool {
        false
    }

    fn run_async<'a>(
        &'a self,
        ports: &'a mut TurnPorts<'_>,
        history: &'a mut Vec<Message>,
    ) -> ServiceFuture<'a, Result<String>>;
}

/// Evaluate once per binding set. Only the selected entry owns this decision.
/// Existing synchronous providers are never asked to implement a thread API.
pub(crate) fn cooperative_bindings(ctx: &StartContext<'_>) -> Result<Option<Arc<AsyncPlan>>> {
    let hooks = ctx.dependency_group::<Hooks>("hooks")?;
    let has_hooks = hooks.len() != 0;
    if ctx
            .dependency_group::<ContextEngine>("context-engine")?
            .len()
            != 0
        || ctx
            .dependency_group::<crate::SessionArchive>("session-archive")?
            .len()
            != 0
        || !ctx.with_dependency::<Loop, _>(|driver, _| driver.async_loop().is_some_and(|driver| !has_hooks || driver.supports_async_hooks()))?
        || !ctx.with_dependency::<Model, _>(|m, _| m.async_inference().is_some())?
        || !ctx.with_dependency::<Context, _>(|c, _| c.cooperative_build())?
        || !ctx.with_dependency::<Policy, _>(|p, _| p.cooperative_policy())?
        || !ctx.with_dependency::<ToolExecutor, _>(|d, _| d.direct_async())?
        // An interactive approval may wait on a user or external channel.
        // The synchronous approval contract owns that entire continuation.
        || !matches!(
            ctx.with_dependency::<Approval, _>(|_, _| ()),
            Err(aios_kernel::CallError::Unavailable(_))
        )
    {
        return Ok(None);
    }
    let mut plan = AsyncPlan::EMPTY;
    for member in ctx.dependency_group::<ToolCatalog>("catalogs")? {
        if !member.call(|p, _| {
            #[cfg(feature = "async-ipc")]
            if let Some(lane) = p.catalog_lane() {
                plan.lanes.push((member.key(), lane));
            }
            p.cooperative_listing()
        })? {
            return Ok(None);
        }
    }
    for member in ctx.dependency_group::<Tool>("tools")? {
        if !member.call(|p, _| {
            let Some(_async_tool) = p.async_tool() else {
                return false;
            };
            #[cfg(feature = "async-ipc")]
            if let Some(lane) = _async_tool.tool_lane() {
                plan.lanes.push((member.key(), lane));
            }
            true
        })? {
            return Ok(None);
        }
    }
    for hook in hooks {
        let Some(subscriptions) = hook.call(|provider, _| {
            if provider.observes_turn_end()
                || provider.transforms_model_transport()
                || provider.observes_model_calls()
            {
                return None;
            }
            let active = provider.async_hooks()?;
            #[cfg(feature = "async-ipc")]
            if let Some(lane) = active.hook_lane() {
                plan.lanes.push((hook.key(), lane));
            }
            Some(active.subscriptions())
        })?
        else {
            return Ok(None);
        };
        plan.hooks.push((hook.key().name, subscriptions));
    }
    Ok(Some(plan.into()))
}

struct PrepareCatalog<'a>(&'a HookContext, &'a AtomicBool);

impl ServiceOperation<ToolCatalog, Result<PreparedTools>> for PrepareCatalog<'_> {
    fn invoke<'a>(
        self,
        provider: &'a (dyn ToolListing + 'static),
        _: CallContext<'a>,
    ) -> ServiceFuture<'a, Result<PreparedTools>>
    where
        Self: 'a,
    {
        provider.prepare_async(self.0, self.1)
    }
}

struct BuildRequest<'a>(&'a [Message], Vec<ToolSpec>);

impl ServiceOperation<Context, Result<ModelRequest>> for BuildRequest<'_> {
    fn invoke<'a>(
        self,
        provider: &'a (dyn ContextBuilder + 'static),
        _: CallContext<'a>,
    ) -> ServiceFuture<'a, Result<ModelRequest>>
    where
        Self: 'a,
    {
        Box::pin(async move { provider.build(self.0, self.1) })
    }
}

struct Infer<'a>(ModelRequest, &'a AtomicBool);
type Prediction = (InferenceResult, Option<ContextModelRoute>);

impl ServiceOperation<Model, Result<Prediction>> for Infer<'_> {
    fn invoke<'a>(
        self,
        model: &'a (dyn Inference + 'static),
        _: CallContext<'a>,
    ) -> ServiceFuture<'a, Result<Prediction>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            let provider = model.async_inference().ok_or("model lost async support")?;
            let result = provider.infer_async(self.0, self.1).await?;
            Ok((result, model.context_model_route()))
        })
    }
}

struct Authorize<'a>(&'a HookContext, &'a ToolCall);

impl ServiceOperation<Policy, Result<PolicyDecision>> for Authorize<'_> {
    fn invoke<'a>(
        self,
        policy: &'a (dyn ToolPolicy + 'static),
        _: CallContext<'a>,
    ) -> ServiceFuture<'a, Result<PolicyDecision>>
    where
        Self: 'a,
    {
        Box::pin(async move { policy.authorize(self.0, self.1) })
    }
}

struct InvokeTool<'a> {
    tool: DependencyMember<'a, Tool>,
    call: ToolCall,
    cancelled: &'a AtomicBool,
    parent: Option<&'a aios_kernel::AsyncServiceContinuation<'a>>,
    called: Option<&'a AtomicBool>,
    plan: &'a AsyncPlan,
}

impl ServiceOperation<ToolExecutor, Result<ToolOutcome>> for InvokeTool<'_> {
    fn invoke<'a>(
        self,
        dispatcher: &'a (dyn ToolDispatcher + 'static),
        _: CallContext<'a>,
    ) -> ServiceFuture<'a, Result<ToolOutcome>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            if !dispatcher.direct_async() {
                return Err("tool dispatcher requires a synchronous continuation".into());
            }
            if let Some(called) = self.called {
                called.store(true, Ordering::Release);
            }
            let invoke = self
                .tool
                .call_continued_operation(self.parent, Execute(&self.call, self.cancelled));
            self.plan
                .ordered(self.tool.key(), Outbound::Execute(&self.call), invoke)
                .await
        })
    }
}
struct Execute<'a>(&'a ToolCall, &'a AtomicBool);
impl ServiceOperation<Tool, Result<ToolOutcome>> for Execute<'_> {
    fn invoke<'a>(
        self,
        handler: &'a (dyn ToolProvider + 'static),
        _: CallContext<'a>,
    ) -> ServiceFuture<'a, Result<ToolOutcome>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            if self.1.load(Ordering::Acquire) {
                return Err("turn cancelled".into());
            }
            handler
                .async_tool()
                .ok_or("tool lost async support")?
                .execute_async(self.0.clone(), self.1)
                .await
        })
    }
}

impl TurnPorts<'_> {
    /// A catalog can share a serial channel with its tools. Await its turn
    /// instead of treating a concurrent tool call as a failed catalog lookup.
    pub async fn request_async(&mut self, history: &[Message]) -> Result<ModelRequest> {
        if self.tools.get_mut().is_none() {
            let mut bound = BoundTools::default();
            for catalog in self.ctx.dependency_group::<ToolCatalog>("catalogs")? {
                let op = catalog.call_operation(PrepareCatalog(self.identity, self.cancelled));
                let prepared = self
                    .async_plan
                    .ordered(catalog.key(), Outbound::Catalog, op)
                    .await?;
                bound.add(catalog.key().name, prepared)?;
            }
            self.tools.replace(Some(bound));
        }
        self.ctx
            .with_operation_async::<Context, _>(BuildRequest(history, self.tool_specs()?))
            .await?
    }

    pub async fn infer_async(&mut self, mut request: ModelRequest) -> Result<InferenceResult> {
        if !self.async_plan.hooks.is_empty() {
            return self.infer_hooked(request).await;
        }
        self.begin_inference()?;
        self.session
            .project_inbox(&mut request.messages, &self.current.borrow());
        let (result, route) = self
            .ctx
            .with_operation_async::<Model, _>(Infer(request, self.cancelled))
            .await??;
        self.check_cancelled()?;
        self.observed_model_route.replace(Some(route));
        self.accept_inference(result)
    }

    pub async fn invoke_async(&mut self, call: ToolCall) -> Result<ToolOutcome> {
        let binding = match self.prepare_tool(&call)? {
            PreparedCall::Bound(binding) => binding,
            PreparedCall::Denied(denied) => return Ok(self.report_async(&call, denied).await),
        };
        if !self.async_plan.hooks.is_empty() {
            let outcome = self.invoke_hooked(call.clone(), binding).await?;
            return Ok(self.report_async(&call, outcome).await);
        }
        let decision = self
            .ctx
            .with_operation_async::<Policy, _>(Authorize(self.identity, &call))
            .await??;
        if let Some(denied) = resolve_policy(self.ctx, self.identity, &call, Vec::new(), decision)?
        {
            return Ok(self.report(&call, denied));
        }
        let tool = self
            .ctx
            .dependency_group::<Tool>("tools")?
            .find(|member| member.key().name == binding)
            .ok_or("listed tool has no matching handler binding")?;
        let outcome = self
            .ctx
            .with_operation_async::<ToolExecutor, _>(InvokeTool {
                tool,
                call: call.clone(),
                cancelled: self.cancelled,
                parent: None,
                called: None,
                plan: self.async_plan,
            })
            .await??;
        self.check_cancelled()?;
        Ok(self.report(&call, outcome))
    }
}

impl AsyncTurnLoop for RustLoop {
    fn supports_async_hooks(&self) -> bool {
        true
    }

    fn run_async<'a>(
        &'a self,
        ports: &'a mut TurnPorts<'_>,
        history: &'a mut Vec<Message>,
    ) -> ServiceFuture<'a, Result<String>> {
        Box::pin(async move {
            for step in 0..self.max_steps {
                ports.check_cancelled()?;
                ports.observe_async(&Observation::Step(step)).await;
                let request = ports.request_async(history).await?;
                match ports.infer_async(request).await? {
                    InferenceResult::Answer(answer) => {
                        history.push(Message::Assistant(answer.clone()));
                        let decision = ports.before_finish_async(&answer).await?;
                        if let Some(answer) = TurnPorts::advance_history(history, answer, decision)?
                        {
                            return Ok(answer);
                        }
                    }
                    InferenceResult::Calls(calls) => {
                        history.push(Message::Calls(calls.clone()));
                        for call in calls {
                            let id = call.id.clone();
                            let outcome = ports.invoke_async(call).await?;
                            history.push(Message::ToolResult { id, outcome });
                        }
                    }
                }
            }
            Err("agent reached its step limit".into())
        })
    }
}
