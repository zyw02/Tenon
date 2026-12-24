//! Apply the existing service budget *before* accepting a new Agent request.
//! The host owns the policy. The session ledger and Agent Loop are unchanged.
#![forbid(unsafe_code)]
use aios_agent::{Entry, TurnStatus};
use aios_kernel::{
    CallContext, CallOptions, ComponentBatch, Concurrency, Kernel, Manifest, QueueLimits,
    Replication, Service, ServiceId, ServiceSchedule, Target,
};
use serde_json::{Value, json};
use std::{num::NonZeroUsize, sync::Arc, time::Instant};
use tokio::sync::{Barrier, watch};

#[allow(dead_code)]
mod stock {
    include!("../../../../agent/examples/cli/agent.rs");

    pub fn start(url: &str, path: &str) -> Result<(Arc<Kernel>, impl Drop)> {
        let cfg = json!({
            "version": 1, "agent": "qa", "state": path,
            "model":{"endpoint":url,"name":"fixture"},
            "initial_profile":"native",
            "profiles":{"native":{"driver":"rust","tools":["native-text-metrics"]}},
            "blocking_pool":{"workers":64,"queue_capacity":4096,"queue_bytes":32 << 20}
        });
        let agent = Agent::start(serde_json::from_value(cfg)?)?;
        Ok((agent.kernel.clone(), agent))
    }
}

struct Ingress;
impl Service for Ingress {
    const ID: ServiceId = ServiceId {
        name: "example.ingress",
        major: 1,
    };
    type Api = Submit;
}
struct Submit;

impl Submit {
    // Hold the service slot through completion. Requests still in the
    // ingress queue have no ticket and have made no change to the ledger.
    async fn run(&self, ctx: CallContext<'_>, id: usize, input: String, t0: Instant) -> Value {
        let session = format!("user-{id}");
        let issued = t0.elapsed().as_micros() as u64;
        let (ticket, receipt) = ctx
            .with_dependency::<Entry, _>(|entry, child| {
                entry.submit_notified(child, &session, format!("req-{id}"), input)
            })
            .unwrap()
            .unwrap();
        let submitted = t0.elapsed().as_micros() as u64;
        receipt.expect("unique request accepted").await;
        assert_eq!(ticket.session, session);
        let status = ctx
            .with_dependency::<Entry, _>(|entry, child| entry.follow(child, &ticket))
            .unwrap()
            .unwrap();
        let TurnStatus::Completed(detail) = status else {
            panic!("{status:?}")
        };
        json!({"id":id,"turn":ticket.turn,"status":"ok","detail":detail,"polls":1,
               "issued":issued,"submitted":submitted,"end":t0.elapsed().as_micros() as u64})
    }
}

fn install(kernel: &Kernel, width: Option<NonZeroUsize>) {
    let manifest = Manifest::new("ingress")
        .provides::<Ingress>(0)
        .requires::<Entry>(0);
    let manifest = if let Some(limit) = width {
        let policy = ServiceSchedule::new(
            Concurrency::Limited(limit),
            Replication::Singleton,
            NonZeroUsize::MIN,
            limit,
            QueueLimits::new(4096, 32 << 20).unwrap(),
        )
        .unwrap();
        manifest.scheduled(policy)
    } else {
        manifest
    };
    let mut batch = ComponentBatch::new();
    batch
        .register(manifest, |ctx| ctx.publish::<Ingress>(Box::new(Submit)))
        .unwrap();
    kernel.register_components(batch).unwrap();
    let parent = kernel.registry("qa").unwrap();
    kernel
        .set_target("front", Target::from_ids(&["ingress"]).inherit(&parent))
        .unwrap();
}

fn field(name: &str) -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|s| s.strip_prefix(name))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

async fn run() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert_eq!(args[0], "agent");
    assert!(args[2].starts_with("http://127.0.0.1:"));
    let cap: usize = args[1].parse().unwrap();
    assert!(cap <= 64);
    let prompts: Vec<String> = serde_json::from_slice(&std::fs::read(&args[3]).unwrap()).unwrap();
    let n = prompts.len();
    let (kernel, _agent) = stock::start(&args[2], &args[4]).unwrap();
    assert_eq!(
        kernel.scope_limits("qa").unwrap().background_tasks.get(),
        64
    );
    install(&kernel, NonZeroUsize::new(cap));
    let handle = Arc::new(kernel.service::<Ingress>("front").unwrap());
    let idle = json!({"rss":field("VmRSS:"),"threads":field("Threads:")});
    let barrier = Arc::new(Barrier::new(n + 1));
    let (start, go) = watch::channel(None::<Instant>);
    let mut jobs = Vec::with_capacity(n);
    for (id, input) in prompts.into_iter().enumerate() {
        let (mut go, barrier, client) = (go.clone(), barrier.clone(), handle.clone());
        jobs.push(tokio::spawn(async move {
            barrier.wait().await;
            go.changed().await.unwrap();
            let t0 = go.borrow().unwrap();
            let observed = t0.elapsed().as_micros() as u64;
            let opt = CallOptions::default().with_payload_bytes(input.len());
            let mut reply = client
                .call_async_with(opt, move |api, ctx| Box::pin(api.run(ctx, id, input, t0)))
                .await
                .unwrap();
            reply["observed"] = json!(observed);
            reply
        }));
    }
    barrier.wait().await;
    let armed = json!({"rss":field("VmRSS:")});
    start.send(Some(Instant::now())).unwrap();
    let mut samples = Vec::new();
    for job in jobs {
        samples.push(job.await.unwrap());
    }
    let end = samples
        .iter()
        .map(|v| v["end"].as_u64().unwrap())
        .max()
        .unwrap();
    let front = handle.load().unwrap();
    assert_eq!(front.is_some(), cap > 0);
    if let Some(load) = front {
        assert_eq!(load.admitted, n as u64);
        assert!(load.peak_running <= cap);
        assert_eq!(load.queued + load.running + load.queued_bytes, 0);
    }
    let pool = kernel.blocking_load().unwrap();
    assert_eq!(pool.admitted, n as u64);
    assert_eq!(pool.queued + pool.running + pool.queued_bytes, 0);
    if cap > 0 {
        assert!(pool.peak_running <= cap);
    }
    let after = json!({"hwm":field("VmHWM:")});
    kernel.close_scope("front");
    assert_eq!(
        kernel
            .collect_scope_retired("front", std::time::Duration::from_secs(5))
            .unwrap()
            .pending,
        0
    );
    // Include all write-like syscalls (including loopback traffic), before
    // printing results, as in the primary Agent benchmark.
    let io = std::fs::read_to_string("/proc/self/io").unwrap();
    let value = |key: &str| {
        io.lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap()
    };
    println!(
        "{}",
        json!({
            "n":n,"idle":idle,"armed":armed,"after":after,"end_us":end,"samples":samples,"poll_ms":0,
            "io":{"wchar":value("wchar:"),"syscw":value("syscw:")},
            "front_limit":cap,"front_queued":front.map(|l|l.peak_queued).unwrap_or(0),
            "load":{"active":pool.running,"pending":pool.queued,"admitted":pool.admitted,
                    "refused":pool.rejected,"max_waiting":pool.peak_queued,"max_running":pool.peak_running,
                    "max_bytes":pool.peak_queued_bytes}
        })
    );
}

fn main() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(run());
}
