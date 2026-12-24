//! Loopback benchmark using the repository's own HTTP provider, Rust loop and
//! text tool. The io modes also use the load generator's existing Tokio
//! runtime for turn execution. No external gateway or remote model.
#![forbid(unsafe_code)]
use aios_agent::{Entry, TurnStatus};
use aios_kernel::Kernel;
use serde_json::{Value, json};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
#[cfg(feature = "async-http")]
mod ecosystem;
mod mechanisms;
#[cfg(feature = "scheduled")]
mod scale;
mod trace;

#[allow(dead_code)]
mod stock {
    // TextMetrics is private to the CLI. Include the same code in both builds.
    include!("../../../agent/examples/cli/agent.rs");

    pub fn assemble(
        endpoint: &str,
        mode: &str,
        dir: Option<&str>,
        stats: Option<Arc<super::trace::Stats>>,
        mixed: bool,
    ) -> Result<Kernel> {
        #[cfg(feature = "async-http")]
        let mut builder = if matches!(mode, "sync4" | "sync64" | "io4" | "io64") {
            KernelBuilder::with_service_channels()
        } else {
            KernelBuilder::new()
        };
        #[cfg(not(feature = "async-http"))]
        let mut builder = KernelBuilder::new();
        super::configure(
            &mut builder,
            mode.trim_end_matches('4'),
            if mode.ends_with('4') { 4 } else { 64 },
        );
        register_native(&mut builder)?;
        let (model_id, tool_id) = if let Some(stats) = stats {
            super::trace::register(&mut builder, stats)?;
            (super::trace::MODEL, super::trace::TOOL)
        } else {
            let model =
                ChatModel::new(endpoint, "fixture".into(), None)?.with_binding("agent-http-model");
            builder.register(
                Manifest::new("agent-http-model").provides::<Model>(0),
                move |ctx| ctx.publish::<Model>(Box::new(model.clone())),
            )?;
            const KEY: &str = "native-text-metrics";
            builder.register(
                Manifest::new(KEY)
                    .provides_named::<ToolCatalog>(KEY, 0)
                    .provides_named::<Tool>(KEY, 0),
                |ctx| {
                    ctx.publish_named::<ToolCatalog>(KEY, Box::new(TextMetrics))?;
                    ctx.publish_named::<Tool>(KEY, Box::new(TextMetrics))
                },
            )?;
            ("agent-http-model", KEY)
        };
        #[cfg(feature = "async-http")]
        let window = if mixed {
            super::ecosystem::register(&mut builder)?
        } else {
            64
        };
        #[cfg(not(feature = "async-http"))]
        assert!(!mixed);
        #[cfg(feature = "async-http")]
        if matches!(mode, "sync4" | "sync64" | "io4" | "io64") {
            let width = aios_kernel::ScopeLimits::default().background_tasks;
            let native = aios_kernel::ServiceSchedule::new(
                aios_kernel::Concurrency::Limited(width),
                aios_kernel::Replication::Singleton,
                std::num::NonZeroUsize::MIN,
                width,
                aios_kernel::QueueLimits::NONE,
            )?;
            for name in [
                "agent-entry",
                "agent-ledger",
                "agent-durable-ledger",
                "agent-context",
                "agent-tool-policy",
                "agent-tool-executor",
                "rust-loop",
                model_id,
                tool_id,
            ] {
                builder.declare_service_schedule(name, native)?;
            }
            let workers: usize = if mode == "sync64" { window } else { 4 };
            let mut limits = aios_kernel::BlockingLimits::new(
                workers.try_into()?,
                aios_kernel::QueueLimits::new(4096, 32 * 1024 * 1024)?,
            );
            if mode.starts_with("io") {
                let handle = tokio::runtime::Handle::current();
                builder.async_task_executor(move |f| {
                    drop(handle.spawn(f));
                });
                let count: usize = if mode == "io4" { 4 } else { window };
                limits = limits.with_async_concurrency(count.try_into()?);
            }
            builder.blocking_pool(limits);
        }
        let k = builder.build();
        let ledger = match dir {
            None => ComponentSelection::new("agent-ledger"),
            Some(path) => {
                ComponentSelection::configured("agent-durable-ledger", PathBuf::from(path))
            }
        };
        let base = [
            ledger,
            ComponentSelection::new("agent-context"),
            ComponentSelection::new(model_id),
        ];
        let tools = [Binding {
            component: tool_id,
            address: tool_id,
        }];
        #[cfg(feature = "async-http")]
        let (base, tools, hooks) = {
            let mut base = base.to_vec();
            let mut tools = tools.to_vec();
            let mut hooks = Vec::new();
            if mixed {
                base.push(ComponentSelection::new(super::ecosystem::RUNTIME));
                tools.push(super::ecosystem::READ);
                hooks.extend(super::ecosystem::HOOKS);
            }
            (base, tools, hooks)
        };
        #[cfg(not(feature = "async-http"))]
        let hooks = [];
        let driver = Binding {
            component: "rust-loop",
            address: "rust",
        };
        #[cfg(feature = "async-http")]
        let driver = if mixed {
            super::ecosystem::driver()
        } else {
            driver
        };
        AgentLayout {
            driver,
            base: &base,
            tools: &tools,
            hooks: &hooks,
            context_engine: None,
        }
        .apply(&k, "qa", None)?;
        assert_eq!(k.scope_limits("qa").unwrap().background_tasks.get(), 64);
        Ok(k)
    }
}

fn configure(builder: &mut aios_kernel::KernelBuilder, mode: &str, workers: usize) {
    if matches!(mode, "pool" | "notify") {
        #[cfg(feature = "scheduled")]
        builder.blocking_pool(aios_kernel::BlockingLimits::new(
            workers.try_into().unwrap(),
            aios_kernel::QueueLimits::new(4096, 32 * 1024 * 1024).unwrap(),
        ));
        #[cfg(not(feature = "scheduled"))]
        panic!("build with --features scheduled");
    }
    let _ = (builder, workers);
}

fn load(k: &Kernel) -> Value {
    #[cfg(feature = "scheduled")]
    if let Some(paths) = k.execution_load() {
        let s = paths.total;
        return json!({"peak_async":paths.peak_async, "peak_blocking":paths.peak_blocking, "active":s.running,"pending":s.queued,"max_running":s.peak_running,
            "max_waiting":s.peak_queued,"max_bytes":s.peak_queued_bytes,"admitted":s.admitted,
            "refused":s.rejected,"expired":s.expired,"cancelled":s.cancelled});
    }
    let _ = k;
    Value::Null
}

// Read admission counters outside the timed path. The real tool and its
// catalog share a provider. The dispatcher counts tool executions only.
#[cfg(feature = "async-http")]
fn channels(k: &Kernel) -> [(&'static str, aios_kernel::Load); 3] {
    use aios_agent::{Model, Tool, ToolExecutor};
    [
        (
            "model",
            k.service::<Model>("qa").unwrap().load().unwrap().unwrap(),
        ),
        (
            "executor",
            k.service::<ToolExecutor>("qa")
                .unwrap()
                .load()
                .unwrap()
                .unwrap(),
        ),
        (
            "plugin",
            k.service_named::<Tool>("qa", "native-text-metrics")
                .unwrap()
                .load()
                .unwrap()
                .unwrap(),
        ),
    ]
}

fn stat() -> Value {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let value = |field: &str| -> u64 {
        status
            .lines()
            .find_map(|l| l.strip_prefix(field))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    json!({"rss":value("VmRSS:"),"hwm":value("VmHWM:"),"threads":value("Threads:")})
}

async fn agent(args: &[String], mixed: bool) -> aios_agent::Result<Value> {
    let mode = args[0].as_str();
    // A watchdog for the experiment only. Full-file snapshots in the old
    // durable ledger can require several minutes per burst.
    let watchdog = Duration::from_secs(if args.get(3).is_some() { 1200 } else { 180 });
    let prompts: Vec<String> = serde_json::from_slice(&std::fs::read(&args[2])?)?;
    let n = prompts.len();
    let stats = args[1]
        .strip_prefix("trace:")
        .map(|path| trace::Stats::build(path, n))
        .transpose()?;
    let interval = Duration::from_millis(if stats.is_some() { 1 } else { 20 });
    let k = Arc::new(stock::assemble(
        &args[1],
        mode,
        args.get(3).map(String::as_str),
        stats.clone(),
        mixed,
    )?);
    let monitors = k.scope_usage("qa").unwrap().managed_tasks;
    let idle = stat();
    #[cfg(feature = "async-http")]
    let initial = (stats.is_none() && matches!(mode, "sync4" | "sync64" | "io4" | "io64"))
        .then(|| channels(&k));
    #[cfg(feature = "async-http")]
    let mounted = mixed.then(|| ecosystem::channels(&k));
    let limit = mode
        .starts_with("window")
        .then(|| Arc::new(Semaphore::new(if mode.ends_with('4') { 4 } else { 64 })));
    #[cfg(feature = "scheduled")]
    let notified =
        mode.starts_with("notify") || matches!(mode, "sync4" | "sync64" | "io4" | "io64");
    let mut tasks = Vec::with_capacity(n);
    let (go, wait) = watch::channel(false);
    let ready = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(OnceLock::<Instant>::new());
    for (i, input) in prompts.into_iter().enumerate() {
        let k = k.clone();
        let mut wait = wait.clone();
        let limit = limit.clone();
        let ready = ready.clone();
        let start = start.clone();
        tasks.push(tokio::spawn(async move {
            let session = format!("user-{i}");
            let key = format!("req-{i}");
            ready.fetch_add(1, Ordering::Release);
            wait.changed().await.unwrap();
            let at = || start.get().unwrap().elapsed().as_micros() as u64;
            let observed = at();
            let _slot = match &limit {
                None => None,
                Some(sem) => Some(sem.acquire().await.unwrap()),
            };
            let issued = at();
            let entry = k.service::<Entry>("qa").unwrap();
            #[cfg(feature = "scheduled")]
            let (ticket, signal) = if notified {
                entry
                    .call(|e, ctx| e.submit_notified(ctx, &session, key, input))
                    .unwrap()
                    .unwrap()
            } else {
                (
                    entry
                        .call(|e, ctx| e.submit(ctx, &session, key, input))
                        .unwrap()
                        .unwrap(),
                    None,
                )
            };
            #[cfg(not(feature = "scheduled"))]
            let ticket = entry
                .call(|e, ctx| e.submit(ctx, &session, key, input))
                .unwrap()
                .unwrap();
            let submitted = at();
            #[cfg(feature = "scheduled")]
            if let Some(signal) = signal {
                signal.await;
            }
            assert_eq!(ticket.session, session);
            let mut polls = 0;
            let (status, detail) = loop {
                assert!(start.get().unwrap().elapsed() < watchdog);
                polls += 1;
                let status = entry
                    .call(|e, ctx| e.follow(ctx, &ticket))
                    .unwrap()
                    .unwrap();
                match status {
                    TurnStatus::Pending => tokio::time::sleep(interval).await,
                    TurnStatus::Completed(v) => break ("ok", v),
                    TurnStatus::Failed(v) => break ("failed", v),
                    other => break ("other", format!("{other:?}")),
                }
            };
            let end = at();
            #[cfg(feature = "scheduled")]
            if notified {
                assert_eq!(polls, 1);
            }
            json!({"id":i,"observed":observed,"issued":issued,"submitted":submitted,"end":end,
                "status":status,"detail":detail,"polls":polls,"turn":ticket.turn})
        }));
    }
    while ready.load(Ordering::Acquire) != n {
        tokio::task::yield_now().await;
    }
    let armed = stat();
    start.set(Instant::now()).unwrap();
    go.send(true).unwrap();
    let mut samples = Vec::with_capacity(n);
    for t in tasks {
        samples.push(t.await?);
    }
    let end_us = samples
        .iter()
        .map(|v| v["end"].as_u64().unwrap())
        .max()
        .unwrap();
    while k.scope_usage("qa").unwrap().managed_tasks != monitors
        || load(&k)["pending"].as_u64().unwrap_or(0) != 0
        || load(&k)["active"].as_u64().unwrap_or(0) != 0
    {
        assert!(start.get().unwrap().elapsed() < watchdog);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let trace_stats = stats.map(|s| s.verify(&samples));
    let stats = load(&k);
    #[cfg(feature = "async-http")]
    let stats = if let Some(initial) = initial {
        let mut stats = stats;
        let plugins = mounted
            .into_iter()
            .flat_map(|old| old.into_iter().zip(ecosystem::channels(&k)));
        for ((key, before), (_, after)) in initial.into_iter().zip(channels(&k)).chain(plugins) {
            assert_eq!((after.running, after.queued, after.queued_bytes), (0, 0, 0));
            // The high-width synchronous stress case can hit a serial or
            // narrower plugin. Report refusals without losing the other
            // requests; check all other workloads strictly.
            if !mixed || mode != "sync64" {
                assert_eq!(after.rejected, before.rejected);
            }
            stats[key] = json!({"calls":after.admitted - before.admitted, "peak":after.peak_running,
                    "rejected":after.rejected - before.rejected});
        }
        stats
    } else {
        stats
    };
    let after = stat();
    // After capturing burst counters, submit a new turn to the *same*
    // assembly to check that overload did not poison session or IPC state.
    #[cfg(feature = "async-http")]
    let recovery = if mixed && n > 4096 {
        let entry = k
            .service::<Entry>("qa")
            .ok_or("lost Agent entry on overload")?;
        let text =
            std::fs::read_to_string(std::path::Path::new(&args[2]).with_extension("recovery"))?;
        let (ticket, done) = entry.call(|e, ctx| {
            e.submit_notified(ctx, "recovery-session", "recovery-key".to_owned(), text)
        })??;
        if let Some(done) = done {
            done.await;
        }
        let TurnStatus::Completed(value) = entry.call(|e, ctx| e.follow(ctx, &ticket))?? else {
            return Err("worker did not recover from overload".into());
        };
        Some(value)
    } else {
        None
    };
    #[cfg(not(feature = "async-http"))]
    let recovery: Option<String> = None;
    k.close_scope("qa");
    let report = k
        .collect_scope_retired("qa", Duration::from_secs(10))
        .unwrap();
    assert_eq!(report.pending, 0);
    assert!(
        report
            .cleaned
            .iter()
            .all(|r| r.task_failures.is_empty() && r.failures.is_empty())
    );
    let io = if args.get(3).is_some() {
        // Observe writes before printing results. Linux counts all write-like
        // syscalls including loopback connections, not only ledger traffic.
        let raw = std::fs::read_to_string("/proc/self/io")?;
        let value = |key: &str| {
            raw.lines()
                .find_map(|l| l.strip_prefix(key))?
                .trim()
                .parse::<u64>()
                .ok()
        };
        Some(json!({"wchar":value("wchar:"),"syscw":value("syscw:")}))
    } else {
        None
    };
    Ok(
        json!({"n":n,"idle":idle,"armed":armed,"end_us":end_us,"load":stats,"samples":samples,"after":after,
            "io":io,"trace_stats":trace_stats,"poll_ms":interval.as_millis() as u64,
            "recovery":recovery}),
    )
}

fn main() -> aios_agent::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = match args[0].as_str() {
        "agent" => rt.block_on(agent(&args[1..], false))?,
        #[cfg(feature = "async-http")]
        "ecosystem" => rt.block_on(agent(&args[1..], true))?,
        "jobs" | "fair" => rt.block_on(mechanisms::run(&args)),
        "dispatch" => mechanisms::dispatch(&args),
        #[cfg(feature = "scheduled")]
        "scale" => rt.block_on(scale::run(&args)),
        _ => panic!("unknown workload"),
    };
    println!("{result}");
    Ok(())
}
