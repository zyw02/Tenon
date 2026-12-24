//! Optional mixed workload. Both binaries link the exact same assembly code
//! and use the same Node workers. No plugin implementation is patched.
use aios_agent::adapter::{self, Adapter, Capability, WorkerChannel, WorkerCommand, dsh};
use aios_agent::composition::Binding;
use aios_agent::{Hooks, Loop, Result, Tool};
use aios_kernel::{Kernel, KernelBuilder, Load};
use serde_json::json;
use std::time::Duration;

pub(super) const RUNTIME: &str = "dsh-runtime";
pub(super) const READ: Binding = Binding {
    component: "files",
    address: "files",
};
pub(super) const HOOKS: [Binding; 2] = [
    Binding {
        component: "claude",
        address: "claude",
    },
    Binding {
        component: "deadline",
        address: "deadline",
    },
];

pub(super) fn driver() -> Binding {
    match std::env::var("AIOS_PROBE_LOOP")
        .as_deref()
        .unwrap_or("rust")
    {
        "rust" => Binding {
            component: "rust-loop",
            address: "rust",
        },
        "dsh" => Binding {
            component: "dsh-loop",
            address: "dsh",
        },
        "openclaw" => Binding {
            component: "openclaw-loop",
            address: "openclaw",
        },
        _ => panic!("unsupported benchmark driver"),
    }
}

pub(super) fn register(builder: &mut KernelBuilder) -> Result<usize> {
    let adapters = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../agent/adapters");
    let command = |args| -> Result<WorkerCommand> {
        Ok(WorkerCommand {
            program: std::env::var("AIOS_NODE")?.into(),
            args,
            env: Vec::new(),
            timeout: Duration::from_secs(15),
        })
    };
    let mut channel = WorkerChannel {
        max_in_flight: 16.try_into()?,
        queue_capacity: 128,
        queue_bytes: 8 * 1024 * 1024,
        ..Default::default()
    };
    let driver = driver();
    if driver.address != "rust" {
        let source = if driver.address == "dsh" {
            "AIOS_DSH_ROOT"
        } else {
            "AIOS_OPENCLAW_CORE"
        };
        adapter::register_with_channel(
            builder,
            Adapter {
                component: driver.component,
                binding: driver.address,
                capabilities: [Capability::Loop].into(),
                delegate_external_tools: Default::default(),
                command: command(vec![
                    adapters
                        .join(format!("{}.mjs", driver.component))
                        .display()
                        .to_string(),
                    std::env::var(source)?,
                ])?,
            },
            channel.clone(),
        )?;
    }
    // Read and check every PreToolUse packet. The live shell command is
    // intentionally tiny. It does not replace DSH's own read implementation.
    adapter::register_with_channel(builder, Adapter {
        component: "claude", binding: "claude",
        capabilities: [Capability::BeforeTool].into(),
        delegate_external_tools: Default::default(),
        command: command(vec![
            adapters.join("claude-command.mjs").display().to_string(), "^read$".into(),
            "/bin/sh".into(), "-c".into(),
            r#"IFS= read -r input || :; case "$input" in *PreToolUse*read*file_path*) exit 0;; *) exit 2;; esac"#.into(),
        ])?,
    }, channel.clone())?;
    channel.plugin_limits.insert("files".into(), 8.try_into()?);
    channel
        .plugin_limits
        .insert("deadline".into(), 16.try_into()?);
    dsh::register_runtime_with_channel(
        builder,
        RUNTIME,
        command(vec![
            adapters.join("dsh-runtime.mjs").display().to_string(),
            std::env::var("AIOS_DSH_ROOT")?,
        ])?,
        channel.clone(),
    )?;
    dsh::register_plugin(
        builder,
        dsh::DshPlugin {
            component: "files",
            module: "@deepseek-ai/dsh-tool-fs".into(),
            config: json!({"read":true,"write":false,"readImage":false,"edit":false,"applyPatch":false}),
            dependencies: [
                "@deepseek-ai/dsh-fs-local",
                "@deepseek-ai/dsh-working-directory",
            ]
            .into_iter()
            .map(|m| dsh::DshDependency {
                module: m.into(),
                config: json!({}),
            })
            .collect(),
            capabilities: [Capability::Tool].into(),
            delegate_external_tools: Default::default(),
            expose_tools: Some(["read".into()].into()),
        },
    )?;
    dsh::register_plugin(
        builder,
        dsh::DshPlugin {
            component: "deadline",
            module: "@deepseek-ai/dsh-tool-call-timeout-policy".into(),
            config: serde_json::Value::Null,
            dependencies: Vec::new(),
            expose_tools: None,
            capabilities: [Capability::AroundTool].into(),
            delegate_external_tools: Default::default(),
        },
    )?;
    channel.declare_mounts(builder)?;
    // Every long-lived monitor consumes one scope task, including the
    // additional connection when the selected driver is a JS Agent Loop.
    Ok(64 - 2 - usize::from(driver.address != "rust"))
}

pub(super) fn channels(k: &Kernel) -> [(&'static str, Load); 4] {
    [
        (
            "driver",
            k.service_named::<Loop>("qa", driver().address)
                .unwrap()
                .load()
                .unwrap()
                .unwrap(),
        ),
        (
            "files",
            k.service_named::<Tool>("qa", "files")
                .unwrap()
                .load()
                .unwrap()
                .unwrap(),
        ),
        (
            "claude",
            k.service_named::<Hooks>("qa", "claude")
                .unwrap()
                .load()
                .unwrap()
                .unwrap(),
        ),
        (
            "deadline",
            k.service_named::<Hooks>("qa", "deadline")
                .unwrap()
                .load()
                .unwrap()
                .unwrap(),
        ),
    ]
}
