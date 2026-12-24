//! Exercise the public registration paths, not just the wire protocol.
#![cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use aios_agent::adapter::{self, Adapter, Capability, WorkerChannel, WorkerCommand, dsh};
use aios_agent::{Gate, HookContext, Hooks, ToolCall, ToolInvocation, ToolOutcome, ToolSpec};
use aios_kernel::{Kernel, KernelBuilder};
use serde_json::{Value, json};

fn command(args: Vec<String>) -> WorkerCommand {
    WorkerCommand {
        program: std::env::var("AIOS_NODE").expect("set AIOS_NODE").into(),
        args,
        timeout: Duration::from_secs(8),
        env: Vec::new(),
    }
}

fn file(f: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(f)
        .to_string_lossy()
        .into_owned()
}

fn concurrent() -> WorkerChannel {
    WorkerChannel {
        max_in_flight: 2.try_into().unwrap(),
        ..Default::default()
    }
}

fn call(
    kernel: &Kernel,
    text: &str,
    short: bool,
    finish: impl Fn(&aios_agent::Cancelled<'_>),
) -> ToolOutcome {
    let context = HookContext {
        agent: "one".into(),
        session: text.into(),
        epoch: 1,
        turn: 1,
        delegation: None,
    };
    let call = ToolCall {
        id: text.into(),
        name: "probe".into(),
        arguments: json!({"text":text}),
    };
    let tool = ToolSpec {
        name: "probe".into(),
        description: "Test".into(),
        input_schema: json!({}),
        timeout_ms: Some(if short { 900 } else { 6000 }),
        cooperative_cancel: true,
    };
    let invocation = ToolInvocation {
        context: &context,
        call: &call,
        tools: &[tool],
        cancelled: &|| false,
    };
    let guard = kernel.service_named::<Hooks>("one", "guard").unwrap();
    let claude = kernel.service_named::<Hooks>("one", "claude").unwrap();
    // Respect the real phase order: apply the Claude Code pre-tool decision,
    // then let the DSH wrapper govern only the authorized call.
    let decision = claude
        .call(|cc, _| cc.before_tool_effect(&invocation))
        .unwrap()
        .unwrap()
        .gate;
    let authorized = match (short, decision) {
        (true, Gate::Pass) => call.clone(),
        (false, Gate::Replace(args)) => ToolCall {
            arguments: args,
            ..call.clone()
        },
        (_, other) => panic!("unexpected authorization for {text}: {other:?}"),
    };
    let checked = ToolInvocation {
        call: &authorized,
        ..invocation
    };
    guard
        .call(|provider, _| {
            provider.around_tool(&checked, &mut |cancelled| {
                finish(cancelled);
                Ok(ToolOutcome {
                    failed: cancelled(),
                    data: authorized.arguments["text"].clone(),
                    code: None,
                })
            })
        })
        .unwrap()
        .unwrap()
}

#[test]
#[ignore = "requires AIOS_NODE, AIOS_DSH_ROOT and python3"]
fn shared_dsh_and_claude_workers_isolate_overlapping_calls_through_the_kernel() {
    // The wrapper only rendezvouses. The existing Claude Code hook reads its
    // normal stdin and produces its original result, without using a Rust SDK.
    let scratch = std::env::temp_dir().join(format!("aios-cc-channel-{}", std::process::id()));
    std::fs::create_dir(&scratch).unwrap();
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Guard(scratch.clone());
    let rendezvous = r#"
import os, pathlib, runpy, sys, time
root = pathlib.Path(sys.argv[1])
(root / str(os.getpid())).touch()
end = time.monotonic() + 2
while len(list(root.iterdir())) < 2:
    if time.monotonic() > end: raise RuntimeError("no second hook")
    time.sleep(.01)
runpy.run_path(sys.argv[2], run_name="__main__")
"#;
    #[cfg(feature = "scheduling")]
    let mut builder = KernelBuilder::with_service_channels();
    #[cfg(not(feature = "scheduling"))]
    let mut builder = KernelBuilder::new();
    let mut limits = concurrent();
    limits
        .plugin_limits
        .insert("guard".into(), 2.try_into().unwrap());
    dsh::register_runtime_with_channel(
        &mut builder,
        "runtime",
        command(vec![
            file("adapters/dsh-runtime.mjs"),
            std::env::var("AIOS_DSH_ROOT").unwrap(),
        ]),
        limits.clone(),
    )
    .unwrap();
    dsh::register_plugin(
        &mut builder,
        dsh::DshPlugin {
            component: "guard",
            module: "@deepseek-ai/dsh-tool-call-timeout-policy".into(),
            config: Value::Null,
            dependencies: vec![],
            expose_tools: None,
            capabilities: [Capability::AroundTool].into(),
            delegate_external_tools: Default::default(),
        },
    )
    .unwrap();
    adapter::register_with_channel(
        &mut builder,
        Adapter {
            component: "claude",
            binding: "claude",
            capabilities: [Capability::BeforeTool].into(),
            delegate_external_tools: Default::default(),
            command: command(vec![
                file("adapters/claude-command.mjs"),
                "^probe$".into(),
                "python3".into(),
                "-c".into(),
                rendezvous.into(),
                scratch.display().to_string(),
                file("tests/claude-pretool.py"),
            ]),
        },
        concurrent(),
    )
    .unwrap();
    #[cfg(feature = "scheduling")]
    limits.declare_mounts(&mut builder).unwrap();
    let kernel = builder.build();
    let prepared = kernel
        .prepare("one", &["runtime", "guard", "claude"])
        .unwrap();
    kernel.commit(prepared).unwrap();
    let (finished, wait) = mpsc::channel();
    let (overlap, second) = mpsc::channel();
    thread::scope(|scope| {
        let kernel = &kernel;
        let short = scope.spawn(move || {
            let reply = call(kernel, "slow", true, |cancelled| {
                second.recv_timeout(Duration::from_secs(3)).unwrap();
                let until = Instant::now() + Duration::from_secs(3);
                while !cancelled() {
                    assert!(Instant::now() < until, "expected the short DSH deadline");
                    thread::sleep(Duration::from_millis(2));
                }
            });
            finished.send(()).unwrap();
            reply
        });
        let other = call(kernel, "rewrite", false, |cancelled| {
            overlap.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(4)).unwrap();
            assert!(!cancelled(), "another caller was cancelled");
        });
        assert_eq!(short.join().unwrap().code.as_deref(), Some("TOOL_TIMEOUT"));
        assert_eq!(other.data, "claude rewrite");
        assert!(!other.failed);
    });
    let retire = kernel.prepare("one", &[]).unwrap();
    kernel.commit(retire).unwrap();
}
