#![cfg(feature = "agent")]
mod support;
use aios_agent::{
    Entry, Inference, InferenceResult, Message, Model, ModelRequest, Result, Ticket, ToolCall,
    TurnStatus,
    composition::{AgentLayout, Binding},
    register_native,
};
use aios_kernel::{ComponentSelection, Kernel, KernelBuilder, Manifest};
use plugin_dylib_host::Host;
use serde_json::json;
use std::{path::Path, sync::atomic::AtomicBool, thread, time::Instant};
use support::*;

/// Only inference is scripted. Entry, session ownership, loop, tool routing
/// and hook dispatch are the same code used by aios-agent.
struct ModelStub;
#[cfg(feature = "shared-runtime")]
impl aios_agent::AsyncInference for ModelStub {
    fn infer_async<'a>(
        &'a self,
        req: ModelRequest,
        c: &'a AtomicBool,
    ) -> aios_kernel::ServiceFuture<'a, Result<InferenceResult>> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            self.infer(req, c)
        })
    }
}
impl Inference for ModelStub {
    #[cfg(feature = "shared-runtime")]
    fn async_inference(&self) -> Option<&dyn aios_agent::AsyncInference> {
        Some(self)
    }

    fn delegated_model(&self) -> Option<(&str, &str)> {
        Some(("fixture", "text"))
    }
    fn infer(&self, req: ModelRequest, _: &AtomicBool) -> Result<InferenceResult> {
        let prior = req
            .messages
            .iter()
            .filter(|m| matches!(m, Message::Assistant(_)))
            .count();
        match req.messages.last() {
            Some(Message::User(s)) if req.tools.iter().any(|t| t.name == "echo") => {
                Ok(InferenceResult::Calls(vec![ToolCall {
                    id: format!("e-{prior}"),
                    name: "echo".into(),
                    arguments: json!({"text":s}),
                }]))
            }
            Some(Message::User(_)) => Ok(InferenceResult::Answer(format!("no-tool/{prior}"))),
            Some(Message::ToolResult { outcome, .. }) if !outcome.failed => {
                Ok(InferenceResult::Answer(format!(
                    "{}/prior-{prior}",
                    outcome.data.as_str().ok_or("missing output")?
                )))
            }
            #[cfg(feature = "shared-runtime")]
            Some(Message::ToolResult { outcome, .. }) if outcome.failed => {
                Ok(InferenceResult::Answer(format!("refused:{}", outcome.data)))
            }
            _ => Err("unexpected model input".into()),
        }
    }
}
fn apply(k: &Kernel, image: Option<&Path>) -> u64 {
    let mut base: Vec<_> = ["agent-ledger", "agent-context", "model"]
        .map(ComponentSelection::new)
        .into();
    let mut tools = Vec::new();
    if let Some(path) = image {
        base.push(selection(
            "echo",
            path,
            path.parent().unwrap().to_str().unwrap(),
        ));
        tools.push(Binding {
            component: "echo",
            address: "echo",
        });
    }
    AgentLayout {
        driver: Binding {
            component: "rust-loop",
            address: "rust",
        },
        base: &base,
        tools: &tools,
        hooks: &tools,
        context_engine: None,
    }
    .apply(k, SCOPE, k.registry(SCOPE).as_ref())
    .unwrap()
}

fn submit(k: &Kernel, session: &str, key: &str) -> Ticket {
    k.service::<Entry>(SCOPE)
        .unwrap()
        .call(|entry, ctx| entry.submit(ctx, session, key.into(), key.into()))
        .unwrap()
        .unwrap()
}
fn finish(k: &Kernel, t: &Ticket) -> String {
    let start = Instant::now();
    loop {
        let status = k
            .service::<Entry>(SCOPE)
            .unwrap()
            .call(|e, ctx| e.follow(ctx, t))
            .unwrap()
            .unwrap();
        match status {
            TurnStatus::Completed(answer) => return answer,
            TurnStatus::Pending if start.elapsed() < WAIT => thread::yield_now(),
            other => panic!("unexpected turn result {other:?}"),
        }
    }
}

#[test]
fn real_rust_loop_keeps_the_session_and_binds_tool_catalog_and_hook_together() {
    let lab = Lab::new();
    let a = lab.build("traced.rs", "one");
    let dir = a.parent().unwrap();
    let b = lab.build("traced.rs", "two");
    let h = Host::new(BUDGET, 2, WAIT).unwrap();
    let mut builder = KernelBuilder::new();
    #[cfg(feature = "shared-runtime")]
    let _runtime = {
        use aios_kernel::{BlockingLimits, QueueLimits};
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let executor = rt.handle().clone();
        let limit = 2.try_into().unwrap();
        builder
            .blocking_pool(
                BlockingLimits::new(limit, QueueLimits::new(4, 4096).unwrap())
                    .with_async_concurrency(limit),
            )
            .async_task_executor(move |job| {
                drop(executor.spawn(job));
            });
        rt
    };
    register_native(&mut builder).unwrap();
    builder
        .register(Manifest::new("model").provides::<Model>(0), |ctx| {
            ctx.publish::<Model>(Box::new(ModelStub))
        })
        .unwrap();
    h.register_agent_text_tool(&mut builder, "echo", true)
        .unwrap();
    let k = builder.build();
    apply(&k, Some(&a));
    let original = submit(&k, "ongoing", "hold");
    watch(dir, "call");
    let inode = h.report().live[0].inode.unwrap();
    apply(&k, Some(&b));
    assert_eq!(h.report().live.len(), 2);
    let other = submit(&k, "other", "new");
    assert_eq!(finish(&k, &other), "two:new/two/prior-0");
    assert!(mapped(inode) && !seen(dir, "stop"));
    mark(dir, "allow-call");
    assert_eq!(finish(&k, &original), "one:hold/one/prior-0");
    collect(&k);
    assert!(!mapped(inode));
    let next = submit(&k, "ongoing", "again");
    assert_eq!(next.epoch, original.epoch);
    assert_eq!(next.session, original.session);
    // LedgerState allocates a common sequence across all sessions.
    assert_eq!(other.turn, original.turn + 1);
    assert_eq!(next.turn, other.turn + 1);
    assert_eq!(finish(&k, &next), "two:again/two/prior-1");
    #[cfg(feature = "shared-runtime")]
    {
        // Calling the post-tool hook is mandatory, also after replacement.
        let path = k.execution_load().unwrap();
        assert_eq!(path.peak_async, 0);
        assert_eq!(path.peak_blocking, 2);
    }
    apply(&k, None);
    collect(&k);
    assert_eq!(finish(&k, &submit(&k, "ongoing", "last")), "no-tool/2");
    #[cfg(feature = "shared-runtime")]
    assert_eq!(k.execution_load().unwrap().peak_async, 1);
    assert!(h.report().live.is_empty());
    assert_eq!(h.report().unmapped, 2);
}
#[cfg(feature = "shared-runtime")]
#[test]
fn a_thousand_native_turns_share_one_serial_dylib_and_one_host_queue() {
    use aios_agent::{HookContext, Policy, PolicyDecision, ToolPolicy};
    use aios_kernel::{
        BlockingLimits, ChannelLimits, Concurrency, QueueLimits, Replication, ServiceSchedule,
    };
    use std::num::NonZeroUsize;

    struct PolicyStub;
    impl ToolPolicy for PolicyStub {
        fn cooperative_policy(&self) -> bool {
            true
        }

        fn authorize(&self, context: &HookContext, call: &ToolCall) -> Result<PolicyDecision> {
            assert_eq!(call.name, "echo");
            Ok(match context.session.as_str() {
                "deny" => PolicyDecision::Deny("blocked".into()),
                "ask" => PolicyDecision::Ask("approval required".into()),
                _ => PolicyDecision::Allow,
            })
        }
    }

    let lab = Lab::new();
    let image = lab.build("cooperative.rs", "shared");
    let host = Host::new(BUDGET, 2, WAIT)
        .unwrap()
        .with_shared_runtime(NonZeroUsize::MIN);
    let mut b = KernelBuilder::with_service_channels();
    let io = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let handle = io.handle().clone();
    let queue = QueueLimits::new(1024, 1024 * 1024).unwrap();
    let width = NonZeroUsize::new(64).unwrap();
    b.blocking_pool(BlockingLimits::new(NonZeroUsize::MIN, queue).with_async_concurrency(width))
        .async_task_executor(move |f| {
            drop(handle.spawn(f));
        });
    register_native(&mut b).unwrap();
    b.register(Manifest::new("policy").provides::<Policy>(0), |c| {
        c.publish::<Policy>(Box::new(PolicyStub))
    })
    .unwrap();
    b.register(Manifest::new("model").provides::<Model>(0), |c| {
        c.publish::<Model>(Box::new(ModelStub))
    })
    .unwrap();
    host.register_agent_text_tool(&mut b, "echo", false)
        .unwrap();
    for name in [
        "agent-context",
        "agent-ledger",
        "agent-entry",
        "agent-tool-executor",
        "rust-loop",
        "model",
    ] {
        b.declare_service_schedule(
            name,
            ServiceSchedule::new(
                Concurrency::Limited(width),
                Replication::Singleton,
                NonZeroUsize::MIN,
                width,
                queue,
            )
            .unwrap(),
        )
        .unwrap();
    }
    b.service_channel("echo", ChannelLimits::new(NonZeroUsize::MIN, queue));
    b.service_channel("policy", ChannelLimits::new(NonZeroUsize::MIN, queue));
    let k = b.build();
    // SAFETY: the fixture has no TLS, detached work or blocking callbacks.
    let binary = unsafe { artifact(&image, "one").allow_shared() };
    AgentLayout {
        driver: Binding {
            component: "rust-loop",
            address: "rust",
        },
        base: &[
            ComponentSelection::new("agent-ledger"),
            ComponentSelection::new("agent-context"),
            ComponentSelection::new("model"),
            ComponentSelection::new("policy"),
            ComponentSelection::configured_value("echo", binary),
        ],
        tools: &[Binding {
            component: "echo",
            address: "echo",
        }],
        hooks: &[],
        context_engine: None,
    }
    .apply(&k, SCOPE, None)
    .unwrap();
    let entry = k.service::<Entry>(SCOPE).unwrap();
    let tool = k.service_named::<aios_agent::Tool>(SCOPE, "echo").unwrap();
    // Capability discovery at entry activation is itself a metered call.
    // Count only the authorizations performed for the submitted turns.
    let policy = k.service::<Policy>(SCOPE).unwrap();
    let at_start = policy.load().unwrap().unwrap().admitted;

    // Neither a denial nor an unavailable approval service may execute the tool.
    // Its per-instance counter below must still start at one.
    assert_eq!(
        finish(&k, &submit(&k, "deny", "blocked")),
        "refused:\"blocked\""
    );
    assert_eq!(
        finish(&k, &submit(&k, "ask", "approval")),
        "refused:\"approval provider unavailable\""
    );

    // Occupy the sole instance. All subsequent catalogs and tool calls must
    // wait for service admission. Cancelling the first turn releases it.
    let first = submit(&k, "first", "pending");
    wait(|| host.report().live[0].outstanding[1] == 1);
    let mut turns = Vec::new();
    for i in 0..1000 {
        let id = format!("request-{i}");
        let (ticket, signal) = entry
            .call(|e, c| e.submit_notified(c, &id, id.clone(), id.clone()))
            .unwrap()
            .unwrap();
        turns.push((id, ticket, signal.expect("accepted")));
    }
    wait(|| tool.load().unwrap().unwrap().queued > 0);
    let load = k.execution_load().unwrap();
    assert_eq!(
        (load.peak_async, load.peak_blocking, load.blocking_threads),
        (64, 0, 0)
    );
    assert_eq!(load.total.queued, 937);
    assert!(entry.call(|e, c| e.cancel(c, &first)).unwrap().unwrap());
    let mut numbers = std::collections::BTreeSet::new();
    io.block_on(async {
        for (id, ticket, signal) in turns {
            tokio::time::timeout(WAIT, signal).await.unwrap();
            let outcome = entry.call(|e, c| e.follow(c, &ticket)).unwrap().unwrap();
            let TurnStatus::Completed(result) = outcome else {
                panic!("{id}: {outcome:?}")
            };
            let suffix = result.strip_prefix(&format!("one:shared:{id}:")).unwrap();
            let n: usize = suffix.strip_suffix("/prior-0").unwrap().parse().unwrap();
            assert!(numbers.insert(n));
        }
    });
    assert_eq!(numbers, (2..=1001).collect());
    let policy = policy.load().unwrap().unwrap();
    assert_eq!(
        (
            policy.peak_running,
            policy.admitted - at_start,
            policy.rejected
        ),
        (1, 1003, 0)
    );
    assert_eq!(
        entry.call(|e, c| e.follow(c, &first)).unwrap().unwrap(),
        TurnStatus::Cancelled
    );
    let tool = tool.load().unwrap().unwrap();
    assert_eq!(
        (tool.peak_running, tool.running, tool.queued, tool.rejected),
        (1, 0, 0, 0)
    );
    let final_load = k.execution_load().unwrap();
    assert_eq!(
        (
            final_load.total.running,
            final_load.total.queued,
            final_load.total.queued_bytes
        ),
        (0, 0, 0)
    );
    assert_eq!(
        (
            final_load.peak_async,
            final_load.peak_blocking,
            final_load.total.cancelled
        ),
        (64, 0, 1)
    );
    k.close_scope(SCOPE);
    collect(&k);
    assert_eq!(host.report().unmapped, 1);
}
