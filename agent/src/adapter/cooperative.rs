//! Yield across the original adapter protocol. No private plugin handles
//! escape kernel admission; all callbacks are scoped by the requesting port.
use super::*;
use aios_kernel::ServiceFuture;
use process::{Exchange, Incoming};
use std::sync::atomic::AtomicBool;

impl ForeignPlugin {
    pub(super) fn shared_lane(&self) -> Option<WorkerLane> {
        Some(self.peer.lane(
            self.instance?,
            self.capabilities.contains(&Capability::CancellableTool),
        ))
    }

    pub(super) async fn start_async(
        &self,
        method: &str,
        input: Value,
        controlled: bool,
    ) -> Result<Exchange> {
        let (method, input) = self.wire_request(method, input);
        self.peer
            .start_async(method, input, self.instance, controlled)
            .await
    }
}

impl crate::AsyncTool for ForeignPlugin {
    fn tool_lane(&self) -> Option<WorkerLane> {
        self.shared_lane()
    }

    fn execute_async<'a>(
        &'a self,
        call: ToolCall,
        cancelled: &'a AtomicBool,
    ) -> ServiceFuture<'a, Result<ToolOutcome>> {
        Box::pin(async move {
            if cancelled.load(Ordering::Acquire) {
                return Err("turn cancelled".into());
            }
            let value = self
                .start_async(
                    "tool.execute",
                    serde_json::to_value(call)?,
                    self.capabilities.contains(&Capability::CancellableTool),
                )
                .await?
                .leaf()
                .await?;
            Ok(serde_json::from_value(value)?)
        })
    }
}

use crate::{AsyncToolView, HookSubscriptions, NextModel};

impl ForeignPlugin {
    async fn event(&self, method: &str, input: Value) -> Result<Value> {
        self.start_async(method, input, false).await?.leaf().await
    }

    async fn wrapper<F: Future<Output = Result<Value>> + Send>(
        &self,
        method: &str,
        input: Value,
        controlled: bool,
        next: impl FnOnce(Value) -> F + Send,
    ) -> Result<Value> {
        let mut next = Some(next);
        let mut request = self.start_async(method, input, controlled).await?;
        loop {
            match request.next().await? {
                Incoming::Complete(value) => return Ok(value),
                Incoming::Callback(method, args) => {
                    if method != "hook.next" {
                        request
                            .respond(async { Err("callback is outside the hook grant".into()) })
                            .await?;
                        continue;
                    }
                    let callback =
                        async { next.take().ok_or("hook continuation used twice")?(args).await };
                    if controlled {
                        // A tool wrapper (e.g. DSH timeout policy) expects a
                        // failed outcome from next(), not a rejected promise.
                        request.respond_with_cancel(callback, || Ok(json!({
                            "failed":true,"code":"TOOL_CANCELLED","data":"tool cancelled by wrapper",
                        }))).await?;
                    } else {
                        request.respond(callback).await?;
                    }
                }
            }
        }
    }
}

fn tool_input(view: AsyncToolView<'_>) -> Value {
    json!({"context":view.context, "call":view.call, "tools":view.tools})
}

fn after_input(
    view: AsyncToolView<'_>,
    dispatch: ToolDispatchReport<'_>,
    outcome: &ToolOutcome,
) -> Result<Value> {
    let mut body = tool_input(view);
    body["outcome"] = serde_json::to_value(outcome)?;
    body["observed"] = serde_json::to_value(dispatch.initial)?;
    body["handler_called"] = dispatch.handler_called.into();
    Ok(body)
}

impl WorkerLane {
    pub(crate) async fn run<T>(
        &self,
        outbound: crate::ports::Outbound<'_>,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        use crate::ports::Outbound::*;
        self.ordered(
            || {
                Ok(match outbound {
                    Catalog => ("tool.list", Value::Null),
                    Execute(call) => ("tool.execute", serde_json::to_value(call)?),
                    Before(view) => ("hook.before_tool", tool_input(view)),
                    Guard(view) => ("hook.guard_tool", tool_input(view)),
                    Around(view) => ("hook.around_tool", tool_input(view)),
                    After(view, dispatch, outcome) => {
                        ("hook.after_tool", after_input(view, dispatch, outcome)?)
                    }
                })
            },
            operation,
        )
        .await
    }
}

impl crate::AsyncHooks for ForeignPlugin {
    fn hook_lane(&self) -> Option<WorkerLane> {
        self.shared_lane()
    }

    fn subscriptions(&self) -> HookSubscriptions {
        let has = |c| self.capabilities.contains(&c);
        HookSubscriptions {
            prompt: has(Capability::BeforePrompt) || has(Capability::BeforeRun),
            finish: has(Capability::BeforeFinish),
            observe: has(Capability::Observe),
            before_model: has(Capability::BeforeModel),
            around_model: has(Capability::AroundModel),
            before_tool: has(Capability::BeforeTool),
            guard_tool: has(Capability::GuardTool),
            around_tool: has(Capability::AroundTool),
            after_tool: has(Capability::AfterTool),
        }
    }

    fn prompt<'a>(
        &'a self,
        context: &'a HookContext,
        input: &'a str,
        history: &'a [Message],
    ) -> ServiceFuture<'a, Result<PromptEffect>> {
        Box::pin(async move {
            let mut body = json!({"context":context,"input":input});
            if self.capabilities.contains(&Capability::BeforeRun) {
                body["history"] = serde_json::to_value(history)?;
            }
            Ok(serde_json::from_value(
                self.event("hook.before_prompt", body).await?,
            )?)
        })
    }

    fn finish<'a>(
        &'a self,
        context: &'a HookContext,
        answer: &'a str,
        continued: bool,
    ) -> ServiceFuture<'a, Result<FinishEffect>> {
        Box::pin(async move {
            let body = json!({"context":context,"answer":answer,"continued":continued});
            Ok(serde_json::from_value(
                self.event("hook.before_finish", body).await?,
            )?)
        })
    }

    fn observe<'a>(
        &'a self,
        context: &'a HookContext,
        event: &'a Observation,
    ) -> ServiceFuture<'a, Result<()>> {
        Box::pin(async move {
            self.event("hook.observe", json!({"context":context, "event":event}))
                .await?;
            Ok(())
        })
    }

    fn before_model<'a>(
        &'a self,
        context: &'a HookContext,
        request: &'a ModelRequest,
    ) -> ServiceFuture<'a, Result<Gate<ModelRequest>>> {
        Box::pin(async move {
            let body = json!({"context":context,"request":request});
            Ok(serde_json::from_value(
                self.event("hook.before_model", body).await?,
            )?)
        })
    }

    fn around_model<'a>(
        &'a self,
        context: &'a HookContext,
        request: ModelRequest,
        next: NextModel<'a>,
    ) -> ServiceFuture<'a, Result<InferenceResult>> {
        Box::pin(async move {
            let body = json!({"context":context,"request":request});
            let value = self
                .wrapper("hook.around_model", body, false, move |args| async move {
                    Ok(serde_json::to_value(
                        next(serde_json::from_value(args)?).await?,
                    )?)
                })
                .await?;
            Ok(serde_json::from_value(value)?)
        })
    }

    fn before_tool<'a>(
        &'a self,
        view: AsyncToolView<'a>,
    ) -> ServiceFuture<'a, Result<PreToolEffect>> {
        Box::pin(async move {
            pre_tool_response(self.event("hook.before_tool", tool_input(view)).await?)
        })
    }

    fn guard_tool<'a>(
        &'a self,
        view: AsyncToolView<'a>,
    ) -> ServiceFuture<'a, Result<Option<ToolOutcome>>> {
        Box::pin(async move {
            Ok(serde_json::from_value(
                self.event("hook.guard_tool", tool_input(view)).await?,
            )?)
        })
    }

    fn around_tool<'a>(
        &'a self,
        view: AsyncToolView<'a>,
        next: ServiceFuture<'a, Result<ToolOutcome>>,
    ) -> ServiceFuture<'a, Result<ToolOutcome>> {
        Box::pin(async move {
            let value = self
                .wrapper(
                    "hook.around_tool",
                    tool_input(view),
                    true,
                    move |_| async move { Ok(serde_json::to_value(next.await?)?) },
                )
                .await?;
            Ok(serde_json::from_value(value)?)
        })
    }

    fn after_tool<'a>(
        &'a self,
        view: AsyncToolView<'a>,
        dispatch: ToolDispatchReport<'a>,
        outcome: &'a ToolOutcome,
    ) -> ServiceFuture<'a, Result<PostToolEffect>> {
        Box::pin(async move {
            let body = after_input(view, dispatch, outcome)?;
            post_tool_response(self.event("hook.after_tool", body).await?)
        })
    }
}

impl crate::AsyncTurnLoop for ForeignPlugin {
    fn supports_async_hooks(&self) -> bool {
        true
    }

    fn run_async<'a>(
        &'a self,
        ports: &'a mut TurnPorts<'_>,
        history: &'a mut Vec<Message>,
    ) -> ServiceFuture<'a, Result<String>> {
        Box::pin(async move {
            let mut input = serde_json::to_value(ports.request_async(history).await?)?;
            if self.capabilities.contains(&Capability::LoopIdentity) {
                input["identity"] = serde_json::to_value(ports.identity())?;
            }
            let mut request = self.start_async("loop.run", input, false).await?;
            let mut observed = Vec::new();
            loop {
                ports.check_cancelled()?;
                match request.next().await? {
                    Incoming::Complete(value) => {
                        return accept_loop_result(
                            ports,
                            history,
                            serde_json::from_value(value)?,
                            observed,
                        );
                    }
                    Incoming::Callback(method, args) => {
                        request
                            .respond(loop_callback(ports, &mut observed, method, args))
                            .await?;
                    }
                }
            }
        })
    }
}

async fn loop_callback(
    ports: &mut TurnPorts<'_>,
    observed: &mut Vec<Message>,
    method: String,
    args: Value,
) -> Result<Value> {
    match method.as_str() {
        "model.infer" => {
            let result = ports.infer_async(serde_json::from_value(args)?).await?;
            observed.push(match &result {
                InferenceResult::Answer(answer) => Message::Assistant(answer.clone()),
                InferenceResult::Calls(calls) => Message::Calls(calls.clone()),
            });
            Ok(serde_json::to_value(result)?)
        }
        "tool.execute" => {
            let call: ToolCall = serde_json::from_value(args)?;
            let id = call.id.clone();
            let outcome = ports.invoke_async(call).await?;
            observed.push(Message::ToolResult {
                id,
                outcome: outcome.clone(),
            });
            Ok(serde_json::to_value(outcome)?)
        }
        "loop.before_finish" => {
            let answer: String = serde_json::from_value(args)?;
            let decision = ports.before_finish_async(&answer).await?;
            match &decision {
                FinishDecision::Complete => {}
                FinishDecision::Continue(feedback) => {
                    observed.push(Message::Steering(feedback.clone()))
                }
                FinishDecision::ContinueUser(inputs) => {
                    observed.extend(inputs.iter().cloned().map(Message::User))
                }
            }
            Ok(serde_json::to_value(decision)?)
        }
        _ => Err("callback is outside the Loop grant".into()),
    }
}
