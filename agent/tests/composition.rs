use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use aios_agent::adapter::{Adapter, Capability, WorkerCommand};
use aios_agent::composition::{AgentLayout, Binding};
use aios_agent::{
    Cancelled, ContextEngine, ContextInput, ContextProjection, ContextProjector, Control,
    ControlAddress, ControlCaller, ControlProvider, ControlRequest, ControlSpec, ControlTarget,
    Coordinator, Entry, HookContext, Inference, InferenceResult, Ledger, Message, Model,
    ModelRequest, Policy, PolicyDecision, Result, SessionManager, Ticket, ToolCall, ToolDispatcher,
    ToolExecutor, ToolInvocation, ToolOutcome, ToolPolicy, TurnStatus, register_native,
};
use aios_kernel::{ComponentSelection, Kernel, KernelBuilder, Manifest};
use serde_json::json;

struct Scripted;
impl Inference for Scripted {
    fn delegated_model(&self) -> Option<(&str, &str)> {
        Some(("test", "scripted"))
    }

    fn infer_delegated(
        &self,
        request: ModelRequest,
        _: Option<&str>,
        _: Duration,
        _: &Cancelled<'_>,
    ) -> Result<InferenceResult> {
        self.infer(request, &AtomicBool::new(false))
    }

    fn infer(&self, request: ModelRequest, _: &AtomicBool) -> Result<InferenceResult> {
        match request.messages.last().unwrap() {
            Message::User(text) if request.tools.iter().any(|spec| spec.name == "echo") => {
                let prior = request
                    .messages
                    .iter()
                    .filter(|m| matches!(m, Message::Calls(_)))
                    .count();
                Ok(InferenceResult::Calls(vec![ToolCall {
                    id: format!("call-{prior}"),
                    name: "echo".into(),
                    arguments: json!({"text":text}),
                }]))
            }
            Message::User(_) => {
                let previous = request
                    .messages
                    .iter()
                    .filter_map(|m| match m {
                        Message::Assistant(content) => Some(content.as_str()),
                        _ => None,
                    })
                    .next_back();
                Ok(InferenceResult::Answer(format!(
                    "no tools, previous={}",
                    previous.unwrap_or("none")
                )))
            }
            Message::ToolResult { outcome, .. } => Ok(InferenceResult::Answer(
                outcome.data.as_str().unwrap().to_owned(),
            )),
            _ => Err("unexpected scripted input".into()),
        }
    }
}

fn builder() -> KernelBuilder {
    let mut builder = KernelBuilder::new();
    register_native(&mut builder).unwrap();
    builder
        .register(Manifest::new("scripted").provides::<Model>(0), |ctx| {
            ctx.publish::<Model>(Box::new(Scripted))
        })
        .unwrap();
    builder
}

#[test]
fn session_controls_check_grants_and_exclude_mutation_of_the_same_session() {
    use serde_json::Value;
    use std::sync::{Mutex, mpsc};

    struct StatusControl {
        started: mpsc::Sender<()>,
        release: Arc<Mutex<mpsc::Receiver<()>>>,
    }

    let action = ControlAddress::SessionAction {
        plugin: "status".into(),
        action: "update".into(),
    };
    impl ControlProvider for StatusControl {
        fn list(&self) -> Result<Vec<ControlSpec>> {
            Ok(vec![ControlSpec {
                address: ControlAddress::SessionAction {
                    plugin: "status".into(),
                    action: "update".into(),
                },
                description: None,
                required_scopes: vec!["operator.write".into()],
                requires_auth: true,
                accepts_args: false,
                schema: None,
                invocation: Default::default(),
            }])
        }

        fn invoke(
            &self,
            target: &ControlTarget<'_>,
            _: &ControlCaller<'_>,
            _: &ControlRequest,
        ) -> Result<Value> {
            self.started.send(())?;
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))?;
            Ok(json!({ "agent": target.agent, "session": target.session, "epoch": target.epoch }))
        }
    }

    let (started, entered) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let release = Arc::new(Mutex::new(release));
    let mut builder = builder();
    builder
        .register(
            Manifest::new("status-control").provides_named::<Control>("status", 0),
            move |ctx| {
                ctx.publish_named::<Control>(
                    "status",
                    Box::new(StatusControl {
                        started: started.clone(),
                        release: release.clone(),
                    }),
                )
            },
        )
        .unwrap();
    let kernel = builder.build();
    let base = ["agent-ledger", "agent-context", "scripted"].map(ComponentSelection::new);
    AgentLayout {
        driver: Binding {
            component: "rust-loop",
            address: "rust",
        },
        tools: &[],
        hooks: &[],
        context_engine: None,
        base: &base,
    }
    .apply_with_controls(
        &kernel,
        "agent",
        None,
        &[Binding {
            component: "status-control",
            address: "status",
        }],
    )
    .unwrap();
    let request = ControlRequest {
        address: action,
        args: None,
        payload: None,
    };
    let caller = ControlCaller {
        sender: None,
        channel: "test",
        authorized: true,
        shared_gateway: true,
        scopes: &["operator.read"],
    };
    let invoke = |caller: &ControlCaller<'_>| {
        kernel
            .service::<Entry>("agent")
            .unwrap()
            .call(|entry, ctx| entry.invoke_control(ctx, Some("conversation"), caller, &request))
            .unwrap()
    };
    assert!(
        invoke(&caller)
            .unwrap_err()
            .to_string()
            .contains("requires scope operator.write")
    );
    assert!(entered.try_recv().is_err());

    std::thread::scope(|threads| {
        let running = threads.spawn(|| {
            invoke(&ControlCaller {
                scopes: &["operator.write"],
                ..caller
            })
        });
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let entry = kernel.service::<Entry>("agent").unwrap();
        let error = entry
            .call(|entry, ctx| entry.submit(ctx, "conversation", "key".into(), "busy".into()))
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("control operation in progress"));
        let other = entry
            .call(|entry, ctx| entry.submit(ctx, "another", "key".into(), "free".into()))
            .unwrap()
            .unwrap();
        assert_eq!(completed(&kernel, &other), "no tools, previous=none");
        let sessions = kernel.service::<SessionManager>("agent").unwrap();
        let error = sessions
            .call(|ledger, _| ledger.reset("conversation"))
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("control operation in progress"));
        resume.send(()).unwrap();
        assert_eq!(
            running.join().unwrap().unwrap(),
            json!({"agent":"agent","session":"conversation","epoch":0})
        );
        assert_eq!(
            sessions
                .call(|ledger, _| ledger.reset("conversation"))
                .unwrap()
                .unwrap(),
            1
        );
    });
}

#[test]
fn durable_context_cannot_be_enabled_with_a_volatile_session_ledger() {
    struct DurableContext;
    impl ContextProjector for DurableContext {
        fn consumer(&self) -> Option<&str> {
            Some("test.durable@1")
        }

        fn project(
            &self,
            _: &aios_kernel::CallContext<'_>,
            _: &ContextInput<'_>,
            _: &Cancelled<'_>,
        ) -> Result<ContextProjection> {
            unreachable!("configuration must be rejected before any projection")
        }
    }

    let mut builder = builder();
    builder
        .register(
            Manifest::new("durable-context").provides_named::<ContextEngine>("durable", 0),
            |ctx| ctx.publish_named::<ContextEngine>("durable", Box::new(DurableContext)),
        )
        .unwrap();
    let kernel = builder.build();
    let base = ["agent-ledger", "agent-context", "scripted"].map(ComponentSelection::new);
    let mut layout = AgentLayout {
        driver: Binding {
            component: "rust-loop",
            address: "rust",
        },
        tools: &[],
        hooks: &[],
        context_engine: None,
        base: &base,
    };
    let revision = layout.apply(&kernel, "volatile", None).unwrap();
    let current = kernel.registry("volatile").unwrap();
    layout.context_engine = Some(Binding {
        component: "durable-context",
        address: "durable",
    });
    let error = layout
        .apply(&kernel, "volatile", Some(&current))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("requires a durable session ledger")
    );
    assert_eq!(kernel.registry("volatile").unwrap().revision(), revision);
}

fn file(relative: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(relative)
        .display()
        .to_string()
}

fn adapter(
    builder: &mut KernelBuilder,
    component: &'static str,
    program: PathBuf,
    args: Vec<String>,
    capabilities: impl IntoIterator<Item = Capability>,
) {
    aios_agent::adapter::register(
        builder,
        Adapter {
            delegate_external_tools: Default::default(),
            component,
            binding: component,
            capabilities: capabilities.into_iter().collect(),
            command: WorkerCommand {
                program,
                args,
                env: Vec::new(),
                timeout: Duration::from_secs(10),
            },
        },
    )
    .unwrap();
}

fn assemble(kernel: &Kernel, driver: &'static str, use_python: bool, use_dsh: bool) {
    let tools: &[&str] = if use_python { &["py"] } else { &[] };
    let hooks: &[&str] = if use_dsh { &["dsh"] } else { &[] };
    assemble_slots(kernel, driver, tools, hooks);
}

fn assemble_slots(
    kernel: &Kernel,
    driver: &'static str,
    tools: &[&'static str],
    hooks: &[&'static str],
) {
    assemble_slots_with(kernel, driver, tools, hooks, &[]);
}

fn assemble_slots_with(
    kernel: &Kernel,
    driver: &'static str,
    tools: &[&'static str],
    hooks: &[&'static str],
    additional: &[&'static str],
) {
    let base: Vec<_> = ["agent-ledger", "agent-context", "scripted"]
        .into_iter()
        .chain(additional.iter().copied())
        .map(ComponentSelection::new)
        .collect();
    let name = if driver == "rust-loop" {
        "rust"
    } else {
        driver
    };
    let binding = |name| Binding {
        component: name,
        address: name,
    };
    let layout = AgentLayout {
        driver: Binding {
            component: driver,
            address: name,
        },
        tools: &tools.iter().copied().map(binding).collect::<Vec<_>>(),
        context_engine: None,
        hooks: &hooks.iter().copied().map(binding).collect::<Vec<_>>(),
        base: &base,
    };
    layout
        .apply(kernel, "agent", kernel.registry("agent").as_ref())
        .unwrap();
}

fn submit(kernel: &Kernel, key: &str, message: &str) -> Ticket {
    kernel
        .service::<Entry>("agent")
        .unwrap()
        .call(|entry, ctx| entry.submit(ctx, "conversation", key.into(), message.into()))
        .unwrap()
        .unwrap()
}

fn completed(kernel: &Kernel, ticket: &Ticket) -> String {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        match kernel
            .service::<Entry>("agent")
            .unwrap()
            .call(|entry, ctx| entry.follow(ctx, ticket))
            .unwrap()
            .unwrap()
        {
            TurnStatus::Completed(answer) => return answer,
            TurnStatus::Pending if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            status => panic!("unexpected status {status:?}"),
        }
    }
}

#[test]
fn competing_session_owners_cannot_replace_an_active_agent() {
    let mut builder = builder();
    builder
        .register(
            Manifest::new("foreign-sessions").provides::<SessionManager>(0),
            |ctx| ctx.publish::<SessionManager>(Box::new(Arc::new(Ledger::default()))),
        )
        .unwrap();
    builder
        .register(
            Manifest::new("foreign-turns").provides::<Coordinator>(0),
            |ctx| ctx.publish::<Coordinator>(Box::new(Arc::new(Ledger::default()))),
        )
        .unwrap();
    builder
        .register(
            Manifest::new("another-ledger")
                .provides::<SessionManager>(0)
                .provides::<Coordinator>(0),
            |ctx| {
                let ledger = Arc::new(Ledger::default());
                ctx.publish::<SessionManager>(Box::new(ledger.clone()))?;
                ctx.publish::<Coordinator>(Box::new(ledger))
            },
        )
        .unwrap();
    let kernel = builder.build();
    assemble(&kernel, "rust-loop", false, false);
    let first = submit(&kernel, "original", "before conflict");
    assert_eq!(completed(&kernel, &first), "no tools, previous=none");
    let current = kernel.registry("agent").unwrap();

    for (scope, providers, expected) in [
        (
            "agent",
            &["agent-ledger", "foreign-sessions"][..],
            "both provide session.manager",
        ),
        (
            "new-agent",
            &["foreign-sessions", "foreign-turns"],
            "need the same session owner",
        ),
        (
            "agent",
            &["another-ledger"],
            "requires an explicit session migration",
        ),
    ] {
        let base: Vec<_> = providers
            .iter()
            .copied()
            .chain(["agent-context", "scripted"])
            .map(ComponentSelection::new)
            .collect();
        let candidate = AgentLayout {
            driver: Binding {
                component: "rust-loop",
                address: "rust",
            },
            tools: &[],
            context_engine: None,
            hooks: &[],
            base: &base,
        };
        let error = candidate
            .apply(&kernel, scope, (scope == "agent").then_some(&current))
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
        assert_eq!(
            kernel.registry("agent").unwrap().revision(),
            current.revision()
        );
    }
    assert_eq!(submit(&kernel, "original", "before conflict"), first);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "after", "after conflict")),
        "no tools, previous=no tools, previous=none"
    );

    let base = ["another-ledger", "agent-context", "scripted"].map(ComponentSelection::new);
    AgentLayout {
        driver: Binding {
            component: "rust-loop",
            address: "rust",
        },
        tools: &[],
        context_engine: None,
        hooks: &[],
        base: &base,
    }
    .apply(&kernel, "separate-agent", None)
    .unwrap();
    let sessions = kernel.service::<SessionManager>("separate-agent").unwrap();
    assert_eq!(
        sessions
            .call(|ledger, _| ledger.reset("conversation"))
            .unwrap()
            .unwrap(),
        1
    );
    let separate = kernel
        .service::<Entry>("separate-agent")
        .unwrap()
        .call(|entry, ctx| {
            entry.submit(
                ctx,
                "conversation",
                "original".into(),
                "separate scope".into(),
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(separate.epoch, 1);
    assert_eq!(submit(&kernel, "original", "before conflict"), first);
    assert_eq!(completed(&kernel, &first), "no tools, previous=none");
}

#[test]
fn native_driver_gains_and_loses_a_python_tool_across_commits() {
    let kernel = builder().build();
    assemble(&kernel, "rust-loop", false, false);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "1", "first")),
        "no tools, previous=none"
    );
    aios_agent::adapter::install(
        &kernel,
        Adapter {
            delegate_external_tools: Default::default(),
            component: "py",
            binding: "py",
            capabilities: [Capability::Tool].into(),
            command: WorkerCommand {
                program: "python3".into(),
                args: vec![file("tests/python-tool.py")],
                env: Vec::new(),
                timeout: Duration::from_secs(3),
            },
        },
    )
    .unwrap();
    assemble(&kernel, "rust-loop", true, false);
    let ticket = submit(&kernel, "2", "second");
    assert_eq!(completed(&kernel, &ticket), "Python:second");
    assert_eq!(submit(&kernel, "2", "second"), ticket);
    assemble(&kernel, "rust-loop", false, false);
    kernel.collect_retired(Duration::from_secs(2));
    kernel.unregister_components(&["py"]).unwrap();
    assert_eq!(
        completed(&kernel, &submit(&kernel, "3", "third")),
        "no tools, previous=Python:second"
    );
}

#[test]
#[ignore = "requires the pinned OpenClaw, DSH, and LangChain installations"]
fn openclaw_loop_and_dsh_cordis_hook_compose_with_python_tool() {
    let mut builder = builder();
    let node: PathBuf = std::env::var("AIOS_NODE").unwrap().into();
    adapter(
        &mut builder,
        "py",
        "python3".into(),
        vec![file("tests/python-tool.py")],
        [Capability::Tool],
    );
    adapter(
        &mut builder,
        "dsh",
        node.clone(),
        vec![
            file("adapters/dsh-hooks.mjs"),
            std::env::var("AIOS_DSH_ROOT").unwrap(),
            file("tests/dsh-hook-fixture.mjs"),
        ],
        [
            Capability::BeforeTool,
            Capability::AroundTool,
            Capability::AfterTool,
        ],
    );
    adapter(
        &mut builder,
        "openclaw",
        node,
        vec![
            file("adapters/openclaw-loop.mjs"),
            std::env::var("AIOS_OPENCLAW_CORE").unwrap(),
        ],
        [Capability::Loop],
    );
    register_claude_and_langchain(&mut builder);
    let kernel = builder.build();
    assemble(&kernel, "rust-loop", true, true);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "1", "hello")),
        "DSH:Python:hello:post"
    );
    assemble(&kernel, "openclaw", true, true);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "2", "tool")),
        "DSH:Python:tool:post"
    );
    assert_eq!(
        completed(&kernel, &submit(&kernel, "3", "blocked")),
        "DSH veto"
    );
    assemble_slots(&kernel, "openclaw", &["langchain"], &["claude", "dsh"]);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "mixed", "rewrite")),
        "DSH:LangChain:claude rewrite:post"
    );
    assemble(&kernel, "rust-loop", false, false);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "4", "last")),
        "no tools, previous=DSH:LangChain:claude rewrite:post"
    );
    let retired = kernel.collect_retired(Duration::from_secs(2));
    assert_eq!(retired.pending, 0);
    assert!(
        retired
            .cleaned
            .iter()
            .all(|entry| entry.failures.is_empty()),
        "{retired:?}"
    );
}

fn register_claude_and_langchain(builder: &mut KernelBuilder) {
    adapter(
        builder,
        "claude",
        std::env::var("AIOS_NODE").unwrap().into(),
        vec![
            file("adapters/claude-command.mjs"),
            "^echo$".into(),
            "/usr/bin/python3".into(),
            file("tests/claude-pretool.py"),
        ],
        [Capability::BeforeTool],
    );
    aios_agent::adapter::register(
        builder,
        Adapter {
            delegate_external_tools: Default::default(),
            component: "langchain",
            binding: "langchain",
            capabilities: [Capability::Tool].into(),
            command: WorkerCommand {
                program: "python3".into(),
                args: vec![
                    file("adapters/langchain-tool.py"),
                    file("tests/langchain-fixture.py"),
                ],
                env: vec![
                    (
                        "PYTHONPATH".into(),
                        std::env::var("AIOS_LANGCHAIN_PYTHONPATH").unwrap(),
                    ),
                    ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
                ],
                timeout: Duration::from_secs(10),
            },
        },
    )
    .unwrap();
}

#[test]
#[ignore = "requires Node and a Python LangChain Core installation"]
fn claude_command_hook_rewrites_and_blocks_a_langchain_tool_in_the_rust_loop() {
    let mut builder = builder();
    register_claude_and_langchain(&mut builder);
    let kernel = builder.build();
    assemble_slots(&kernel, "rust-loop", &["langchain"], &["claude"]);
    for (key, input, expected) in [
        ("1", "rewrite", "LangChain:claude rewrite"),
        ("2", "claude-deny", "Claude Code veto"),
        ("3", "claude-ask", "approval provider unavailable"),
    ] {
        assert_eq!(completed(&kernel, &submit(&kernel, key, input)), expected);
    }
}

#[cfg(feature = "scheduling")]
#[test]
fn a_serial_model_wrapper_retains_its_transform_and_observer_inside_next() {
    use aios_agent::{
        ContextModelRoute, HookProvider, Hooks, ModelCall, ModelCallEvent, ModelRequestKind,
        ModelTransportGate, ModelTransportRequest,
    };
    use std::sync::Mutex;

    struct Transport;
    impl Inference for Transport {
        fn infer(&self, _: ModelRequest, _: &AtomicBool) -> Result<InferenceResult> {
            Err("the transport gate was lost".into())
        }
        fn supports_transport_gate(&self) -> bool {
            true
        }
        fn infer_with_transport_gate(
            &self,
            request: ModelRequest,
            _: &AtomicBool,
            gate: &ModelTransportGate<'_>,
        ) -> Result<InferenceResult> {
            let route = ContextModelRoute {
                provider: "fixture".into(),
                model: "example".into(),
                binding: None,
            };
            let kind = ModelRequestKind::Turn;
            let payload = gate.transform(
                &ModelTransportRequest {
                    route: &route,
                    kind,
                    payload: &json!({}),
                    messages: Some(&request.messages),
                    token_budget: None,
                },
                &|| false,
            )?;
            assert_eq!(payload, Some(json!({"transformed":true})));
            gate.observe(&ModelCallEvent::Started {
                call: &ModelCall {
                    id: "one",
                    route: &route,
                    kind,
                    api: "fixture",
                    transport: "local",
                    token_budget: None,
                },
            });
            Ok(InferenceResult::Answer("done".into()))
        }
    }
    struct Wrapper(Arc<Mutex<Vec<&'static str>>>);
    impl HookProvider for Wrapper {
        fn around_model(
            &self,
            _: &HookContext,
            req: ModelRequest,
            next: &mut dyn FnMut(ModelRequest) -> Result<InferenceResult>,
        ) -> Result<InferenceResult> {
            self.0.lock().unwrap().push("before");
            let result = next(req)?;
            self.0.lock().unwrap().push("after");
            Ok(result)
        }
        fn transforms_model_transport(&self) -> bool {
            true
        }
        fn observes_model_calls(&self) -> bool {
            true
        }
        fn before_model_transport(
            &self,
            _: &HookContext,
            _: &ModelTransportRequest<'_>,
            _: &Cancelled<'_>,
        ) -> Result<Option<serde_json::Value>> {
            self.0.lock().unwrap().push("transform");
            Ok(Some(json!({"transformed":true})))
        }
        fn observe_model_call(&self, _: &HookContext, _: &ModelCallEvent<'_>) -> Result<()> {
            self.0.lock().unwrap().push("observe");
            Ok(())
        }
    }
    let mut b = KernelBuilder::new();
    register_native(&mut b).unwrap();
    b.register(Manifest::new("scripted").provides::<Model>(0), |ctx| {
        ctx.provide::<Model>(Box::new(Transport))
    })
    .unwrap();
    let sequence = Arc::new(Mutex::new(Vec::new()));
    let trace = sequence.clone();
    b.register(
        Manifest::new("wrapper").provides_named::<Hooks>("wrapper", 0),
        move |ctx| ctx.provide_named::<Hooks>("wrapper", Box::new(Wrapper(trace.clone()))),
    )
    .unwrap();
    b.service_channel(
        "wrapper",
        aios_kernel::ChannelLimits::new(
            std::num::NonZeroUsize::MIN,
            aios_kernel::QueueLimits::NONE,
        ),
    );
    let kernel = b.build();
    assemble_slots(&kernel, "rust-loop", &[], &["wrapper"]);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "one", "nested")),
        "done"
    );
    assert_eq!(
        *sequence.lock().unwrap(),
        ["before", "transform", "observe", "after"]
    );
    let load = kernel
        .service_named::<Hooks>("agent", "wrapper")
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
    assert_eq!((load.running, load.peak_running, load.rejected), (0, 1, 0));
}

#[test]
#[ignore = "requires Node"]
fn one_worker_can_wrap_a_tool_it_owns_without_a_second_instance() {
    let mut builder = builder();
    #[cfg(feature = "scheduling")]
    builder.service_channel(
        "multi",
        aios_kernel::ChannelLimits::new(
            std::num::NonZeroUsize::MIN,
            aios_kernel::QueueLimits::NONE,
        ),
    );
    adapter(
        &mut builder,
        "multi",
        std::env::var("AIOS_NODE").unwrap().into(),
        vec![file("tests/multi-slot-worker.mjs")],
        [Capability::Tool, Capability::AroundTool],
    );
    let kernel = builder.build();
    assemble_slots(&kernel, "rust-loop", &["multi"], &["multi"]);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "1", "nested")),
        "same-worker:nested"
    );
    #[cfg(feature = "scheduling")]
    {
        let load = kernel
            .service_named::<aios_agent::Tool>("agent", "multi")
            .unwrap()
            .load()
            .unwrap()
            .unwrap();
        assert_eq!((load.running, load.peak_running, load.rejected), (0, 1, 0));
    }
}

#[test]
#[ignore = "requires Node"]
fn delegated_tools_obey_the_policy_bound_to_the_parent_agent() {
    struct DenyChildTool;
    impl ToolPolicy for DenyChildTool {
        fn authorize(&self, context: &HookContext, _call: &ToolCall) -> Result<PolicyDecision> {
            assert_eq!(context.agent, "agent");
            Ok(match &context.delegation {
                None => {
                    assert_eq!(context.session, "conversation");
                    PolicyDecision::Allow
                }
                Some(child) => {
                    assert_ne!(context.session, child.session_key);
                    assert_eq!(child.parent_session, "conversation");
                    assert_eq!(child.session_key, "conversation");
                    PolicyDecision::Deny("policy denied delegated echo".into())
                }
            })
        }
    }

    let mut builder = builder();
    adapter(
        &mut builder,
        "delegated",
        std::env::var("AIOS_NODE").unwrap().into(),
        vec![file("tests/delegated-worker.mjs")],
        [
            Capability::Tool,
            Capability::TurnTools,
            Capability::ToolDelegation,
        ],
    );
    builder
        .register(Manifest::new("deny-child").provides::<Policy>(0), |ctx| {
            ctx.publish::<Policy>(Box::new(DenyChildTool))
        })
        .unwrap();
    let kernel = builder.build();
    assemble_slots(&kernel, "rust-loop", &["delegated"], &[]);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "allow", "echo once")),
        "child executed:echo once",
    );
    assemble_slots_with(&kernel, "rust-loop", &["delegated"], &[], &["deny-child"]);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "deny", "echo twice")),
        "policy denied delegated echo",
    );
}

#[test]
fn admitted_turn_keeps_its_tools_while_a_new_turn_gets_the_new_assembly() {
    use std::sync::{Arc, Mutex, mpsc};

    struct HeldModel {
        arrived: mpsc::Sender<()>,
        release: Arc<Mutex<mpsc::Receiver<()>>>,
    }
    impl Inference for HeldModel {
        fn infer(&self, request: ModelRequest, cancelled: &AtomicBool) -> Result<InferenceResult> {
            if request.messages.last() == Some(&Message::User("held".into())) {
                self.arrived.send(())?;
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(4))?;
            }
            Scripted.infer(request, cancelled)
        }
    }

    let (arrived, started) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let release = Arc::new(Mutex::new(release));
    let mut builder = KernelBuilder::new();
    register_native(&mut builder).unwrap();
    builder
        .register(Manifest::new("scripted").provides::<Model>(0), move |ctx| {
            ctx.publish::<Model>(Box::new(HeldModel {
                arrived: arrived.clone(),
                release: release.clone(),
            }))
        })
        .unwrap();
    let kernel = builder.build();
    aios_agent::adapter::install(
        &kernel,
        Adapter {
            delegate_external_tools: Default::default(),
            component: "py",
            binding: "py",
            capabilities: [Capability::Tool].into(),
            command: WorkerCommand {
                program: "python3".into(),
                args: vec![file("tests/python-tool.py")],
                env: Vec::new(),
                timeout: Duration::from_secs(3),
            },
        },
    )
    .unwrap();
    assemble(&kernel, "rust-loop", true, false);
    let driver = || {
        kernel
            .registry("agent")
            .unwrap()
            .components
            .into_iter()
            .find(|instance| instance.component == "rust-loop")
            .unwrap()
    };
    let original_driver = driver();
    let ticket = submit(&kernel, "held", "held");
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    assemble(&kernel, "rust-loop", false, false);
    assert_eq!(driver(), original_driver);
    assert!(
        kernel
            .service_named::<aios_agent::Tool>("agent", "py")
            .is_none()
    );
    assert!(kernel.unregister_components(&["py"]).is_err());
    resume.send(()).unwrap();
    assert_eq!(completed(&kernel, &ticket), "Python:held");
    let retired = kernel.collect_retired(Duration::from_secs(2));
    assert_eq!(retired.pending, 0);
    assert!(
        retired
            .cleaned
            .iter()
            .all(|entry| entry.failures.is_empty()),
        "{retired:?}"
    );
    kernel.unregister_components(&["py"]).unwrap();
    assert_eq!(
        completed(&kernel, &submit(&kernel, "new", "later")),
        "no tools, previous=Python:held"
    );
}

#[test]
fn failed_worker_readiness_leaves_current_revision_and_entry_available() {
    let kernel = builder().build();
    assemble(&kernel, "rust-loop", false, false);
    let base = kernel.registry("agent").unwrap();
    // A real tool worker advertising Tool cannot satisfy this Loop declaration.
    aios_agent::adapter::install(
        &kernel,
        Adapter {
            delegate_external_tools: Default::default(),
            component: "wrong",
            binding: "wrong",
            capabilities: [Capability::Loop].into(),
            command: WorkerCommand {
                program: "python3".into(),
                args: vec![file("tests/python-tool.py")],
                env: Vec::new(),
                timeout: Duration::from_secs(3),
            },
        },
    )
    .unwrap();
    let layout = AgentLayout {
        driver: Binding {
            component: "wrong",
            address: "wrong",
        },
        tools: &[],
        context_engine: None,
        hooks: &[],
        base: &[
            ComponentSelection::new("agent-ledger"),
            ComponentSelection::new("agent-context"),
            ComponentSelection::new("scripted"),
        ],
    };
    let error = layout.apply(&kernel, "agent", Some(&base)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("advertised a different capability set"),
        "{error}"
    );
    assert_eq!(
        kernel.registry("agent").unwrap().revision(),
        base.revision()
    );
    assert_eq!(
        completed(&kernel, &submit(&kernel, "1", "after failed prepare")),
        "no tools, previous=none"
    );
    kernel.unregister_components(&["wrong"]).unwrap();
}

#[test]
fn a_dead_plugin_is_withdrawn_and_the_agent_can_be_reassembled() {
    let kernel = builder().build();
    aios_agent::adapter::install(
        &kernel,
        Adapter {
            delegate_external_tools: Default::default(),
            component: "py",
            binding: "py",
            capabilities: [Capability::Tool].into(),
            command: WorkerCommand {
                program: "python3".into(),
                args: vec![file("tests/python-tool.py"), "--crash-on-call".into()],
                env: Vec::new(),
                timeout: Duration::from_secs(3),
            },
        },
    )
    .unwrap();
    assemble(&kernel, "rust-loop", true, false);
    let ticket = submit(&kernel, "1", "crash");
    let deadline = Instant::now() + Duration::from_secs(3);
    while kernel
        .service_named::<aios_agent::Tool>("agent", "py")
        .is_some()
    {
        assert!(Instant::now() < deadline, "failed worker stayed active");
        std::thread::sleep(Duration::from_millis(5));
    }
    assemble(&kernel, "rust-loop", false, false);
    loop {
        let status = kernel
            .service::<Entry>("agent")
            .unwrap()
            .call(|entry, ctx| entry.follow(ctx, &ticket))
            .unwrap()
            .unwrap();
        match status {
            TurnStatus::Failed(_) => break,
            TurnStatus::Pending if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            status => panic!("unexpected terminal status: {status:?}"),
        }
    }
    assert_eq!(
        completed(&kernel, &submit(&kernel, "2", "recovered")),
        "no tools, previous=none"
    );
}

#[test]
fn executor_and_policy_can_change_without_restarting_the_tool_handler() {
    struct Executor;
    impl ToolDispatcher for Executor {
        fn dispatch(
            &self,
            _: &ToolInvocation<'_>,
            handler: &mut dyn FnMut() -> Result<ToolOutcome>,
        ) -> Result<ToolOutcome> {
            let mut outcome = handler()?;
            outcome.data = json!(format!("dispatched:{}", outcome.data.as_str().unwrap()));
            Ok(outcome)
        }
    }
    struct PolicyFixture;
    impl ToolPolicy for PolicyFixture {
        fn authorize(&self, context: &HookContext, call: &ToolCall) -> Result<PolicyDecision> {
            assert_eq!(context.agent, "agent");
            Ok(if call.arguments["text"] == "deny" {
                PolicyDecision::Deny("policy denied the actual input".into())
            } else {
                PolicyDecision::Allow
            })
        }
    }

    let mut builder = builder();
    adapter(
        &mut builder,
        "py",
        "python3".into(),
        vec![file("tests/python-tool.py")],
        [Capability::Tool],
    );
    builder
        .register(
            Manifest::new("custom-executor").provides::<ToolExecutor>(0),
            |ctx| ctx.publish::<ToolExecutor>(Box::new(Executor)),
        )
        .unwrap();
    builder
        .register(
            Manifest::new("custom-policy").provides::<Policy>(0),
            |ctx| ctx.publish::<Policy>(Box::new(PolicyFixture)),
        )
        .unwrap();
    let kernel = builder.build();
    assemble_slots(&kernel, "rust-loop", &["py"], &[]);
    let handler = || {
        kernel
            .registry("agent")
            .unwrap()
            .components
            .into_iter()
            .find(|component| component.component == "py")
            .unwrap()
    };
    let original = handler();
    assert_eq!(
        completed(&kernel, &submit(&kernel, "1", "one")),
        "Python:one"
    );

    assemble_slots_with(
        &kernel,
        "rust-loop",
        &["py"],
        &[],
        &["custom-executor", "custom-policy"],
    );
    assert_eq!(handler(), original);
    assert_eq!(
        completed(&kernel, &submit(&kernel, "2", "two")),
        "dispatched:Python:two"
    );
    assert_eq!(
        completed(&kernel, &submit(&kernel, "3", "deny")),
        "policy denied the actual input"
    );
}

#[test]
fn automatic_recovery_must_not_reset_the_session_owner() {
    use aios_kernel::{AvailabilityError, ComponentState, PrepareError, ReconcileError};
    let kernel = builder().build();
    assemble(&kernel, "rust-loop", false, false);
    let original = kernel.registry("agent").unwrap();
    let ids: Vec<_> = original.components.iter().map(|c| c.component).collect();
    let observed = |available: &[&str]| {
        let current = kernel.registry("agent").unwrap();
        let probe = kernel.begin_availability_observation(&current).unwrap();
        kernel.report_availability(probe, available)
    };
    let without_model: Vec<_> = ids.iter().copied().filter(|&id| id != "scripted").collect();
    observed(&without_model).unwrap();
    observed(&ids).unwrap();
    let current = kernel.registry("agent").unwrap();
    let owner = |snapshot: &aios_kernel::RegistrySnapshot| {
        snapshot
            .services
            .iter()
            .find(|s| s.binding.provider == "agent-ledger")
            .unwrap()
            .origin
            .clone()
    };
    assert!(owner(&current).same_instance(&owner(&original)));
    let without_owner: Vec<_> = ids
        .iter()
        .copied()
        .filter(|&id| id != "agent-ledger")
        .collect();
    for available in [&without_owner, &ids] {
        let error = observed(available).unwrap_err();
        assert!(matches!(error,AvailabilityError::Reconcile(cause) if
            *cause == ReconcileError::Prepare(PrepareError::RetentionRequired("agent-ledger"))));
        let latest = kernel.registry("agent").unwrap();
        assert!(owner(&original).same_instance(&owner(&latest)));
        assert!(
            latest
                .components
                .iter()
                .any(|entry| entry.component == "agent-ledger"
                    && entry.state == ComponentState::Withdrawn)
        );
        assert!(kernel.service::<SessionManager>("agent").is_none());
    }
}

#[test]
fn plugin_owned_features_change_without_migrating_a_running_agents_session() {
    use aios_kernel::{CallContext, PluginControl, Service, ServiceId, ServicePolicy, Setting};

    struct ControlPort;
    struct Owner(PluginControl);
    impl Service for ControlPort {
        const ID: ServiceId = ServiceId {
            name: "test.feature.control",
            major: 1,
        };
        type Api = Owner;
    }
    impl Owner {
        fn change(&self, ctx: CallContext<'_>, mounted: bool) -> Result<()> {
            ctx.set_child(&self.0, "local-feature", mounted)?;
            Ok(())
        }
    }
    struct Labels;
    impl Setting for Labels {
        type Value = String;
        fn merge(values: &[&String]) -> String {
            values
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("/")
        }
    }
    impl ServicePolicy for Labels {
        type Service = Model;
    }

    let mut b = builder();
    b.register(Manifest::new("owner").provides::<ControlPort>(0), |ctx| {
        ctx.publish::<ControlPort>(Box::new(Owner(ctx.control())))
    })
    .unwrap();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let trace = log.clone();
    b.register(
        Manifest::new("local-feature").requires::<Model>(0),
        move |ctx| {
            let value =
                ctx.with_dependency::<Model, _>(|_, model| model.interception::<Labels>())??;
            trace.lock().unwrap().push(value);
            let trace = trace.clone();
            ctx.defer(move |_| {
                trace.lock().unwrap().push("released".into());
                Ok(())
            });
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    let layout = AgentLayout {
        driver: Binding {
            component: "rust-loop",
            address: "rust",
        },
        tools: &[],
        hooks: &[],
        context_engine: None,
        base: &["agent-ledger", "agent-context", "scripted", "owner"].map(ComponentSelection::new),
    };
    let apply = |label: &str| {
        layout.apply_with_extensions(
            &k,
            "agent",
            k.registry("agent").as_ref(),
            &[],
            None,
            |target| {
                target
                    .allow_child("owner", ComponentSelection::new("local-feature"))
                    .intercept::<Labels>(None, "agent".to_owned())
                    .intercept_for::<Labels>("local-feature", None, label.to_owned())
            },
        )
    };
    apply("first").unwrap();
    let session = k.service::<SessionManager>("agent").unwrap();
    let provision = k.service::<ControlPort>("agent").unwrap();
    let change = |on| {
        provision
            .call(|api, ctx| api.change(ctx, on))
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        completed(&k, &submit(&k, "first", "one")),
        "no tools, previous=none"
    );
    change(true);
    let current = k.registry("agent").unwrap();
    assert_eq!(
        current
            .components
            .iter()
            .find(|c| c.component == "local-feature")
            .unwrap()
            .owner,
        Some("owner")
    );
    assert_eq!(apply("first").unwrap(), current.revision());
    apply("next").unwrap();
    change(false);
    assert_eq!(
        &*log.lock().unwrap(),
        &["agent/first", "agent/next", "released", "released"]
    );
    assert_eq!(
        completed(&k, &submit(&k, "second", "two")),
        "no tools, previous=no tools, previous=none"
    );
    assert!(session.call(|_, _| ()).is_ok());

    // The host's ownership protection also applies to automatic updates.
    let registry = k.registry("agent").unwrap();
    let health = k.begin_availability_observation(&registry).unwrap();
    let remaining: Vec<_> = registry
        .components
        .iter()
        .map(|c| c.component)
        .filter(|id| *id != "agent-ledger")
        .collect();
    assert!(matches!(k.report_availability(health, &remaining),
        Err(aios_kernel::AvailabilityError::Reconcile(e))
            if *e == aios_kernel::ReconcileError::Prepare(
                aios_kernel::PrepareError::RetentionRequired("agent-ledger"))));
    assert!(k.service::<SessionManager>("agent").is_none());
}

#[cfg(feature = "scheduling")]
#[test]
fn bounded_turns_keep_their_ticket_and_report_overload_without_polling() {
    use aios_kernel::{BlockingLimits, QueueLimits};
    use std::sync::mpsc;
    use std::task::{Context as PollContext, Waker};
    let mut b = builder();
    b.blocking_pool(BlockingLimits::new(
        1.try_into().unwrap(),
        QueueLimits::new(1, 4096).unwrap(),
    ));
    let kernel = b.build();
    assemble(&kernel, "rust-loop", false, false);
    let entry = kernel.service::<Entry>("agent").unwrap();
    let (go, wait) = mpsc::channel();
    entry
        .call(|_, ctx| {
            ctx.spawn_blocking("hold", 0, move |_| {
                wait.recv_timeout(Duration::from_secs(5))?;
                Ok(())
            })
        })
        .unwrap()
        .unwrap();
    let submit = |name: &str| {
        entry
            .call(|e, ctx| e.submit_notified(ctx, name, "key".into(), "hello".into()))
            .unwrap()
            .unwrap()
    };
    let (first, signal) = submit("first");
    let mut receipt = Box::pin(signal.unwrap());
    let (duplicate, again) = submit("first");
    assert_eq!(first, duplicate);
    assert!(again.is_none());
    let (rejected, extra) = submit("second");
    assert!(extra.is_none());
    let status = |ticket: &Ticket| entry.call(|e, ctx| e.follow(ctx, ticket)).unwrap().unwrap();
    assert_eq!(
        status(&rejected),
        TurnStatus::Failed("queue_full".to_owned())
    );
    assert_eq!(status(&first), TurnStatus::Pending);
    let mut cx = PollContext::from_waker(Waker::noop());
    assert!(receipt.as_mut().poll(&mut cx).is_pending());
    go.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while receipt.as_mut().poll(&mut cx).is_pending() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    assert_eq!(
        status(&first),
        TurnStatus::Completed("no tools, previous=none".into())
    );
    assert_eq!(kernel.blocking_load().unwrap().rejected, 1);
    assert_eq!(kernel.scope_usage("agent").unwrap().queued_tasks, 0);
}

#[cfg(feature = "scheduling")]
#[test]
fn cancellation_reset_and_deadline_withdraw_queued_turns_before_the_worker_returns() {
    use aios_kernel::{BlockingLimits, QueueLimits};
    use std::sync::mpsc;
    use std::task::{Context as PollContext, Waker};
    let mut b = builder();
    b.blocking_pool(BlockingLimits::new(
        1.try_into().unwrap(),
        QueueLimits::new(1, 4096).unwrap(),
    ));
    let kernel = b.build();
    assemble(&kernel, "rust-loop", false, false);
    let entry = kernel.service::<Entry>("agent").unwrap();
    let (resume, hold) = mpsc::channel();
    let mut holder = Box::pin(
        entry
            .call(|_, ctx| {
                ctx.spawn_blocking_tracked("hold", 0, move |_| {
                    hold.recv_timeout(Duration::from_secs(10))?;
                    Ok(())
                })
            })
            .unwrap()
            .unwrap(),
    );
    let submit = |name: &str| {
        entry
            .call(|e, ctx| {
                // The regular API drops its receipt. Cancellation must still work.
                e.submit(ctx, name, "key".into(), "hello".into())
            })
            .unwrap()
            .unwrap()
    };
    let read = |ticket: &Ticket| entry.call(|e, ctx| e.follow(ctx, ticket)).unwrap().unwrap();
    let cancelled = submit("cancel");
    assert_eq!(kernel.blocking_load().unwrap().queued, 1);
    assert!(
        entry
            .call(|e, ctx| e.cancel(ctx, &cancelled))
            .unwrap()
            .unwrap()
    );
    assert_eq!(read(&cancelled), TurnStatus::Cancelled);
    assert_eq!(kernel.blocking_load().unwrap().queued_bytes, 0);
    let reset = submit("reset");
    assert_eq!(read(&reset), TurnStatus::Pending);
    entry.call(|e, ctx| e.reset(ctx, "reset")).unwrap().unwrap();
    assert_eq!(read(&reset), TurnStatus::Cancelled);
    assert_eq!(kernel.blocking_load().unwrap().queued, 0);
    assert_eq!(kernel.blocking_load().unwrap().cancelled, 2);

    let (expired, signal) = entry
        .call(|e, ctx| {
            e.submit_notified(
                ctx.with_timeout(Duration::from_millis(100)),
                "timeout",
                "deadline".into(),
                "hello".into(),
            )
        })
        .unwrap()
        .unwrap();
    let mut receipt = Box::pin(signal.unwrap());
    let mut cx = PollContext::from_waker(Waker::noop());
    let until = Instant::now() + Duration::from_secs(5);
    while receipt.as_mut().poll(&mut cx).is_pending() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        read(&expired),
        TurnStatus::Failed("deadline_exceeded".into())
    );
    let usage = kernel.blocking_load().unwrap();
    assert_eq!(
        (
            usage.running,
            usage.queued,
            usage.queued_bytes,
            usage.expired
        ),
        (1, 0, 0, 1)
    );
    assert!(holder.as_mut().poll(&mut cx).is_pending());
    let replacement = submit("reset");
    assert_eq!(read(&replacement), TurnStatus::Pending);
    resume.send(()).unwrap();
    assert_eq!(completed(&kernel, &replacement), "no tools, previous=none");
}
