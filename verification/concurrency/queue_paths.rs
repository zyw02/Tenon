//! Public kernel probes. Build this exact source against both snapshots.
//! Timing is split between setup of a full queue and withdrawal. No sleep,
//! network request or synthetic per-task duration is part of either interval.
#![forbid(unsafe_code)]

use aios_kernel::{
    BlockingLimits, CallOptions, Concurrency, KernelBuilder, Manifest, QueueLimits, Replication,
    Service, ServiceFuture, ServiceId, ServiceSchedule, Target,
};
use std::{
    future::{Future, pending},
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Waker},
    time::{Duration, Instant},
};

struct Store;
impl Service for Store {
    type Api = usize;
    const ID: ServiceId = ServiceId {
        name: "store",
        major: 1,
    };
}

fn n(k: usize) -> NonZeroUsize {
    NonZeroUsize::new(k).unwrap()
}

fn rss() -> u64 {
    std::fs::read_to_string("/proc/self/smaps_rollup")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("Rss:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn removal_order(depth: usize) -> Vec<usize> {
    let mut order: Vec<_> = (0..depth).collect();
    let mut x = 0x97531246u64;
    for i in (1..depth).rev() {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        order.swap(i, (x >> 32) as usize % (i + 1));
    }
    order
}

fn publish(label: &str, depth: usize, ns: [u128; 3], count: usize, memory: [u64; 3]) {
    let [enqueue, cancel, independent] = ns;
    let [start, full, end] = memory;
    println!("{label},{depth},{enqueue},{cancel},{independent},{count},{start},{full},{end}");
}

fn ordered(depth: usize, same: bool) {
    const WIDTH: usize = 8;
    let policy = ServiceSchedule::new(
        Concurrency::Single,
        Replication::Keyed,
        n(WIDTH),
        n(WIDTH),
        QueueLimits::new(depth, depth * 8).unwrap(),
    )
    .unwrap();
    let mut b = KernelBuilder::with_service_channels();
    b.register(
        Manifest::new("store")
            .provides::<Store>(0)
            .scheduled(policy),
        |ctx| ctx.provide_factory::<Store>(None, |i| Ok(Box::new(i))),
    )
    .unwrap();
    let k = b.build();
    k.set_target("p", Target::from_ids(&["store"])).unwrap();
    let h = k.service::<Store>("p").unwrap();
    let keys = (0..if same { 1 } else { depth })
        .map(|_| h.open_route().unwrap())
        .collect::<Vec<_>>();
    let options = (0..depth)
        .map(|i| {
            CallOptions::default()
                .with_route(&keys[i % keys.len()])
                .with_payload_bytes(8)
        })
        .collect::<Vec<_>>();
    for (i, opt) in options.iter().take(keys.len()).enumerate() {
        assert_eq!(h.call_with(*opt, |v, _| *v).unwrap(), i % WIDTH);
    }
    let mut cx = Context::from_waker(Waker::noop());
    let held = options
        .iter()
        .take(WIDTH.min(keys.len()))
        .map(|opt| {
            let mut f = Box::pin(h.call_async_with::<()>(*opt, |_, _| Box::pin(pending())));
            assert!(f.as_mut().poll(&mut cx).is_pending());
            f
        })
        .collect::<Vec<_>>();
    let order = removal_order(depth);
    let mut jobs = Vec::with_capacity(depth);
    let before = rss();
    let start = Instant::now();
    for opt in &options {
        let mut f = Box::pin(h.call_async_with::<()>(*opt, |_, _| panic!("unexpected dispatch")));
        assert!(f.as_mut().poll(&mut cx).is_pending());
        jobs.push(Some(f));
    }
    let enqueue = start.elapsed().as_nanos();
    let full = rss();
    let load = h.load().unwrap().unwrap();
    assert_eq!(
        (load.running, load.queued, load.queued_bytes),
        (held.len(), depth, 8 * depth)
    );
    let start = Instant::now();
    for i in order {
        drop(jobs[i].take().unwrap());
    }
    let cancel = start.elapsed().as_nanos();
    let after = h.load().unwrap().unwrap();
    assert_eq!(
        (
            after.running,
            after.cancelled,
            after.queued,
            after.queued_bytes
        ),
        (held.len(), depth as u64, 0, 0)
    );
    drop(held);
    assert_eq!(h.call_with(options[0], |v, _| *v).unwrap(), 0);
    assert_eq!(h.load().unwrap().unwrap().running, 0);
    publish(
        if same { "hot-key" } else { "many-keys" },
        depth,
        [enqueue, cancel, 0],
        depth,
        [before, full, rss()],
    );
}

fn finite(depth: usize, mode: &str) {
    let mixed = mode == "mixed";
    let flow = |i: usize| {
        CallOptions::default().with_flow(if mode == "one-source" {
            1
        } else {
            i as u64 + 1
        })
    };
    let (tx, rx) = mpsc::channel::<ServiceFuture<'static, ()>>();
    let mut b = KernelBuilder::with_service_channels();
    b.task_limit(n(2))
        .kernel_task_limit(n(2))
        .blocking_pool(
            BlockingLimits::new(n(1), QueueLimits::new(depth + 1, (depth + 1) * 8).unwrap())
                .with_async_concurrency(n(1)),
        )
        .async_task_executor(move |f| tx.send(f).unwrap());
    b.register(Manifest::new("store").provides::<Store>(0), |c| {
        c.provide::<Store>(Box::new(1))
    })
    .unwrap();
    let k = b.build();
    k.set_target("p", Target::from_ids(&["store"])).unwrap();
    let h = k.service::<Store>("p").unwrap();
    let blocker = h
        .call(|_, c| c.spawn_async_tracked("held", 8, |_| Box::pin(pending())))
        .unwrap()
        .unwrap();
    let mut active = rx.recv().unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    assert!(active.as_mut().poll(&mut cx).is_pending());
    let mut receipts = Vec::with_capacity(depth);
    let order = removal_order(depth);
    let mut follower = None;
    let completed = Arc::new(AtomicUsize::new(0));
    let before = rss();
    let start = Instant::now();
    for i in 0..depth {
        let counter = completed.clone();
        let receipt = h
            .call_with(flow(i), |_, c| {
                c.spawn_async_tracked("io", 8, move |_| {
                    Box::pin(async move {
                        counter.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    })
                })
            })
            .unwrap()
            .unwrap();
        receipts.push(receipt);
        if mixed && i == 0 {
            // A synchronous follower behind an async head of its own flow
            // must wait even though the blocking worker is available.
            follower = Some(
                h.call_with(flow(0), |_, c| {
                    c.spawn_blocking_tracked("later", 8, |_| panic!("FIFO violation"))
                })
                .unwrap()
                .unwrap(),
            );
        }
    }
    let enqueue = start.elapsed().as_nanos();
    let full = rss();
    let load = k.execution_load().unwrap();
    assert_eq!(
        (
            load.active_async,
            load.active_blocking,
            load.queued_async,
            load.queued_blocking
        ),
        (1, 0, depth, usize::from(mixed))
    );
    assert_eq!(load.total.queued_bytes, (depth + usize::from(mixed)) * 8);
    let independent = if let Some(follower) = follower {
        // Separate flow, separate available class. Record real worker delivery.
        let (sent, done) = mpsc::channel();
        let now = Instant::now();
        let receipt = h
            .call_with(flow(depth), |_, c| {
                c.spawn_blocking_tracked("worker", 8, move |_| {
                    sent.send(())?;
                    Ok(())
                })
            })
            .unwrap()
            .unwrap();
        done.recv_timeout(Duration::from_secs(10)).unwrap();
        let ns = now.elapsed().as_nanos();
        let mut receipt = std::pin::pin!(receipt);
        while receipt.as_mut().poll(&mut cx).is_pending() {
            assert!(now.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
        }
        follower.cancel();
        ns
    } else {
        0
    };
    let start = Instant::now();
    for &i in &order {
        if i % 8 != 0 {
            receipts[i].cancel();
        }
    }
    let cancel = start.elapsed().as_nanos();
    let survivors = depth.div_ceil(8);
    let load = k.execution_load().unwrap();
    assert_eq!(
        (load.total.queued, load.total.queued_bytes),
        (survivors, survivors * 8)
    );
    blocker.cancel();
    assert!(active.as_mut().poll(&mut cx).is_ready());
    for _ in 0..survivors {
        let mut f = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(f.as_mut().poll(&mut cx).is_ready());
    }
    assert_eq!(completed.load(Ordering::Relaxed), survivors);
    let l = k.execution_load().unwrap();
    assert_eq!(
        (
            l.total.running,
            l.total.queued,
            l.total.queued_bytes,
            l.total.rejected
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(
        l.total.cancelled as usize,
        depth - survivors + 1 + usize::from(mixed)
    );
    assert!(l.peak_async <= 1 && l.peak_blocking <= 1);
    publish(
        mode,
        depth,
        [enqueue, cancel, independent],
        depth - survivors,
        [before, full, rss()],
    );
}

fn main() {
    let mode = std::env::args().nth(1).unwrap();
    let depth: usize = std::env::args().nth(2).unwrap().parse().unwrap();
    assert!((8..=8192).contains(&depth));
    match mode.as_str() {
        "hot-key" | "many-keys" => ordered(depth, mode == "hot-key"),
        "one-source" | "many-sources" | "mixed" => finite(depth, &mode),
        _ => panic!("unknown mode"),
    }
}
