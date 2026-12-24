//! Evaluate the subscription plan once per admitted assembly. Each operation
//! still resolves a declared edge and passes normal service admission.
use super::*;
use aios_kernel::{AsyncServiceContinuation as Frame, WrappedServiceOperation};
use std::sync::Mutex;

#[derive(Clone, Copy, Default)]
pub struct HookSubscriptions {
    pub prompt: bool,
    pub finish: bool,
    pub observe: bool,
    pub before_model: bool,
    pub around_model: bool,
    pub before_tool: bool,
    pub guard_tool: bool,
    pub around_tool: bool,
    pub after_tool: bool,
}

pub(crate) type HookBinding = (Option<&'static str>, HookSubscriptions);

#[derive(Clone, Copy)]
pub struct AsyncToolView<'a> {
    pub context: &'a HookContext,
    pub call: &'a ToolCall,
    pub tools: &'a [ToolSpec],
}

pub type NextModel<'a> =
    Box<dyn FnOnce(ModelRequest) -> ServiceFuture<'a, Result<InferenceResult>> + Send + 'a>;

/// Opt-in equivalent of the synchronous hook contract. Both continuations
/// are single-use, borrowed, and cannot be moved into a background task.
/// Implement only the subscribed phases. A missing implementation returns
/// an error, never an accidental authorization to continue. Observers do
/// not decide the result. Keep subscriptions fixed for this activation.
pub trait AsyncHooks: Send + Sync {
    #[cfg(feature = "async-ipc")]
    #[doc(hidden)]
    fn hook_lane(&self) -> Option<crate::adapter::WorkerLane> {
        None
    }

    fn subscriptions(&self) -> HookSubscriptions;
    fn prompt<'a>(
        &'a self,
        _context: &'a HookContext,
        _input: &'a str,
        _history: &'a [Message],
    ) -> ServiceFuture<'a, Result<PromptEffect>> {
        unimplemented_hook("prompt")
    }

    fn finish<'a>(
        &'a self,
        _context: &'a HookContext,
        _answer: &'a str,
        _continued: bool,
    ) -> ServiceFuture<'a, Result<FinishEffect>> {
        unimplemented_hook("finish")
    }

    fn observe<'a>(
        &'a self,
        _context: &'a HookContext,
        _event: &'a Observation,
    ) -> ServiceFuture<'a, Result<()>> {
        unimplemented_hook("observe")
    }

    fn before_model<'a>(
        &'a self,
        _context: &'a HookContext,
        _request: &'a ModelRequest,
    ) -> ServiceFuture<'a, Result<Gate<ModelRequest>>> {
        unimplemented_hook("before_model")
    }

    fn around_model<'a>(
        &'a self,
        _context: &'a HookContext,
        _request: ModelRequest,
        _next: NextModel<'a>,
    ) -> ServiceFuture<'a, Result<InferenceResult>> {
        unimplemented_hook("around_model")
    }

    fn before_tool<'a>(
        &'a self,
        _view: AsyncToolView<'a>,
    ) -> ServiceFuture<'a, Result<PreToolEffect>> {
        unimplemented_hook("before_tool")
    }

    fn guard_tool<'a>(
        &'a self,
        _view: AsyncToolView<'a>,
    ) -> ServiceFuture<'a, Result<Option<ToolOutcome>>> {
        unimplemented_hook("guard_tool")
    }

    fn around_tool<'a>(
        &'a self,
        _view: AsyncToolView<'a>,
        _next: ServiceFuture<'a, Result<ToolOutcome>>,
    ) -> ServiceFuture<'a, Result<ToolOutcome>> {
        unimplemented_hook("around_tool")
    }

    fn after_tool<'a>(
        &'a self,
        _view: AsyncToolView<'a>,
        _dispatch: ToolDispatchReport<'a>,
        _outcome: &'a ToolOutcome,
    ) -> ServiceFuture<'a, Result<PostToolEffect>> {
        unimplemented_hook("after_tool")
    }
}

fn unimplemented_hook<T>(name: &'static str) -> ServiceFuture<'static, Result<T>> {
    Box::pin(async move {
        Err(format!("missing async implementation for subscribed hook {name}").into())
    })
}

fn port(provider: &dyn HookProvider) -> Result<&dyn AsyncHooks> {
    provider
        .async_hooks()
        .ok_or_else(|| "hook lost async support".into())
}

macro_rules! operation {
    ($name:ident<$life:lifetime>($($arg:ident : $ty:ty),+), $method:ident -> $output:ty) => {
        struct $name<$life>($($ty),+);
        impl ServiceOperation<Hooks, Result<$output>> for $name<'_> {
            fn invoke<'a>(self, provider: &'a (dyn HookProvider + 'static), _: CallContext<'a>)
                -> ServiceFuture<'a, Result<$output>> where Self: 'a {
                let Self($($arg),+) = self;
                match port(provider) {
                    Ok(p) => p.$method($($arg),+),
                    Err(error) => Box::pin(async move { Err(error) }),
                }
            }
        }
    };
}

operation!(Prompt<'b>(c: &'b HookContext, input: &'b str, history: &'b [Message]), prompt -> PromptEffect);
operation!(Finish<'b>(c: &'b HookContext, answer: &'b str, continued: bool), finish -> FinishEffect);
operation!(Observe<'b>(c: &'b HookContext, event: &'b Observation), observe -> ());
operation!(BeforeModel<'b>(c: &'b HookContext, request: &'b ModelRequest), before_model -> Gate<ModelRequest>);
operation!(BeforeTool<'b>(view: AsyncToolView<'b>), before_tool -> PreToolEffect);
operation!(Guard<'b>(view: AsyncToolView<'b>), guard_tool -> Option<ToolOutcome>);
operation!(AfterTool<'b>(view: AsyncToolView<'b>, report: ToolDispatchReport<'b>, outcome: &'b ToolOutcome), after_tool -> PostToolEffect);

impl<'a> TurnPorts<'a> {
    fn selected(
        &self,
        subscribed: fn(&HookSubscriptions) -> bool,
    ) -> Result<impl Iterator<Item = DependencyMember<'a, Hooks>> + use<'a>> {
        let members = self.ctx.dependency_group::<Hooks>("hooks")?;
        if members.len() != self.async_plan.hooks.len() {
            return Err("hook group changed during turn".into());
        }
        Ok(members
            .zip(&self.async_plan.hooks)
            .filter_map(move |(hook, (name, plan))| {
                // Both lists come from the same admitted, immutable binding set.
                debug_assert_eq!(hook.key().name, *name);
                subscribed(plan).then_some(hook)
            }))
    }

    pub async fn observe_async(&mut self, event: &Observation) {
        if !self.async_plan.hooks.is_empty()
            && let Ok(hooks) = self.selected(|p| p.observe)
        {
            for hook in hooks {
                // Observations have no authority over a turn.
                let _ = hook.call_operation(Observe(self.identity, event)).await;
            }
        }
    }

    async fn prompt_effects(&mut self, input: &str, history: &[Message]) -> Result<Option<String>> {
        self.check_cancelled()?;
        let mut context = Vec::new();
        for hook in self.selected(|p| p.prompt)? {
            let effect = hook
                .call_operation(Prompt(self.identity, input, history))
                .await??;
            if effect.cancel {
                self.cancelled.store(true, Ordering::Release);
                return Err("turn cancelled by prompt hook".into());
            }
            if let Some(reason) = effect.deny {
                return Ok(Some(reason));
            }
            context.extend(context_fragments(hook.key().name, effect.context));
        }
        self.hook_context.get_mut().extend(context);
        Ok(None)
    }

    pub(crate) async fn prepare_prompt_async(
        &mut self,
        input: &str,
        history: &[Message],
    ) -> Result<()> {
        if self.async_plan.hooks.is_empty() {
            return self.check_cancelled();
        }
        if let Some(reason) = self.prompt_effects(input, history).await? {
            return Err(reason.into());
        }
        Ok(())
    }

    async fn steering_async(&mut self, inputs: Vec<(usize, String)>) -> Result<Vec<String>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let mut history = self.steering_history();
        let mut approved = Vec::new();
        for (index, input) in inputs {
            if let Some(reason) = self.prompt_effects(&input, &history).await? {
                self.session.reject_steering(index, reason);
            } else {
                history.push(Message::User(input.clone()));
                approved.push(input);
            }
        }
        Ok(approved)
    }

    pub async fn before_finish_async(&mut self, answer: &str) -> Result<FinishDecision> {
        if self.async_plan.hooks.is_empty() {
            return self.before_finish(answer);
        }
        let continued = self.check_finish(answer)?;
        let mut feedback = Vec::new();
        for hook in self.selected(|p| p.finish)? {
            let effect = hook
                .call_operation(Finish(self.identity, answer, continued))
                .await??;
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
            let messages = self.steering_async(inputs).await?;
            if !messages.is_empty() {
                return Ok(self.continue_user(messages));
            }
        }
    }

    pub(super) async fn infer_hooked(
        &mut self,
        mut request: ModelRequest,
    ) -> Result<InferenceResult> {
        self.check_inference()?;
        let steering = self
            .steering_async(self.session.take_steering(false)?)
            .await?;
        self.session
            .prepare_inbox_projection(self.current.get_mut().len(), steering);
        self.session
            .project_inbox(&mut request.messages, self.current.get_mut());
        request
            .context
            .extend(self.hook_context.get_mut().iter().cloned());
        for hook in self.selected(|p| p.before_model)? {
            let gate = hook
                .call_operation(BeforeModel(self.identity, &request))
                .await??;
            self.apply_model_gate(&mut request, gate)?;
        }
        self.check_cancelled()?;
        let wrappers: Vec<_> = self.selected(|p| p.around_model)?.collect();
        let result = if wrappers.is_empty() {
            let (result, route) = self
                .ctx
                .with_operation_async::<Model, _>(Infer(request, self.cancelled))
                .await??;
            self.observed_model_route.replace(Some(route));
            result
        } else {
            let route = Mutex::new(None);
            let result = ModelChain {
                ctx: self.ctx,
                identity: self.identity,
                cancelled: self.cancelled,
                wrappers: &wrappers,
                route: &route,
            }
            .run(request, None)
            .await?;
            if let Some(route) = route.into_inner().expect("model route") {
                self.observed_model_route.replace(Some(route));
            }
            result
        };
        self.check_cancelled()?;
        self.accept_inference(result)
    }

    pub(super) async fn report_async(
        &mut self,
        call: &ToolCall,
        outcome: ToolOutcome,
    ) -> ToolOutcome {
        if self.async_plan.hooks.is_empty() {
            return self.report(call, outcome);
        }
        self.current.get_mut().push(Message::ToolResult {
            id: call.id.clone(),
            outcome: outcome.clone(),
        });
        self.observe_async(&Observation::ToolFinished {
            id: call.id.clone(),
            failed: outcome.failed,
        })
        .await;
        outcome
    }

    pub(super) async fn invoke_hooked(
        &mut self,
        mut call: ToolCall,
        binding: Option<&'static str>,
    ) -> Result<ToolOutcome> {
        let tools = self.tool_specs()?;
        let mut edits = ToolEdits::default();
        for hook in self.selected(|p| p.before_tool)? {
            let view = AsyncToolView {
                context: self.identity,
                call: &call,
                tools: &tools,
            };
            let effect = self
                .async_plan
                .ordered(
                    hook.key(),
                    Outbound::Before(view),
                    hook.call_operation(BeforeTool(view)),
                )
                .await?;
            self.contribute(hook.key().name, effect.context);
            if let Some(denial) = edits.apply(
                &mut call,
                effect.gate,
                effect.cancel_call,
                Some(self.cancelled),
            )? {
                return Ok(denial);
            }
        }
        self.check_cancelled()?;
        let decision = self
            .ctx
            .with_operation_async::<Policy, _>(Authorize(self.identity, &call))
            .await??;
        if let Some(denied) =
            resolve_policy(self.ctx, self.identity, &call, edits.approvals, decision)?
        {
            return Ok(denied);
        }
        let view = AsyncToolView {
            context: self.identity,
            call: &call,
            tools: &tools,
        };
        for hook in self.selected(|p| p.guard_tool)? {
            if let Some(denial) = self
                .async_plan
                .ordered(
                    hook.key(),
                    Outbound::Guard(view),
                    hook.call_operation(Guard(view)),
                )
                .await?
            {
                if !denial.failed {
                    return Err("a tool guard can only deny".into());
                }
                return Ok(denial);
            }
        }
        let wrappers: Vec<_> = self.selected(|p| p.around_tool)?.collect();
        let called = AtomicBool::new(false);
        let initial = ToolChain {
            ctx: self.ctx,
            view,
            cancelled: self.cancelled,
            binding,
            wrappers: &wrappers,
            called: &called,
            plan: self.async_plan,
        }
        .run(None)
        .await?;
        self.check_cancelled()?;
        let dispatch = ToolDispatchReport {
            handler_called: called.load(Ordering::Acquire),
            initial: &initial,
        };
        let mut outcome = initial.clone();
        for hook in self.selected(|p| p.after_tool)? {
            let effect = self
                .async_plan
                .ordered(
                    hook.key(),
                    Outbound::After(view, dispatch, &outcome),
                    hook.call_operation(AfterTool(view, dispatch, &outcome)),
                )
                .await?;
            if effect.cancel {
                self.cancelled.store(true, Ordering::Release);
                return Err("turn cancelled by tool result hook".into());
            }
            self.contribute(hook.key().name, effect.context);
            if let Some(replacement) = effect.outcome {
                outcome = replacement;
            }
        }
        Ok(outcome)
    }
}

struct ToolChain<'a> {
    ctx: &'a CallContext<'a>,
    view: AsyncToolView<'a>,
    cancelled: &'a AtomicBool,
    binding: Option<&'static str>,
    wrappers: &'a [DependencyMember<'a, Hooks>],
    called: &'a AtomicBool,
    plan: &'a AsyncPlan,
}

impl<'a> ToolChain<'a> {
    fn run(self, parent: Option<&'a Frame<'a>>) -> ServiceFuture<'a, Result<ToolOutcome>> {
        Box::pin(async move {
            if let Some((hook, rest)) = self.wrappers.split_first() {
                return self
                    .plan
                    .ordered(
                        hook.key(),
                        Outbound::Around(self.view),
                        hook.call_wrapped_operation(
                            parent,
                            Self {
                                wrappers: rest,
                                ..self
                            },
                        ),
                    )
                    .await;
            }
            if self.cancelled.load(Ordering::Acquire) {
                return Err("turn cancelled".into());
            }
            let tool = self
                .ctx
                .dependency_group::<Tool>("tools")?
                .find(|member| member.key().name == self.binding)
                .ok_or("listed tool has no matching handler binding")?;
            self.ctx
                .with_continued_operation::<ToolExecutor, _>(
                    parent,
                    InvokeTool {
                        tool,
                        call: self.view.call.clone(),
                        cancelled: self.cancelled,
                        parent,
                        called: Some(self.called),
                        plan: self.plan,
                    },
                )
                .await?
        })
    }
}

impl WrappedServiceOperation<Hooks, Result<ToolOutcome>> for ToolChain<'_> {
    fn invoke<'a>(
        self,
        provider: &'a (dyn HookProvider + 'static),
        frame: &'a Frame<'a>,
    ) -> ServiceFuture<'a, Result<ToolOutcome>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            let view = self.view;
            port(provider)?
                .around_tool(view, self.run(Some(frame)))
                .await
        })
    }
}

struct ModelChain<'a> {
    ctx: &'a CallContext<'a>,
    identity: &'a HookContext,
    cancelled: &'a AtomicBool,
    wrappers: &'a [DependencyMember<'a, Hooks>],
    route: &'a Mutex<Option<Option<ContextModelRoute>>>,
}

impl<'a> ModelChain<'a> {
    fn run(
        self,
        request: ModelRequest,
        parent: Option<&'a Frame<'a>>,
    ) -> ServiceFuture<'a, Result<InferenceResult>> {
        Box::pin(async move {
            if let Some((hook, rest)) = self.wrappers.split_first() {
                let remaining = Self {
                    wrappers: rest,
                    ..self
                };
                return hook
                    .call_wrapped_operation(parent, (remaining, request))
                    .await?;
            }
            if self.cancelled.load(Ordering::Acquire) {
                return Err("turn cancelled".into());
            }
            let (result, route) = self
                .ctx
                .with_continued_operation::<Model, _>(parent, Infer(request, self.cancelled))
                .await??;
            *self.route.lock().expect("model route") = Some(route);
            Ok(result)
        })
    }
}

impl WrappedServiceOperation<Hooks, Result<InferenceResult>> for (ModelChain<'_>, ModelRequest) {
    fn invoke<'a>(
        self,
        provider: &'a (dyn HookProvider + 'static),
        frame: &'a Frame<'a>,
    ) -> ServiceFuture<'a, Result<InferenceResult>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            let (chain, request) = self;
            let identity = chain.identity;
            port(provider)?
                .around_model(
                    identity,
                    request,
                    Box::new(move |r| chain.run(r, Some(frame))),
                )
                .await
        })
    }
}
