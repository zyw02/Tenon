//! One optimized Linux binary. Switch only host wiring at run time.
//! No changes to the Agent, transport, tool, task quota or plugin internals.
use aios_agent::{Entry, Model, Ticket, Tool, TurnStatus};
use aios_kernel::{CallContext, CallOptions, Kernel, Load, Service, ServiceHandle, ServiceId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Barrier, watch};

const SCOPE: &str = "measure";
const WAITING: usize = 4096;
const BYTES: usize = 32 << 20;
const READ_INTERVAL_MS: u64 = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    endpoint: String,
    mode: String,
    workload: String,
    #[serde(default)]
    durable: Option<String>,
    waves: Vec<Wave>,
}
#[derive(Deserialize)]
struct Wave {
    name: String,
    inputs: Vec<String>,
    step_us: u64,
    pause_ms: u64,
}
struct Gateway;
impl Service for Gateway {
    const ID: ServiceId = ServiceId {
        name: "test.request",
        major: 1,
    };
    type Api = ();
}

#[allow(dead_code)]
mod stock {
    // Use the CLI's actual native tool and model factory, including its HTTP codec.
    include!("../../../../agent/examples/cli/agent.rs");
    use super::{BYTES, Gateway, Plan, SCOPE, WAITING};
    use aios_kernel::{
        BlockingLimits, Concurrency, Kernel as HostKernel, QueueLimits, Replication,
        ServiceSchedule,
    };
    use std::num::NonZeroUsize as N;
    pub(super) fn build(plan: &Plan) -> Result<(HostKernel, &'static str)> {
        assert!(plan.endpoint.starts_with("http://127.0.0.1:"));
        let (auto, pool, gateway) = match plan.mode.as_str() {
            "off" => (false, false, None),
            "auto" => (true, false, None),
            "pool" => (false, true, None),
            "both" => (true, true, None),
            "front-off" => (false, false, Some(false)),
            "front-on" => (true, false, Some(true)),
            "front-pool-off" => (false, true, Some(false)),
            "front-pool-on" => (true, true, Some(true)),
            "mount-off" | "mount-on" => (false, true, None),
            _ => panic!("invalid control"),
        };
        // Same native schedules and IPC admission on both sides. Only the
        // Rust service guard immediately before the TS mount is switched.
        let mount_pair = plan.mode.starts_with("mount-");
        assert!(!mount_pair || plan.workload == "dsh");
        let mut b = if auto {
            KernelBuilder::with_service_channels()
        } else {
            KernelBuilder::new()
        };
        let width = aios_kernel::ScopeLimits::default().background_tasks;
        assert_eq!(width.get(), 64);
        let queue = QueueLimits::new(WAITING, BYTES)?;
        if pool {
            b.blocking_pool(BlockingLimits::new(width, queue));
        }
        register_native(&mut b)?;
        let model: ModelConfig =
            serde_json::from_value(json!({"name":"fixture","endpoint":plan.endpoint}))?;
        register_models(&mut b, model, BTreeMap::new())?;
        let mut base = vec![
            match &plan.durable {
                Some(dir) => {
                    ComponentSelection::configured("agent-durable-ledger", PathBuf::from(dir))
                }
                None => ComponentSelection::new("agent-ledger"),
            },
            ComponentSelection::new("agent-context"),
            ComponentSelection::new("agent-http-model"),
        ];
        let use_dsh = plan.workload == "dsh";
        let id = if use_dsh {
            let name = "files";
            let mut channel = WorkerChannel {
                max_in_flight: N::new(8).unwrap(),
                queue_capacity: 64,
                queue_bytes: 1 << 20,
                ..Default::default()
            };
            channel
                .plugin_limits
                .insert(name.into(), N::new(8).unwrap());
            dsh::register_runtime_with_channel(
                &mut b,
                "dsh-runtime",
                WorkerCommand {
                    program: std::env::var("AIOS_NODE")?.into(),
                    args: vec![
                        std::env::var("AIOS_DSH_ADAPTER")?,
                        std::env::var("AIOS_DSH_ROOT")?,
                    ],
                    timeout: Duration::from_secs(15),
                    env: vec![],
                },
                channel.clone(),
            )?;
            dsh::register_plugin(
                &mut b,
                dsh::DshPlugin {
                    component: name,
                    module: "@deepseek-ai/dsh-tool-fs".into(),
                    config: json!({"read":true,"write":false,"readImage":false,"edit":false,"applyPatch":false}),
                    dependencies: [
                        "@deepseek-ai/dsh-fs-local",
                        "@deepseek-ai/dsh-working-directory",
                    ]
                    .into_iter()
                    .map(|module| dsh::DshDependency {
                        module: module.into(),
                        config: json!({}),
                    })
                    .collect(),
                    capabilities: [Capability::Tool].into(),
                    delegate_external_tools: Default::default(),
                    expose_tools: Some(["read".into()].into()),
                },
            )?;
            if auto || gateway.is_some() || plan.mode == "mount-on" {
                channel.declare_mounts(&mut b)?;
            }
            base.push(ComponentSelection::new("dsh-runtime"));
            name
        } else {
            assert_eq!(plan.workload, "native");
            const KEY: &str = "native-text-metrics";
            b.register(
                Manifest::new(KEY)
                    .provides_named::<ToolCatalog>(KEY, 0)
                    .provides_named::<Tool>(KEY, 0),
                |ctx| {
                    ctx.publish_named::<ToolCatalog>(KEY, Box::new(TextMetrics))?;
                    ctx.publish_named::<Tool>(KEY, Box::new(TextMetrics))
                },
            )?;
            KEY
        };
        // For the front pair, native services use the same policy in BOTH arms.
        // The sole difference is whether the outer async call holds a reservation.
        if auto || gateway.is_some() || mount_pair {
            let policy = ServiceSchedule::new(
                Concurrency::Limited(width),
                Replication::Singleton,
                N::MIN,
                width,
                QueueLimits::NONE,
            )?;
            for name in [
                "agent-entry",
                "agent-durable-ledger",
                "agent-context",
                "agent-tool-policy",
                "agent-tool-executor",
                "rust-loop",
                MODEL_HISTORY_COMPONENT,
                "agent-http-model",
            ] {
                b.declare_service_schedule(name, policy)?;
            }
            if plan.durable.is_none() {
                b.declare_service_schedule("agent-ledger", policy)?;
            }
            if !use_dsh {
                b.declare_service_schedule(id, policy)?;
            }
        }
        if let Some(on) = gateway {
            let mut manifest = Manifest::new("request-gateway")
                .provides::<Gateway>(0)
                .requires::<Entry>(0);
            if on {
                manifest = manifest.scheduled(ServiceSchedule::new(
                    Concurrency::Limited(width),
                    Replication::Singleton,
                    N::MIN,
                    width,
                    queue,
                )?);
            }
            b.register(manifest, |ctx| ctx.publish::<Gateway>(Box::new(())))?;
            base.push(ComponentSelection::new("request-gateway"));
        }
        let k = b.build();
        AgentLayout {
            driver: Binding {
                component: "rust-loop",
                address: "rust",
            },
            tools: &[Binding {
                component: id,
                address: id,
            }],
            base: &base,
            hooks: &[],
            context_engine: None,
        }
        .apply(&k, SCOPE, None)?;
        assert_eq!(k.scope_limits(SCOPE).unwrap().background_tasks, width);
        assert_eq!(k.blocking_load().is_some(), pool);
        assert_eq!(
            k.service::<Entry>(SCOPE).unwrap().load()?.is_some(),
            auto || gateway.is_some() || mount_pair
        );
        if mount_pair {
            assert_eq!(
                k.service_named::<Tool>(SCOPE, id)
                    .unwrap()
                    .load()?
                    .is_some(),
                plan.mode == "mount-on"
            );
        }
        if let Some(guarded) = gateway {
            assert_eq!(
                k.service::<Gateway>(SCOPE).unwrap().load()?.is_some(),
                guarded
            );
        }
        Ok((k, id))
    }
}

fn nanos(clock: libc::clockid_t) -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: synchronous POSIX call writes to one live timespec.
    assert_eq!(unsafe { libc::clock_gettime(clock, &mut t) }, 0);
    (t.tv_sec as u64) * 1_000_000_000 + t.tv_nsec as u64
}
fn us() -> u64 {
    nanos(libc::CLOCK_MONOTONIC) / 1000
}
fn cpu() -> u64 {
    nanos(libc::CLOCK_PROCESS_CPUTIME_ID) / 1000
}
fn stat() -> Value {
    let s = fs::read_to_string("/proc/self/status").unwrap();
    let get = |k: &str| -> u64 {
        s.lines()
            .find_map(|l| l.strip_prefix(k))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    json!({"rss":get("VmRSS:"),"hwm":get("VmHWM:"),"threads":get("Threads:"),"anon":get("RssAnon:")})
}
fn counters(l: Option<Load>) -> Value {
    l.map_or(Value::Null,|s|json!({"max_active":s.peak_running,"max_queue":s.peak_queued,"queued_bytes":s.peak_queued_bytes,
        "running":s.running,"queued":s.queued,"admitted":s.admitted,"rejected":s.rejected,"cancelled":s.cancelled,"expired":s.expired}))
}
fn loads(k: &Kernel, id: &'static str) -> Value {
    let s = k.scope_usage(SCOPE).unwrap();
    json!({"managed":s.managed_tasks,"waiting":s.queued_tasks,"calls":s.in_flight_calls,
        "pool":counters(k.blocking_load()),"entry":counters(k.service::<Entry>(SCOPE).unwrap().load().unwrap()),
        "model":counters(k.service::<Model>(SCOPE).unwrap().load().unwrap()),
        "tool":counters(k.service_named::<Tool>(SCOPE,id).unwrap().load().unwrap()),
        "gateway":counters(k.service::<Gateway>(SCOPE).and_then(|h|h.load().unwrap()))})
}

enum Client<'a, 'view> {
    Host(&'a ServiceHandle<Entry>),
    Plugin(&'a CallContext<'view>),
}
impl Client<'_, '_> {
    fn submit(&self, id: usize, text: String) -> Result<Ticket, String> {
        let session = format!("s-{id}");
        let key = format!("key-{id}");
        let receipt = match self {
            Self::Host(h) => h.call(|e, ctx| e.submit(ctx, &session, key, text)),
            Self::Plugin(ctx) => {
                ctx.with_dependency::<Entry, _>(|e, v| e.submit(v, &session, key, text))
            }
        }
        .map_err(|e| format!("submit:{e}"))?
        .map_err(|e| format!("ticket:{e}"))?;
        if receipt.session != session || receipt.epoch != 0 {
            return Err("ticket mismatch".into());
        }
        Ok(receipt)
    }
    fn follow(&self, t: &Ticket) -> Result<TurnStatus, String> {
        match self {
            Self::Host(h) => h.call(|e, ctx| e.follow(ctx, t)),
            Self::Plugin(ctx) => ctx.with_dependency::<Entry, _>(|e, v| e.follow(v, t)),
        }
        .map_err(|e| format!("follow:{e}"))?
        .map_err(|e| format!("status:{e}"))
    }
}
#[derive(Serialize, Default)]
struct Row {
    id: usize,
    start: u64,
    issued: u64,
    entered: u64,
    submitted: u64,
    end: u64,
    turn: Option<u64>,
    polls: u64,
    status: String,
    detail: String,
}
impl Row {
    async fn execute(mut self, client: Client<'_, '_>, input: String) -> Self {
        self.entered = us();
        let ticket = match client.submit(self.id, input) {
            Ok(t) => t,
            Err(e) => {
                self.status = "refused".into();
                self.detail = e;
                self.end = us();
                return self;
            }
        };
        self.turn = Some(ticket.turn);
        self.submitted = us();
        loop {
            self.polls += 1;
            let outcome = client.follow(&ticket);
            self.end = us();
            match outcome {
                Ok(TurnStatus::Pending) => {
                    assert!(self.end - self.start < 180_000_000, "liveness timeout");
                    tokio::time::sleep(Duration::from_millis(READ_INTERVAL_MS)).await;
                }
                Ok(TurnStatus::Completed(v)) => {
                    self.status = "ok".into();
                    self.detail = v;
                    break;
                }
                Ok(TurnStatus::Failed(e)) => {
                    self.status = "failed".into();
                    self.detail = e;
                    break;
                }
                other => {
                    self.status = "error".into();
                    self.detail = format!("{other:?}");
                    break;
                }
            }
        }
        self
    }
}

async fn wave(k: Arc<Kernel>, tool: &'static str, w: Wave, offset: usize) -> Value {
    tokio::time::sleep(Duration::from_millis(w.pause_ms)).await;
    // An attached DSH worker has one live managed health monitor throughout
    // the scope. Keep it in the quota and require its retirement at close.
    let resident = usize::from(tool == "files");
    let baseline = loads(&k, tool);
    assert_eq!(baseline["managed"], resident);
    assert_eq!(baseline["waiting"], 0);
    assert_eq!(baseline["calls"], 0);
    let persistent_workers = k.blocking_load().map_or(0, |l| l.running);
    assert!(persistent_workers <= resident);
    let n = w.inputs.len();
    let ready = Arc::new(Barrier::new(n + 1));
    let (tx, rx) = watch::channel(0u64);
    let mut jobs = Vec::with_capacity(n);
    let gateway = k.service::<Gateway>(SCOPE).map(Arc::new);
    let entry = Arc::new(k.service::<Entry>(SCOPE).unwrap());
    for (i, text) in w.inputs.into_iter().enumerate() {
        let mut start = rx.clone();
        let ready = ready.clone();
        let h = entry.clone();
        let gw = gateway.clone();
        jobs.push(tokio::spawn(async move {
            let id = offset + i;
            ready.wait().await;
            start.changed().await.unwrap();
            let t0 = *start.borrow() + w.step_us * (i as u64);
            let now = us();
            if now < t0 {
                tokio::time::sleep(Duration::from_micros(t0 - now)).await;
            }
            let issued = us();
            let item = Row {
                id,
                start: t0,
                issued,
                ..Default::default()
            };
            if let Some(gateway) = gw {
                let options = CallOptions::default().with_payload_bytes(text.len());
                let mut result = gateway
                    .call_async_with(options, move |_, ctx| {
                        Box::pin(async move { item.execute(Client::Plugin(&ctx), text).await })
                    })
                    .await
                    .unwrap_or_else(|e| Row {
                        id,
                        start: t0,
                        issued,
                        status: "gateway".into(),
                        detail: e.to_string(),
                        ..Default::default()
                    });
                result.end = us();
                result
            } else {
                item.execute(Client::Host(&h), text).await
            }
        }));
    }
    ready.wait().await;
    let armed = stat();
    let active = Arc::new(AtomicBool::new(true));
    let signal = active.clone();
    let watch = k.clone();
    let monitor = tokio::spawn(async move {
        let mut peak = [0; 3];
        while signal.load(Ordering::Acquire) {
            let s = watch.scope_usage(SCOPE).unwrap();
            for (dst, value) in
                peak.iter_mut()
                    .zip([s.managed_tasks, s.queued_tasks, s.in_flight_calls])
            {
                *dst = (*dst).max(value);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        peak
    });
    let start_cpu = cpu();
    let t0 = us();
    tx.send_replace(t0);
    let mut rows = Vec::with_capacity(n);
    for task in jobs {
        rows.push(task.await.unwrap());
    }
    let cpu_us = cpu() - start_cpu;
    active.store(false, Ordering::Release);
    let peak = monitor.await.unwrap();
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let s = k.scope_usage(SCOPE).unwrap();
        if s.managed_tasks == resident
            && s.queued_tasks == 0
            && s.in_flight_calls == 0
            && k.blocking_load()
                .is_none_or(|l| l.running == persistent_workers && l.queued == 0)
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "task did not drain: {}",
            loads(&k, tool)
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let drained = us();
    let after = stat();
    let loads = loads(&k, tool);
    json!({"name":w.name,"n":n,"start":t0,"cpu_us":cpu_us,"drained":drained,
        "baseline":baseline,"armed":armed,"after":after,"peak":peak,"load":loads,"rows":rows})
}

fn main() -> aios_agent::Result<()> {
    let f = std::env::args().nth(1).unwrap();
    let plan: Plan = serde_json::from_reader(fs::File::open(f)?)?;
    let (kernel, id) = stock::build(&plan)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_time()
        .build()?;
    let k = Arc::new(kernel);
    let idle = stat();
    let mut results = Vec::new();
    let mut offset = 0;
    for w in plan.waves {
        let count = w.inputs.len();
        results.push(runtime.block_on(wave(k.clone(), id, w, offset)));
        offset += count;
    }
    let last = stat();
    k.close_scope(SCOPE);
    let retired = k.collect_retired(Duration::from_secs(8));
    assert_eq!(retired.pending, 0);
    assert!(retired.cleaned.iter().all(|x| x.failures.is_empty()));
    println!(
        "{}",
        json!({"pid":std::process::id(),"mode":plan.mode,"workload":plan.workload,
        "idle":idle,"last":last,"waves":results,"retired_pending":retired.pending})
    );
    Ok(())
}
