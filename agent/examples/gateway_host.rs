use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{io, thread};

use aios_agent::adapter::{self, Adapter, Capability, WorkerCommand};
use aios_agent::composition::{AgentLayout, Binding};
use aios_agent::gateway::{OpenClawGateway, register_openclaw};
use aios_agent::{
    Entry, Inference, InferenceResult, Message, Model, ModelRequest, Result, TurnStatus,
    register_native,
};
use aios_kernel::{ComponentSelection, Kernel, KernelBuilder, Manifest};

struct ScriptedModel(Option<PathBuf>);
impl Inference for ScriptedModel {
    fn infer(&self, request: ModelRequest, cancel: &AtomicBool) -> Result<InferenceResult> {
        let Some(Message::User(input)) = request.messages.last() else {
            return Err("expected user input".into());
        };
        if let Some(release) = self.0.as_ref().filter(|_| input == "hold gateway turn") {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !release.exists() {
                if cancel.load(Ordering::Acquire) {
                    return Err("Gateway test turn cancelled".into());
                }
                if Instant::now() >= deadline {
                    return Err("Gateway test did not release its held turn".into());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let history = request
            .messages
            .iter()
            .filter(|message| matches!(message, Message::Assistant(_)))
            .count();
        Ok(InferenceResult::Answer(format!(
            "Rust kernel [{history}] {input}"
        )))
    }
}

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("missing {name}"))
}

fn install_loop(kernel: &Kernel, id: &'static str, script: &str, source: &str) -> Result<()> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("adapters")
        .join(script);
    adapter::install(
        kernel,
        Adapter {
            delegate_external_tools: Default::default(),
            component: id,
            binding: id,
            capabilities: [Capability::Loop].into(),
            command: WorkerCommand {
                program: required("AIOS_NODE").into(),
                args: vec![path.display().to_string(), required(source)],
                env: Vec::new(),
                timeout: Duration::from_secs(10),
            },
        },
    )
}

const GATEWAY_OBSERVERS: [Binding; 2] = [
    Binding {
        component: "initial-observer",
        address: "initial-observer",
    },
    Binding {
        component: "replacement-observer",
        address: "replacement-observer",
    },
];

fn register_observers(builder: &mut KernelBuilder, descriptor: &str) -> Result<()> {
    let adapter_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("adapters/openclaw-package.mjs");
    let openclaw = PathBuf::from(required("AIOS_OPENCLAW_CLI"));
    let root = openclaw
        .parent()
        .ok_or("OpenClaw path needs a package directory")?;
    for binding in GATEWAY_OBSERVERS {
        adapter::register(
            builder,
            Adapter {
                delegate_external_tools: Default::default(),
                component: binding.component,
                binding: binding.address,
                capabilities: [
                    Capability::GatewayStart,
                    Capability::GatewayStop,
                    Capability::RunStopped,
                ]
                .into(),
                command: WorkerCommand {
                    program: required("AIOS_NODE").into(),
                    args: vec![
                        adapter_path.display().to_string(),
                        root.display().to_string(),
                        descriptor.into(),
                    ],
                    env: vec![
                        ("HOME".into(), required("HOME")),
                        (
                            "OPENCLAW_STATE_DIR".into(),
                            required("AIOS_GATEWAY_OBSERVER_STATE"),
                        ),
                        (
                            "AIOS_GATEWAY_OBSERVER_LOG".into(),
                            required("AIOS_GATEWAY_OBSERVER_LOG"),
                        ),
                        (
                            "AIOS_GATEWAY_OBSERVER_LABEL".into(),
                            binding.component.into(),
                        ),
                    ],
                    timeout: Duration::from_secs(10),
                },
            },
        )?;
    }
    Ok(())
}

fn local_turn(kernel: &Kernel, session: &str, input: &str) -> Result<()> {
    let entry = kernel
        .service::<Entry>("agent")
        .ok_or("Agent entry missing")?;
    let ticket = entry
        .call(|entry, ctx| entry.submit(ctx, session, format!("local:{input}"), input.into()))??;
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        match entry.call(|entry, ctx| entry.follow(ctx, &ticket))?? {
            TurnStatus::Completed(text) => {
                println!("{text}");
                return Ok(());
            }
            TurnStatus::Pending if Instant::now() < until => {
                thread::sleep(Duration::from_millis(5))
            }
            status => return Err(format!("local turn did not complete: {status:?}").into()),
        }
    }
}

fn main() -> Result<()> {
    let mut builder = KernelBuilder::new();
    register_native(&mut builder)?;
    register_openclaw(&mut builder)?;
    let observer_descriptor = std::env::var("AIOS_GATEWAY_OBSERVER_DESCRIPTOR").ok();
    if let Some(descriptor) = &observer_descriptor {
        register_observers(&mut builder, descriptor)?;
    }
    builder.register(Manifest::new("script").provides::<Model>(0), |ctx| {
        ctx.publish::<Model>(Box::new(ScriptedModel(
            std::env::var_os("AIOS_GATEWAY_TEST_RELEASE").map(PathBuf::from),
        )))
    })?;
    let kernel = Arc::new(builder.build());
    let directory = required("AIOS_GATEWAY_DIRECTORY");
    let ledger = std::env::var_os("AIOS_GATEWAY_LEDGER").map(PathBuf::from);
    let base = [
        match ledger {
            Some(directory) => ComponentSelection::configured("agent-durable-ledger", directory),
            None => ComponentSelection::new("agent-ledger"),
        },
        ComponentSelection::new("agent-context"),
        ComponentSelection::new("script"),
        ComponentSelection::new("gateway-lifecycle"),
    ];
    let mut layout = AgentLayout {
        driver: Binding {
            component: "rust-loop",
            address: "rust",
        },
        tools: &[],
        context_engine: None,
        hooks: if observer_descriptor.is_some() {
            &GATEWAY_OBSERVERS[..1]
        } else {
            &[]
        },
        base: &base,
    };
    layout.apply(&kernel, "agent", None)?;
    let gateway = OpenClawGateway {
        host: Arc::downgrade(&kernel),
        agent_scope: "agent".into(),
        node: required("AIOS_NODE").into(),
        cli: required("AIOS_OPENCLAW_CLI").into(),
        path: required("AIOS_GATEWAY_SOCKET").into(),
        directory: directory.clone().into(),
        env: [
            "HOME",
            "OPENCLAW_CONFIG_PATH",
            "OPENCLAW_STATE_DIR",
            "OPENCLAW_GATEWAY_TOKEN",
            "AIOS_GATEWAY_SOCKET",
            "AIOS_DISPATCH_DIRECTORY",
            "AIOS_OPENCLAW_CLI_ADAPTER",
        ]
        .into_iter()
        .map(|name| (name.to_owned(), required(name)))
        .collect(),
    };
    kernel.commit(kernel.prepare_configured(
        "gateway",
        &[ComponentSelection::configured("openclaw-gateway", gateway)],
    )?)?;
    let detach = || -> Result<()> {
        kernel.commit(kernel.prepare("gateway", &[])?)?;
        let retired = kernel
            .collect_scope_retired("gateway", Duration::from_secs(5))
            .ok_or("gateway scope missing")?;
        if retired.pending != 0 {
            return Err("Gateway retirement is still pending".into());
        }
        println!("Gateway detached");
        Ok(())
    };
    let mut running = true;
    for line in io::stdin().lines() {
        let line = line?;
        match line.trim() {
            "" => break,
            "detach" if running => {
                detach()?;
                running = false;
            }
            "replace-observer" if observer_descriptor.is_some() => {
                layout.hooks = &GATEWAY_OBSERVERS[1..];
                layout.apply(&kernel, "agent", kernel.registry("agent").as_ref())?;
                kernel.collect_scope_retired("agent", Duration::from_secs(3));
                println!("Gateway observer replaced");
            }
            "swap-rust" => {
                layout.driver = Binding {
                    component: "rust-loop",
                    address: "rust",
                };
                layout.apply(&kernel, "agent", kernel.registry("agent").as_ref())?;
                kernel.collect_scope_retired("agent", Duration::from_secs(3));
                println!("AIOS Loop switched to Rust");
            }
            command @ ("swap" | "swap-dsh") => {
                let (id, script, source, label) = if command == "swap-dsh" {
                    ("dsh-loop", "dsh-loop.mjs", "AIOS_DSH_ROOT", "DSH")
                } else {
                    (
                        "openclaw-loop",
                        "openclaw-loop.mjs",
                        "AIOS_OPENCLAW_CORE",
                        "OpenClaw",
                    )
                };
                install_loop(&kernel, id, script, source)?;
                layout.driver = Binding {
                    component: id,
                    address: id,
                };
                layout.apply(&kernel, "agent", kernel.registry("agent").as_ref())?;
                kernel.collect_scope_retired("agent", Duration::from_secs(3));
                println!("AIOS Loop switched to {label}");
            }
            command if command.starts_with("local ") => {
                let (session, input) = command[6..]
                    .split_once(' ')
                    .ok_or("expected local session and input")?;
                local_turn(&kernel, session, input)?;
            }
            command if command.starts_with("reset ") => {
                let session = &command[6..];
                let epoch = kernel
                    .service::<Entry>("agent")
                    .ok_or("Agent entry unavailable")?
                    .call(|entry, ctx| entry.reset(ctx, session))??;
                println!("Rust session reset to epoch {epoch}");
            }
            session => {
                if running {
                    detach()?;
                }
                return local_turn(&kernel, session, "local");
            }
        }
    }
    if running {
        detach()?;
    }
    Ok(())
}
