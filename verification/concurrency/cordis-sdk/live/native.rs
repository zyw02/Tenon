//! Two unmodified SDK service boundaries per completed lookup. Production
//! macros, typed ctx access, shared providers, no plugin-local queue/threads.
use plugin_sdk::{
    host::{self, ChannelLimits, QueueLimits, Target},
    prelude::*,
};
use std::{num::NonZeroUsize, sync::Barrier, thread, time::Instant};

#[service(key = "memory", version = "1.0", accessor = "memory")]
trait Memory {
    fn search(&self, key: usize) -> Result<usize>;
}
struct Store(Vec<usize>);
impl Memory for Store {
    fn search(&self, key: usize) -> Result<usize> {
        self.0.get(key).copied().ok_or_else(|| "missing key".into())
    }
}
#[service(key = "reader", version = "1.0", accessor = "reader")]
trait Reader {
    fn lookup(&self, ctx: &Ctx<'_, Call>, key: usize) -> Result<usize>;
}
struct Client;
impl Reader for Client {
    fn lookup(&self, ctx: &Ctx<'_, Call>, key: usize) -> Result<usize> {
        ctx.memory().search(key)
    }
}
fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let workers: usize = args.next().ok_or("workers")?.parse()?;
    let each: usize = args.next().ok_or("calls per worker")?.parse()?;
    assert!((1..=4).contains(&workers) && (1..=1_000_000).contains(&each));
    let cap = NonZeroUsize::new(4).unwrap();
    let policy = || Scheduling {
        concurrency: Concurrency::Limited(cap),
        execution: Execution::Async,
        ..Default::default()
    };
    let mut b = host::builder();
    for name in ["reader", "store"] {
        b.service_channel(name, ChannelLimits::new(cap, QueueLimits::NONE));
    }
    host::register(
        &mut b,
        Manifest::new("store")
            .provide::<MemoryService>(0)
            .scheduling(policy()),
        |ctx| ctx.provide::<MemoryService>(Store((0..4096).map(|i| i * 7 + 3).collect())),
    )?;
    host::register(
        &mut b,
        Manifest::new("reader")
            .provide::<ReaderService>(0)
            .inject::<MemoryService>(0)
            .scheduling(policy()),
        |ctx| ctx.provide::<ReaderService>(Client),
    )?;
    let k = b.build();
    k.set_target("app", Target::from_ids(&["reader", "store"]))?;
    let handle = k.service::<ReaderService>("app").unwrap();
    let store = k.service::<MemoryService>("app").unwrap();
    assert_eq!(ReaderService::bind(&handle).lookup(2)?, 17);
    let ready = Barrier::new(workers + 1);
    let start = Barrier::new(workers + 1);
    let elapsed = thread::scope(|s| {
        let mut runs = Vec::new();
        for worker in 0..workers {
            let (handle, ready, start) = (&handle, &ready, &start);
            runs.push(s.spawn(move || {
                let reader = ReaderService::bind(handle);
                ready.wait();
                start.wait();
                for i in 0..each {
                    let key = (i * workers + worker) % 4096;
                    assert_eq!(reader.lookup(key).unwrap(), key * 7 + 3);
                }
                Instant::now()
            }));
        }
        ready.wait();
        let now = Instant::now();
        start.wait();
        runs.into_iter()
            .map(|r| r.join().unwrap())
            .max()
            .unwrap()
            .duration_since(now)
    });
    let total = workers * each;
    let front = handle.load()?.unwrap();
    let back = store.load()?.unwrap();
    for load in [front, back] {
        assert_eq!(load.admitted as usize, total + 1);
        assert_eq!(
            (load.running, load.queued, load.queued_bytes, load.rejected),
            (0, 0, 0, 0)
        );
        assert!(load.peak_running <= cap.get());
    }
    println!(
        "{}",
        serde_json::json!({
            "threads":workers,"lookups":total,"providerCalls":back.admitted-1,
            "elapsedMs":elapsed.as_secs_f64()*1000.0,
            "lookupsPerSecond":total as f64/elapsed.as_secs_f64()
        })
    );
    k.set_target("app", Target::default())?;
    Ok(())
}
