//! Two independently registered plugins consume one SDK service. Only the
//! overload test uses a gate. Cache and file workloads run to completion
//! without sleeps, yields, manually polling the queue, or synthetic delays.
#![forbid(unsafe_code)]
mod sustain;
use plugin_sdk::{
    host::{self, CallOptions, ChannelLimits, QueueLimits, Target},
    prelude::*,
};
use serde_json::json;
use std::{
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Semaphore, watch},
    task::JoinSet,
};

const DOCS: usize = 256;
const WINDOW: usize = 8;
const WORKERS: usize = 4;
const BLOCKING: usize = 2;

fn n(v: usize) -> NonZeroUsize {
    NonZeroUsize::new(v).unwrap()
}
fn document(id: usize) -> String {
    let mut s = format!("# Article {id}\n");
    for p in 0..32 {
        s.push_str(&format!(
            "Section {p}, reference {}, tag {}.\n",
            (id + p) % DOCS,
            (3 * id + p) % 17
        ));
    }
    s
}

struct Dataset {
    docs: Vec<String>,
    files: Option<PathBuf>,
}
impl Dataset {
    fn new(files: bool) -> Self {
        let docs: Vec<_> = (0..DOCS).map(document).collect();
        let files = files.then(|| {
            let base = std::env::temp_dir().join(format!("aios-service-{}", std::process::id()));
            std::fs::create_dir(&base).unwrap();
            for (id, doc) in docs.iter().enumerate() {
                std::fs::write(base.join(id.to_string()), doc).unwrap();
            }
            base
        });
        Self { docs, files }
    }
}
impl Drop for Dataset {
    fn drop(&mut self) {
        if let Some(dir) = &self.files {
            for id in 0..DOCS {
                std::fs::remove_file(dir.join(id.to_string())).unwrap();
            }
            std::fs::remove_dir(dir).unwrap();
        }
    }
}

#[service(key = "documents", version = "1.0", accessor = "documents")]
pub trait Documents {
    async fn read(&self, id: usize) -> Result<(usize, String)>;
}
#[repr(align(64))]
struct Count(AtomicUsize);
struct Store {
    data: Arc<Dataset>,
    gate: Option<Arc<Semaphore>>,
    counts: Arc<Vec<Count>>,
    slot: usize,
}
impl Documents for Store {
    async fn read(&self, id: usize) -> Result<(usize, String)> {
        self.counts[self.slot].0.fetch_add(1, Relaxed);
        if let Some(gate) = &self.gate {
            gate.acquire().await?.forget();
        }
        let article = match &self.data.files {
            Some(path) => tokio::fs::read_to_string(path.join(id.to_string())).await?,
            None => self.data.docs[id].clone(),
        };
        Ok((self.slot, article))
    }
}

#[service(key = "query", version = "1.0", accessor = "query")]
pub trait Query {
    async fn run(&self, ctx: &Ctx<'_, Call>, id: usize) -> Result<Vec<(usize, String)>>;
}
struct Reader {
    titles: bool,
    reads: usize,
}
fn key(id: usize, step: usize) -> usize {
    (id * 31 + step * 13) % DOCS
}
impl Query for Reader {
    async fn run(&self, ctx: &Ctx<'_, Call>, id: usize) -> Result<Vec<(usize, String)>> {
        let mut out = Vec::with_capacity(self.reads);
        for i in 0..self.reads {
            let (slot, body) = ctx.documents().read(key(id, i)).await?;
            let part = if self.titles {
                body.lines().next().unwrap().to_owned()
            } else {
                let pattern = format!("tag {}.", id % 17);
                body.lines()
                    .find(|line| line.ends_with(&pattern))
                    .unwrap()
                    .to_owned()
            };
            out.push((slot, part));
        }
        Ok(out)
    }
}

fn expected(id: usize, step: usize, titles: bool) -> String {
    let article = key(id, step);
    if titles {
        format!("# Article {article}")
    } else {
        let tag = id % 17;
        let line = (tag + 17 - (article * 3) % 17) % 17;
        format!(
            "Section {line}, reference {}, tag {tag}.",
            (article + line) % DOCS
        )
    }
}

fn rss(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}
fn cpu_ns() -> u64 {
    // Linux scheduler runtime per live thread. Runtime is kept alive across
    // both reads. No profiler sampling inside the call path.
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|t| {
            std::fs::read_to_string(t.path().join("schedstat"))
                .ok()?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
        .sum()
}
fn percentile(times: &[u128], p: usize) -> u128 {
    if times.is_empty() {
        return 0;
    }
    times[(times.len() * p).div_ceil(100) - 1]
}

async fn run(mode: &str, total: usize, replicas: usize, entry_queue: bool) -> Result<()> {
    let sustained = mode.starts_with("steady-");
    let mode = mode.strip_prefix("steady-").unwrap_or(mode);
    if sustained {
        assert!(entry_queue && !matches!(mode, "overload" | "skew"));
    }
    assert!(matches!(
        mode,
        "cache" | "file" | "keyed" | "overload" | "serial" | "skew"
    ));
    let overload = mode == "overload";
    let keyed = mode == "keyed";
    let files = mode == "file";
    let limit = if matches!(mode, "serial" | "skew") {
        1
    } else {
        WINDOW
    };
    let plugin = |id: usize| {
        if mode == "skew" {
            usize::from(id % 100 == 99)
        } else {
            id % 2
        }
    };
    assert!((1..=8192).contains(&total) && limit.is_multiple_of(replicas));
    assert!(!overload || total > limit + 64);
    let reads = if overload { 1 } else { 4 };
    let queue = if overload { 64 } else { 8192 };
    let replication = if keyed {
        Replication::Keyed
    } else if replicas == 1 {
        Replication::Singleton
    } else {
        Replication::Stateless
    };
    let mut b = host::builder();
    // This control measures the cost of immediate rejection; it blocks
    // the provider until the exact rejection count has been observed.
    if overload {
        b.service_backpressure(false);
    }
    let data = Arc::new(Dataset::new(files));
    let gate = overload.then(|| Arc::new(Semaphore::new(0)));
    let hits = Arc::new(
        (0..replicas)
            .map(|_| Count(AtomicUsize::new(0)))
            .collect::<Vec<_>>(),
    );
    let g = gate.clone();
    let counts = hits.clone();
    host::register(
        &mut b,
        Manifest::new("store")
            .provide::<DocumentsService>(0)
            .scheduling(Scheduling {
                concurrency: Concurrency::Limited(n(limit / replicas)),
                execution: Execution::Async,
                replication,
            }),
        move |ctx| {
            let (data, gate, counts) = (data.clone(), g.clone(), counts.clone());
            ctx.provide_factory::<DocumentsService>(None, move |slot| {
                Ok(Store {
                    data: data.clone(),
                    gate: gate.clone(),
                    counts: counts.clone(),
                    slot,
                }
                .into())
            })
        },
    )?;
    let mut limits = ChannelLimits::new(n(limit), QueueLimits::new(queue, queue * 128)?);
    if replicas > 1 {
        limits = limits.with_replicas(n(replicas), n(replicas))?;
    }
    b.service_channel("store", limits);
    let names = ["titles", "search"];
    for name in names {
        host::register(
            &mut b,
            Manifest::new(name)
                .inject::<DocumentsService>(0)
                .provide_named::<QueryService>(name, 0)
                .scheduling(Scheduling {
                    execution: Execution::Async,
                    concurrency: Concurrency::Unlimited,
                    ..Scheduling::default()
                }),
            move |ctx| {
                ctx.provide_named::<QueryService>(
                    name,
                    Reader {
                        titles: name == "titles",
                        reads,
                    },
                )
            },
        )?;
        let waiting = if entry_queue {
            QueueLimits::new(8192, 8192 * 128)?
        } else {
            QueueLimits::NONE
        };
        b.service_channel(name, ChannelLimits::new(n(8192), waiting));
    }
    let kernel = b.build();
    kernel.set_target("app", Target::from_ids(&["store", "titles", "search"]))?;
    let h = kernel.service::<DocumentsService>("app").unwrap();
    let entry =
        names.map(|name| Arc::new(kernel.service_named::<QueryService>("app", name).unwrap()));
    if sustained {
        return sustain::run(mode, total, &entry, &h, &hits, limit).await;
    }
    let mut jobs = JoinSet::new();
    let ready = Arc::new(Semaphore::new(0));
    let (signal, rx) = watch::channel(None::<Instant>);
    let mut keys = Vec::new();
    let idle_kib = rss("VmRSS:");
    for id in 0..total {
        let handle = entry[plugin(id)].clone();
        let mut opts = CallOptions::default();
        if keyed {
            keys.push(h.open_route()?);
            opts = opts.with_route(keys.last().unwrap());
        }
        let ready = ready.clone();
        let mut rx = rx.clone();
        jobs.spawn(async move {
            ready.add_permits(1);
            let start = rx.wait_for(Option::is_some).await.unwrap().unwrap();
            let result = QueryService::bind_with(&handle, opts).run(id).await;
            (id, start.elapsed().as_nanos(), result)
        });
    }
    ready.acquire_many(total as u32).await?.forget();
    let queued_kib = rss("VmRSS:");
    let cpu = cpu_ns();
    signal.send_replace(Some(Instant::now()));
    if let Some(g) = &gate {
        loop {
            let load = h.load()?.unwrap();
            if load.running + load.queued + load.rejected as usize == total {
                assert_eq!((load.running, load.queued), (limit, queue));
                break;
            }
            tokio::task::yield_now().await;
        }
        g.add_permits(total);
    }
    let mut rows = Vec::with_capacity(total);
    while let Some(row) = jobs.join_next().await {
        rows.push(row?);
    }
    let cpu = cpu_ns().saturating_sub(cpu);
    let peak_kib = rss("VmHWM:");
    let live_threads = std::fs::read_dir("/proc/self/task")?.count();
    let mut times = Vec::new();
    let mut by_plugin = [Vec::new(), Vec::new()];
    let mut rejected = 0;
    let mut slowest_rejection = 0u128;
    let mut seen = vec![false; total];
    for (id, elapsed, result) in rows {
        assert!(!std::mem::replace(&mut seen[id], true));
        let values = match result {
            Ok(values) => values,
            Err(e)
                if overload
                    && e.downcast_ref::<CallError>()
                        == Some(&CallError::Scheduling(ScheduleError::QueueFull)) =>
            {
                rejected += 1;
                slowest_rejection = slowest_rejection.max(elapsed);
                continue;
            }
            Err(e) => return Err(e),
        };
        assert_eq!(values.len(), reads);
        for (idx, (slot, value)) in values.iter().enumerate() {
            assert_eq!(value, &expected(id, idx, plugin(id) == 0));
            assert!(*slot < replicas);
            if keyed {
                assert_eq!(*slot, values[0].0);
            }
        }
        times.push(elapsed);
        by_plugin[plugin(id)].push(elapsed);
    }
    let load = h.load()?.unwrap();
    assert!(seen.into_iter().all(|v| v));
    assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
    assert_eq!(load.rejected as usize, rejected);
    assert_eq!(rejected, if overload { total - queue - limit } else { 0 });
    assert_eq!(load.admitted as usize, times.len() * reads);
    assert!(load.peak_running <= limit && load.peak_queued <= queue);
    assert_eq!(load.ready_replicas, replicas);
    for actor in &entry {
        let l = actor.load()?.unwrap();
        assert_eq!((l.running, l.queued, l.queued_bytes), (0, 0, 0));
    }
    let counts = hits.iter().map(|h| h.0.load(Relaxed)).collect::<Vec<_>>();
    assert_eq!(counts.iter().sum::<usize>(), load.admitted as usize);
    if overload {
        let out = QueryService::bind(&entry[0]).run(0).await?;
        assert_eq!(out[0].1, expected(0, 0, true));
        assert_eq!(h.load()?.unwrap().running, 0);
    }
    times.sort_unstable();
    for t in &mut by_plugin {
        t.sort_unstable();
    }
    println!(
        "{}",
        json!({
            "mode":mode,"entry_queue":entry_queue,"live_threads":live_threads,"replicas":replicas,"workers":WORKERS,"blocking_limit":BLOCKING,
            "tasks":total,"ok":times.len(),"queue_full":rejected,"reads":reads,"calls":load.admitted,
            "slots":limit,"queue":queue,"peak_running":load.peak_running,"peak_queued":load.peak_queued,
            "peak_queued_bytes":load.peak_queued_bytes,"hits":counts,
            "p50_ns":percentile(&times,50),"p95_ns":percentile(&times,95),
            "p99_ns":percentile(&times,99),"last_ns":times.last(),
            "titles_ok":by_plugin[0].len(),"search_ok":by_plugin[1].len(),
            "titles_p95_ns":percentile(&by_plugin[0],95),"search_p95_ns":percentile(&by_plugin[1],95),
            "idle_rss_kib":idle_kib,"waiting_rss_kib":queued_kib,"peak_rss_kib":peak_kib,"cpu_ns":cpu,
            "slowest_rejection_ns":slowest_rejection,"remaining":load.running+load.queued,"recovery_checked":overload,
        })
    );
    Ok(())
}
fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    assert!(
        args.len() == 4 || (args.len() == 5 && args[4] == "--queue-ingress"),
        "shared-services MODE REQUESTS REPLICAS [--queue-ingress]"
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .worker_threads(WORKERS)
        .max_blocking_threads(BLOCKING)
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(30),
            run(
                &args[1],
                args[2].parse().unwrap(),
                args[3].parse().unwrap(),
                args.len() == 5,
            ),
        )
        .await
        .unwrap()
        .unwrap()
    });
}
