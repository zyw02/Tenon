//! Adapter and policy wiring. The same fixture plugins are used in each comparison.
use std::collections::BTreeSet;
use std::env;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agentcore::AgentCore;
use aios_agent::adapter::{self, Adapter, Capability, WorkerChannel, WorkerCommand, dsh};
use aios_agent::channel_policy::{PluginScheduling, ProductScheduling, SingleInstanceChannel};
use aios_kernel::{KernelBuilder, Manifest, Service, ServiceId};
use instance_check::StatsTool;
use serde_json::{Value, json};

pub const NAME: &str = "trace-provider";
pub const NEIGHBOR: &str = "neighbor";
pub const LATE_COUNT: usize = 20;
pub const LATE_NS: u64 = 250_000_000;
pub const ENTRY: &str = "core-entry";
pub const WORKER: &str = "dsh-worker";
pub const SCOPE: &str = "experiment";
pub const CHANNEL_SIZE: usize = 2048;
pub const IPC_BYTES: usize = 8 * 1024 * 1024;
pub const TIMEOUT_MS: u64 = 120_000;

pub struct Entry;
impl Service for Entry {
    const ID: ServiceId = ServiceId {
        name: "test.agent-entry",
        major: 1,
    };
    type Api = Arc<AgentCore>;
}
pub struct StatPort;
impl Service for StatPort {
    const ID: ServiceId = ServiceId {
        name: "test.stats",
        major: 1,
    };
    type Api = Arc<StatsTool>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Rust,
    Ts,
    Read,
    Dsh,
}

#[derive(Clone, Copy)]
pub struct Layout<'a> {
    pub kind: Kind,
    pub count: usize,
    pub mode: &'a str,
}

impl Layout<'_> {
    pub fn neighbors(self) -> bool {
        self.mode.starts_with("mix-")
    }

    pub fn late(self, i: usize) -> bool {
        self.neighbors() && i >= self.count - LATE_COUNT
    }

    pub fn entry_flow(self, i: usize) -> u64 {
        if matches!(self.mode, "mix-fair" | "mix-both") {
            1 + self.late(i) as u64
        } else {
            0
        }
    }

    pub fn origins(self) -> usize {
        if self.mode.starts_with("flows") { 8 } else { 1 }
    }
}

impl Kind {
    pub fn parse(value: &str) -> Self {
        match value {
            "rust" => Self::Rust,
            "ts" => Self::Ts,
            "read" => Self::Read,
            "dsh" => Self::Dsh,
            _ => panic!("expected rust, ts, read or dsh"),
        }
    }
}

// 0 is an experimental control with the legacy unscheduled service, never an
// S3 policy. The load generator still releases all users at the same instant.
pub fn policy(limit: usize) -> Option<SingleInstanceChannel> {
    if limit == 0 {
        return None;
    }
    let declaration: PluginScheduling = serde_json::from_value(
        json!({"concurrency":"unlimited","execution":"async","replication":"singleton"}),
    )
    .unwrap();
    let product: ProductScheduling = serde_json::from_value(json!({
        "maxInFlight":limit,"queueCapacity":CHANNEL_SIZE,"queueBytes":IPC_BYTES,
        "timeoutMs":TIMEOUT_MS,"replicas":{"min":1,"max":1},"scaling":"fixed"
    }))
    .unwrap();
    Some(SingleInstanceChannel::resolve(declaration, Some(&product)).unwrap())
}

pub fn register_local<S: Service>(
    builder: &mut KernelBuilder,
    name: &'static str,
    api: S::Api,
    limit: usize,
) -> aios_agent::Result<()>
where
    S::Api: Clone + Sized,
{
    let mut manifest = Manifest::new(name).provide::<S>(0);
    if let Some(rule) = policy(limit) {
        manifest = manifest.scheduled(rule.schedule());
    }
    builder.register(manifest, move |ctx| ctx.provide::<S>(Box::new(api.clone())))?;
    Ok(())
}

fn path(p: &Path) -> String {
    p.to_str().unwrap().into()
}
pub fn line(i: usize) -> String {
    format!("trace-line-{i:05}")
}
pub fn readfile() -> String {
    env::var("EXP_READ").unwrap()
}
pub fn expected(kind: Kind, i: usize) -> Value {
    match kind {
        Kind::Read => {
            json!({"path":readfile(),"offset":i+1,"lines":[{"number":i+1,"text":line(i)}],"totalLines":2000})
        }
        Kind::Dsh => json!({"request":i,"answer":line(i)}),
        _ => StatsTool::expect(i),
    }
}

pub fn register_node(
    builder: &mut KernelBuilder,
    layout: Layout<'_>,
    limit: usize,
    transport_max: usize,
    output: &str,
) -> aios_agent::Result<()> {
    let Layout { kind, count, mode } = layout;
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = env::var("AIOS_DSH_ROOT")?;
    let capabilities = BTreeSet::from([Capability::Tool]);
    let cap = NonZeroUsize::new(transport_max).unwrap();
    let mut connection = WorkerChannel {
        max_in_flight: cap,
        queue_capacity: CHANNEL_SIZE,
        queue_bytes: IPC_BYTES,
        plugin_limits: Default::default(),
    };
    let mut cmd = WorkerCommand {
        program: PathBuf::from(env::var("AIOS_NODE")?),
        args: vec![],
        env: vec![],
        timeout: Duration::from_millis(TIMEOUT_MS),
    };
    if kind == Kind::Dsh {
        cmd.args = vec![
            path(&here.join("dsh-sessions.mjs")),
            root,
            readfile(),
            count.to_string(),
            "worker".into(),
            output.into(),
        ];
        if layout.origins() > 1 {
            cmd.args.push(mode.into());
        }
        let adapter = Adapter {
            component: NAME,
            binding: NAME,
            capabilities,
            delegate_external_tools: Default::default(),
            command: cmd,
        };
        return if let Some(rule) = policy(limit) {
            adapter::register_scheduled(builder, adapter, connection, rule)
        } else {
            adapter::register_with_channel(builder, adapter, connection)
        };
    }
    // IPC accepts the same number of envelopes across all S3 comparisons.
    // Only the resolved per-provider kernel policy changes between groups.
    connection.plugin_limits.insert(NAME.into(), cap);
    if layout.neighbors() {
        assert_eq!(kind, Kind::Read);
        connection.plugin_limits.insert(NEIGHBOR.into(), cap);
    }
    cmd.args = vec![
        path(
            &here
                .join("../../../agent/adapters/dsh-runtime.mjs")
                .canonicalize()?,
        ),
        root,
    ];
    dsh::register_runtime_with_channel(builder, WORKER, cmd, connection)?;
    let (module, config, tools, deps) = match kind {
        Kind::Ts => (
            path(&here.join("trace-stats.mts")),
            json!({"input":path(&Path::new("trace/sample.json").canonicalize()?),
            "records":format!("{output}.ts"),"count":count}),
            "trace_stats",
            vec![],
        ),
        Kind::Read => (
            "@deepseek-ai/dsh-tool-fs".to_string(),
            json!({
                "read":true,"readImage":false,"write":false,"edit":false,"applyPatch":false
            }),
            "read",
            vec![
                "@deepseek-ai/dsh-fs-local",
                "@deepseek-ai/dsh-working-directory",
            ],
        ),
        _ => unreachable!(),
    };
    let plugin = dsh::DshPlugin {
        component: NAME,
        module,
        config,
        capabilities,
        delegate_external_tools: Default::default(),
        expose_tools: Some(BTreeSet::from([tools.to_string()])),
        dependencies: deps
            .into_iter()
            .map(|s| dsh::DshDependency {
                module: s.to_owned(),
                config: json!({}),
            })
            .collect(),
    };
    let mut register = |p| {
        if let Some(rule) = policy(limit) {
            dsh::register_plugin_with_channel(builder, p, rule)
        } else {
            dsh::register_plugin(builder, p)
        }
    };
    if layout.neighbors() {
        register(dsh::DshPlugin {
            component: NEIGHBOR,
            ..plugin.clone()
        })?;
    }
    register(plugin)
}
