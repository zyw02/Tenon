#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use aios_agent::adapter::dsh::{self, DshPlugin};
use aios_agent::adapter::{self, Adapter, Capability, WorkerCommand};
use aios_agent::composition::{AgentLayout, Binding};
use aios_agent::{
    Entry, Inference, InferenceResult, Message, Model, ModelRequest, Result, Ticket, ToolCall,
    ToolOutcome, TurnStatus, register_native,
};
use aios_kernel::{ComponentSelection, Kernel, KernelBuilder, Manifest};
use serde_json::{Value, json};

const WORKSPACE_TOOL: &str = "load_workspace_dependencies";

struct ToolModel;

impl Inference for ToolModel {
    fn infer(&self, request: ModelRequest, _: &AtomicBool) -> Result<InferenceResult> {
        match request.messages.last().unwrap() {
            Message::User(text) => {
                let input: Value = serde_json::from_str(text)?;
                let name = input["name"].as_str().unwrap();
                if !request.tools.iter().any(|tool| tool.name == name) {
                    return Err(format!("tool {name} absent from assembled catalog").into());
                }
                Ok(InferenceResult::Calls(vec![ToolCall {
                    id: format!("call-{}", request.messages.len()),
                    name: name.into(),
                    arguments: input["arguments"].clone(),
                }]))
            }
            Message::ToolResult { outcome, .. } => {
                Ok(InferenceResult::Answer(serde_json::to_string(outcome)?))
            }
            unexpected => Err(format!("unexpected model message: {unexpected:?}").into()),
        }
    }
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "aios-dsh-proof-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn file(path: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(path)
        .to_string_lossy()
        .into_owned()
}

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} to the pinned test dependency"))
}

fn node(args: Vec<String>) -> WorkerCommand {
    WorkerCommand {
        program: required("AIOS_NODE").into(),
        args,
        env: Vec::new(),
        timeout: Duration::from_secs(15),
    }
}

fn builder() -> KernelBuilder {
    let mut builder = KernelBuilder::new();
    register_native(&mut builder).unwrap();
    builder
        .register(Manifest::new("tool-model").provides::<Model>(0), |ctx| {
            ctx.publish::<Model>(Box::new(ToolModel))
        })
        .unwrap();
    dsh::register_runtime(
        &mut builder,
        "dsh-runtime",
        node(vec![
            file("adapters/dsh-runtime.mjs"),
            required("AIOS_DSH_ROOT"),
        ]),
    )
    .unwrap();
    builder
}

fn plugin(
    builder: &mut KernelBuilder,
    component: &'static str,
    module: &str,
    config: Value,
    capabilities: impl IntoIterator<Item = Capability>,
) {
    dsh::register_plugin(
        builder,
        DshPlugin {
            component,
            module: module.into(),
            config,
            dependencies: Vec::new(),
            delegate_external_tools: Default::default(),
            expose_tools: None,
            capabilities: capabilities.into_iter().collect(),
        },
    )
    .unwrap();
}

fn assemble(
    kernel: &Kernel,
    scope: &str,
    driver: &'static str,
    tools: &[&'static str],
    hooks: &[&'static str],
) {
    let binding = |name| Binding {
        component: name,
        address: name,
    };
    AgentLayout {
        driver: Binding {
            component: driver,
            address: if driver == "rust-loop" {
                "rust"
            } else {
                driver
            },
        },
        tools: &tools.iter().copied().map(binding).collect::<Vec<_>>(),
        context_engine: None,
        hooks: &hooks.iter().copied().map(binding).collect::<Vec<_>>(),
        base: &[
            ComponentSelection::new("agent-ledger"),
            ComponentSelection::new("agent-context"),
            ComponentSelection::new("tool-model"),
            ComponentSelection::new("dsh-runtime"),
        ],
    }
    .apply(kernel, scope, kernel.registry(scope).as_ref())
    .unwrap();
}

fn submit(kernel: &Kernel, scope: &str, key: &str, tool: &str, arguments: Value) -> Ticket {
    kernel
        .service::<Entry>(scope)
        .unwrap()
        .call(|entry, ctx| {
            entry.submit(
                ctx,
                "session",
                key.into(),
                json!({"name":tool,"arguments":arguments}).to_string(),
            )
        })
        .unwrap()
        .unwrap()
}

fn settle(kernel: &Kernel, scope: &str, ticket: &Ticket) -> TurnStatus {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = kernel
            .service::<Entry>(scope)
            .unwrap()
            .call(|entry, ctx| entry.follow(ctx, ticket))
            .unwrap()
            .unwrap();
        if status != TurnStatus::Pending || Instant::now() >= deadline {
            return status;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn outcome(kernel: &Kernel, scope: &str, ticket: &Ticket) -> ToolOutcome {
    let result = settle(kernel, scope, ticket);
    let TurnStatus::Completed(answer) = result else {
        panic!("unexpected turn status {result:?}")
    };
    serde_json::from_str(&answer).unwrap()
}

fn runtime_revision(kernel: &Kernel, scope: &str) -> u64 {
    kernel
        .registry(scope)
        .unwrap()
        .components
        .into_iter()
        .find(|component| component.component == "dsh-runtime")
        .unwrap()
        .activation_revision
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires Linux, Node 24 and the pinned DSH and OpenClaw releases"]
fn stock_dsh_timeout_controls_stock_openclaw_exec_across_assembly_changes() {
    let scratch = Scratch::new();
    let mut builder = builder();
    plugin(
        &mut builder,
        "guard-a",
        "@deepseek-ai/dsh-tool-call-timeout-policy",
        Value::Null,
        [Capability::AroundTool],
    );
    for (component, timeout_ms) in [
        ("exec-short", 2_000),
        ("exec-long", 5_500),
        ("exec-beta", 2_000),
    ] {
        let state = scratch.0.join(component);
        fs::create_dir(&state).unwrap();
        let mut command = node(vec![
            file("adapters/openclaw-tool.mjs"),
            required("AIOS_OPENCLAW_EXEC"),
            "createExecTool".into(),
            json!({
                "host":"gateway","security":"full","ask":"off",
                "allowBackground":false,"yieldMs":8000,"timeoutSec":9
            })
            .to_string(),
            json!({"timeoutMs":timeout_ms,"cancellable":true}).to_string(),
        ]);
        // Only the fixed, benign commands below run in this isolated test state.
        command
            .env
            .push(("OPENCLAW_STATE_DIR".into(), state.display().to_string()));
        adapter::register(
            &mut builder,
            Adapter {
                delegate_external_tools: Default::default(),
                component,
                binding: component,
                command,
                capabilities: [Capability::Tool, Capability::CancellableTool].into(),
            },
        )
        .unwrap();
    }
    let kernel = builder.build();
    assemble(&kernel, "alpha", "rust-loop", &["exec-short"], &[]);
    assemble(&kernel, "beta", "rust-loop", &["exec-beta"], &[]);
    let alpha_revision = runtime_revision(&kernel, "alpha");
    let beta_revision = kernel.registry("beta").unwrap().revision();

    // Warm up OpenClaw's process facilities in both real workers before timing
    // a launched child. Cold import and gateway setup have their own latency.
    let warm_up: Vec<_> = ["alpha", "beta"]
        .into_iter()
        .map(|scope| {
            (
                scope,
                submit(
                    &kernel,
                    scope,
                    "warm",
                    "exec",
                    json!({"command":"printf ready"}),
                ),
            )
        })
        .collect();
    for (scope, ticket) in warm_up {
        let result = outcome(&kernel, scope, &ticket);
        assert!(
            !result.failed && result.data.as_str().unwrap().contains("ready"),
            "{result:?}"
        );
    }

    assemble(&kernel, "alpha", "rust-loop", &["exec-short"], &["guard-a"]);
    let pid_file = scratch.0.join("active.pid");
    let done_file = scratch.0.join("finished");
    let quoted_path =
        |path: &Path| format!("'{}'", path.display().to_string().replace('\'', r"'\''"));
    let command = format!(
        "sleep 6 & child=$!; echo \"$$ $child\" > {}; wait \"$child\"; touch {}",
        quoted_path(&pid_file),
        quoted_path(&done_file),
    );
    let timed = submit(
        &kernel,
        "alpha",
        "timed",
        "exec",
        json!({"command":command}),
    );
    let other = submit(
        &kernel,
        "beta",
        "in-parallel",
        "exec",
        json!({"command":"sleep 2.5; printf isolated"}),
    );
    let result = outcome(&kernel, "alpha", &timed);
    assert_eq!(result.code.as_deref(), Some("TOOL_TIMEOUT"), "{result:?}");
    const PROC: &str = "/proc";
    let pid = fs::read_to_string(&pid_file).expect("OpenClaw's tool actually entered the process");
    let processes: Vec<_> = pid.split_whitespace().collect();
    assert_eq!(
        processes.len(),
        2,
        "shell and its child must both have started"
    );
    for pid in processes {
        assert!(
            !Path::new(PROC).join(pid).exists(),
            "reported timeout while OpenClaw still owned process {pid}"
        );
    }
    assert!(!done_file.exists());
    let other = outcome(&kernel, "beta", &other);
    assert!(
        !other.failed && other.data.as_str().unwrap().contains("isolated"),
        "{other:?}"
    );

    // A different provider is a cold OpenClaw worker. Load its native process
    // facilities before measuring the tool deadline through the retained guard.
    assemble(&kernel, "alpha", "rust-loop", &["exec-long"], &[]);
    let warm_long = submit(
        &kernel,
        "alpha",
        "warm-long",
        "exec",
        json!({"command": "printf ready"}),
    );
    let ready = outcome(&kernel, "alpha", &warm_long);
    assert!(
        !ready.failed && ready.data.as_str().unwrap().contains("ready"),
        "{ready:?}"
    );
    assemble(&kernel, "alpha", "rust-loop", &["exec-long"], &["guard-a"]);
    let longer = json!({"command":"sleep 2.5; printf alive"});
    let retuned = outcome(
        &kernel,
        "alpha",
        &submit(&kernel, "alpha", "longer", "exec", longer.clone()),
    );
    assert!(
        !retuned.failed && retuned.data.as_str().unwrap().contains("alive"),
        "{retuned:?}"
    );

    let caller_pid = scratch.0.join("caller-cancel.pid");
    let caller_command = format!("echo $$ > {}; sleep 8", quoted_path(&caller_pid));
    let cancelled = submit(
        &kernel,
        "alpha",
        "caller-cancel",
        "exec",
        json!({"command":caller_command}),
    );
    let poll_until = |predicate: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !predicate() {
            assert!(
                Instant::now() < deadline,
                "tool did not enter or exit in time"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    poll_until(&|| fs::metadata(&caller_pid).is_ok_and(|file| file.len() > 0));
    let caller_process = Path::new(PROC).join(fs::read_to_string(&caller_pid).unwrap().trim());
    assert!(caller_process.exists());
    assert!(
        kernel
            .service::<Entry>("alpha")
            .unwrap()
            .call(|entry, ctx| entry.cancel(ctx, &cancelled))
            .unwrap()
            .unwrap()
    );
    assert_eq!(settle(&kernel, "alpha", &cancelled), TurnStatus::Cancelled);
    poll_until(&|| !caller_process.exists());

    dsh::install_plugin(
        &kernel,
        DshPlugin {
            component: "guard-b",
            module: "@deepseek-ai/dsh-tool-call-timeout-policy".into(),
            config: Value::Null,
            dependencies: Vec::new(),
            delegate_external_tools: Default::default(),
            expose_tools: None,
            capabilities: [Capability::AroundTool].into(),
        },
    )
    .unwrap();
    assemble(&kernel, "alpha", "rust-loop", &["exec-short"], &["guard-b"]);
    let registry = kernel.registry("alpha").unwrap();
    assert!(
        registry
            .components
            .iter()
            .any(|component| component.component == "guard-b")
    );
    assert!(
        registry
            .components
            .iter()
            .all(|component| component.component != "guard-a")
    );
    let swapped = outcome(
        &kernel,
        "alpha",
        &submit(&kernel, "alpha", "swapped", "exec", longer.clone()),
    );
    assert_eq!(swapped.code.as_deref(), Some("TOOL_TIMEOUT"), "{swapped:?}");

    assemble(&kernel, "alpha", "rust-loop", &["exec-short"], &[]);
    let retired = kernel.collect_retired(Duration::from_secs(3));
    assert_eq!(retired.pending, 0, "{retired:?}");
    assert!(
        retired.cleaned.iter().all(|item| item.failures.is_empty()),
        "{retired:?}"
    );
    kernel
        .unregister_components(&["guard-a", "guard-b"])
        .unwrap();
    assert_eq!(runtime_revision(&kernel, "alpha"), alpha_revision);
    assert_eq!(kernel.registry("beta").unwrap().revision(), beta_revision);

    for scope in ["alpha", "beta"] {
        let unguarded = outcome(
            &kernel,
            scope,
            &submit(&kernel, scope, "unguarded", "exec", longer.clone()),
        );
        assert!(
            !unguarded.failed && unguarded.data.as_str().unwrap().contains("alive"),
            "{unguarded:?}"
        );
    }
}

#[test]
#[ignore = "requires Node 24 and the pinned DSH and OpenClaw releases"]
fn stock_dsh_tool_is_usable_from_openclaw_loop_and_claude_command_hook() {
    let scratch = Scratch::new();
    let site_packages = scratch
        .0
        .join("dependencies/python/lib/python3.12/site-packages");
    let python = scratch.0.join("dependencies/python/bin/python3");
    fs::create_dir_all(&site_packages).unwrap();
    fs::create_dir_all(python.parent().unwrap()).unwrap();
    // This upstream tool validates paths and metadata without running the binary.
    fs::write(&python, "").unwrap();
    fs::write(scratch.0.join("runtime.json"), json!({
        "desktopVersion":"test","platform":"linux","arch":std::env::consts::ARCH.replace("x86_64", "x64").replace("aarch64", "arm64"),
        "python":"3.12.0","pythonPackages":{"pillow":"12.0.0"}
    }).to_string()).unwrap();
    let mut builder = builder();
    plugin(
        &mut builder,
        "dsh-workspace-tool",
        "@deepseek-ai/dsh-tool-workspace-dependencies",
        json!({"source":scratch.0}),
        [Capability::Tool],
    );
    for (id, args, capability) in [
        (
            "oc-loop",
            vec![
                file("adapters/openclaw-loop.mjs"),
                required("AIOS_OPENCLAW_CORE"),
            ],
            Capability::Loop,
        ),
        (
            "cc-hook",
            vec![
                file("adapters/claude-command.mjs"),
                format!("^{WORKSPACE_TOOL}$"),
                "/usr/bin/python3".into(),
                file("tests/dsh-claude-pretool.py"),
            ],
            Capability::BeforeTool,
        ),
    ] {
        adapter::register(
            &mut builder,
            Adapter {
                delegate_external_tools: Default::default(),
                component: id,
                binding: id,
                capabilities: [capability].into(),
                command: node(args),
            },
        )
        .unwrap();
    }
    let kernel = builder.build();
    assemble(
        &kernel,
        "alpha",
        "oc-loop",
        &["dsh-workspace-tool"],
        &["cc-hook"],
    );
    let rewritten = outcome(
        &kernel,
        "alpha",
        &submit(
            &kernel,
            "alpha",
            "rewrite",
            WORKSPACE_TOOL,
            json!({"cc_probe":"rewrite"}),
        ),
    );
    assert!(!rewritten.failed, "{rewritten:?}");
    assert_eq!(rewritten.data["python"], json!(python));
    assert_eq!(rewritten.data["pythonDistributions"]["pillow"], "12.0.0");
    let denied = outcome(
        &kernel,
        "alpha",
        &submit(
            &kernel,
            "alpha",
            "deny",
            WORKSPACE_TOOL,
            json!({"cc_probe":"deny"}),
        ),
    );
    assert!(denied.failed);
    assert_eq!(denied.data, "Claude Code vetoed DSH tool");
}

#[test]
#[ignore = "requires Node 24 and the pinned OpenClaw hook runner"]
fn openclaw_hooks_keep_their_native_snapshot_and_protect_frozen_arguments() {
    let mut builder = builder();
    adapter::register(
        &mut builder,
        Adapter {
            delegate_external_tools: Default::default(),
            component: "echo",
            binding: "echo",
            capabilities: [Capability::Tool].into(),
            command: WorkerCommand {
                program: "/usr/bin/python3".into(),
                args: vec![file("tests/python-tool.py")],
                env: Vec::new(),
                timeout: Duration::from_secs(5),
            },
        },
    )
    .unwrap();
    for (binding, args) in [
        (
            "oc-hooks",
            vec![
                file("adapters/openclaw-hooks.mjs"),
                required("AIOS_OPENCLAW_HOOK_RUNNER"),
                file("tests/openclaw-tool-hooks.mjs"),
            ],
        ),
        (
            "cc-hook",
            vec![
                file("adapters/claude-command.mjs"),
                "^echo$".into(),
                "/usr/bin/python3".into(),
                file("tests/claude-pretool.py"),
            ],
        ),
    ] {
        adapter::register(
            &mut builder,
            Adapter {
                delegate_external_tools: Default::default(),
                component: binding,
                binding,
                capabilities: [Capability::BeforeTool].into(),
                command: node(args),
            },
        )
        .unwrap();
    }
    let kernel = builder.build();
    assemble(
        &kernel,
        "alpha",
        "rust-loop",
        &["echo"],
        &["oc-hooks", "cc-hook"],
    );
    let observed = outcome(
        &kernel,
        "alpha",
        &submit(
            &kernel,
            "alpha",
            "snapshot",
            "echo",
            json!({"text":"original"}),
        ),
    );
    assert_eq!(observed.data, "Python:saw original");
    let rejected = outcome(
        &kernel,
        "alpha",
        &submit(
            &kernel,
            "alpha",
            "freeze",
            "echo",
            json!({"text":"rewrite"}),
        ),
    );
    assert!(rejected.failed);
    assert_eq!(
        rejected.data,
        "tool arguments changed after an approval request froze them"
    );
}
