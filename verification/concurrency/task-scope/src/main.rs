//! Identical host and plugin workload for old and new kernels.
//! The structured feature only changes how a whole batch requests cancellation.
use aios_kernel::{
    BlockingLimits, CallOptions, ChannelLimits, KernelBuilder, Manifest, QueueLimits, Service,
    ServiceHandle, ServiceId,
};
use std::future::{Future, pending};
use std::hint::black_box;
use std::num::NonZeroUsize as N;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

struct Echo;
impl Service for Echo {
    const ID: ServiceId = ServiceId {
        name: "echo",
        major: 1,
    };
    type Api = usize;
}

fn cpu() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: t is a writable timespec for this synchronous measurement.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) },
        0
    );
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
fn status() -> (usize, usize) {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    let field = |name: &str| {
        s.lines()
            .find(|s| s.starts_with(name))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<usize>()
            .unwrap()
    };
    (field("VmRSS:"), field("Threads:"))
}
struct Parker(std::thread::Thread);
impl Wake for Parker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}
fn wait<F: Future>(f: F) -> F::Output {
    let waker = Waker::from(Arc::new(Parker(std::thread::current())));
    let mut f = std::pin::pin!(f);
    let started = Instant::now();
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(&waker)) {
            return v;
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::park_timeout(Duration::from_millis(100));
    }
}

#[derive(Default)]
struct Sample {
    cost: u128,
    cpu: u64,
    end: u128,
    rss: usize,
    threads: usize,
    p95: u128,
}

fn burst(h: &ServiceHandle<Echo>, n: usize, mode: &str) -> Sample {
    let mut cx = Context::from_waker(Waker::noop());
    let mut held = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(held.as_mut().poll(&mut cx).is_pending());
    let mut requests = Vec::with_capacity(n);
    let mut ends = Vec::with_capacity(n);
    let base = cpu();
    let start = Instant::now();
    for i in 0..n {
        let opts = CallOptions::default().with_payload_bytes(16);
        let opts = if mode == "timeout-burst" {
            opts.with_deadline(start + Duration::from_secs(10))
        } else {
            opts
        };
        let mut f = Box::pin(h.call_async_with(opts, move |v, _| Box::pin(async move { *v + i })));
        assert!(f.as_mut().poll(&mut cx).is_pending());
        requests.push(f);
    }
    let load = h.load().unwrap().unwrap();
    assert_eq!(
        (load.running, load.queued, load.queued_bytes),
        (1, n, n * 16)
    );
    let queued = start.elapsed();
    let mid = cpu();
    let (rss, threads) = status();
    let base2 = cpu();
    let begin = Instant::now();
    if mode == "withdraw" {
        while let Some(f) = requests.pop() {
            drop(f);
        }
        drop(held);
    } else {
        drop(held);
        for (i, mut f) in requests.into_iter().enumerate() {
            assert_eq!(f.as_mut().poll(&mut cx), Poll::Ready(Ok(i + 1)));
            ends.push((queued + begin.elapsed()).as_nanos());
        }
    }
    let cost = begin.elapsed().as_nanos();
    let cpu = cpu() - base2 + mid - base;
    let load = h.load().unwrap().unwrap();
    assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
    let p95 = if ends.is_empty() {
        0
    } else {
        ends[(95 * n).div_ceil(100) - 1]
    };
    Sample {
        cost,
        cpu,
        end: cost + queued.as_nanos(),
        rss,
        threads,
        p95,
    }
}

fn immediate(h: &ServiceHandle<Echo>, n: usize, timed: bool) -> Sample {
    let mut cx = Context::from_waker(Waker::noop());
    let opts = if timed {
        CallOptions::default().with_deadline(Instant::now() + Duration::from_secs(30))
    } else {
        CallOptions::default()
    };
    let base = cpu();
    let start = Instant::now();
    for i in 0..n {
        let f = h.call_async_with(opts, move |v, _| Box::pin(async move { *v + black_box(i) }));
        assert_eq!(
            std::pin::pin!(f).as_mut().poll(&mut cx),
            Poll::Ready(Ok(i + 1))
        );
    }
    let cost = start.elapsed().as_nanos();
    let elapsed_cpu = cpu() - base;
    let (rss, threads) = status();
    Sample {
        cost,
        end: cost,
        cpu: elapsed_cpu,
        rss,
        threads,
        p95: 0,
    }
}

fn cancel(h: &ServiceHandle<Echo>, other: &ServiceHandle<Echo>, n: usize, mixed: bool) -> Sample {
    let go = Arc::new(Barrier::new(5));
    let (tx, rx) = mpsc::channel();
    for _ in 0..4 {
        let (go, tx) = (go.clone(), tx.clone());
        other
            .call(|_, ctx| {
                ctx.spawn_blocking("active", 0, move |_| {
                    tx.send(())?;
                    go.wait();
                    Ok(())
                })
            })
            .unwrap()
            .unwrap();
    }
    for _ in 0..4 {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let victims = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    h.call(|_, ctx| {
        let mut live = Vec::with_capacity(n / 4);
        #[cfg(feature = "structured")]
        let batch = ctx.task_scope().unwrap();
        #[cfg(not(feature = "structured"))]
        let mut to_cancel = Vec::with_capacity(n);
        let mut stamp = cpu();
        let start = Instant::now();
        for i in 0..n {
            if mixed && i % 4 == 0 {
                let done = done.clone();
                live.push(
                    other
                        .call(|_, a| {
                            a.spawn_blocking_tracked("keep", 16, move |_| {
                                done.fetch_add(1, Ordering::Relaxed);
                                Ok(())
                            })
                        })
                        .unwrap()
                        .unwrap(),
                );
            } else {
                let victims = victims.clone();
                let work = move |_: aios_kernel::TaskContext<'_>| {
                    victims.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                };
                #[cfg(feature = "structured")]
                batch.spawn_blocking("drop", 16, work).unwrap();
                #[cfg(not(feature = "structured"))]
                to_cancel.push(ctx.spawn_blocking_tracked("drop", 16, work).unwrap());
            }
        }
        let front = start.elapsed();
        let pre = cpu() - stamp;
        let (rss, threads) = status();
        stamp = cpu();
        let begin = Instant::now();
        #[cfg(feature = "structured")]
        {
            batch.cancel();
            wait(batch.join());
        }
        #[cfg(not(feature = "structured"))]
        {
            for ticket in &to_cancel {
                ticket.cancel();
            }
            for ticket in to_cancel {
                wait(ticket);
            }
        }
        let cost = begin.elapsed().as_nanos();
        go.wait();
        let count = live.len();
        for ticket in live {
            wait(ticket);
        }
        assert_eq!(done.load(Ordering::Relaxed), count);
        assert_eq!(victims.load(Ordering::Relaxed), 0);
        Sample {
            cost,
            cpu: pre + cpu() - stamp,
            end: (begin.elapsed() + front).as_nanos(),
            rss,
            threads,
            p95: 0,
        }
    })
    .unwrap()
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let mode = args[1].as_str();
    let n = args[2].parse::<usize>().unwrap();
    let rounds = args[3].parse::<usize>().unwrap();
    let mut b = KernelBuilder::new();
    let queue = QueueLimits::new(n, n * 16).unwrap();
    let shared = ChannelLimits::new(N::MIN, queue);
    b.default_service_channel(shared);
    if mode.starts_with("cancel") {
        b.blocking_pool(BlockingLimits::new(N::new(4).unwrap(), queue));
    }
    for name in ["one", "other"] {
        b.register(
            Manifest::new(name).provides_named::<Echo>(name, 0),
            move |ctx| ctx.provide_named::<Echo>(name, Box::new(1)),
        )
        .unwrap();
    }
    let k = b.build();
    k.commit(k.prepare("app", &["one", "other"]).unwrap())
        .unwrap();
    let h = k.service_named::<Echo>("app", "one").unwrap();
    let other = k.service_named::<Echo>("app", "other").unwrap();
    let (idle, initial_threads) = status();
    for index in 0..rounds {
        let s = match mode {
            "burst" | "timeout-burst" | "withdraw" => burst(&h, n, mode),
            "ready" | "timeout-ready" => immediate(&h, n, mode == "timeout-ready"),
            "cancel" | "cancel-mixed" => cancel(&h, &other, n, mode == "cancel-mixed"),
            _ => panic!(),
        };
        if let Some(load) = k.blocking_load() {
            let expected = if mode == "cancel" {
                n
            } else {
                n - n.div_ceil(4)
            };
            assert_eq!(load.cancelled, ((index + 1) * expected) as u64);
            assert_eq!((load.queued, load.queued_bytes), (0, 0));
        }
        println!(
            "{} {} {} {} {} {} {} {}",
            index, s.cost, s.end, s.p95, s.cpu, idle, s.rss, s.threads
        );
    }
    assert_eq!(initial_threads, 1);
    k.close_scope("app");
    assert_eq!(k.collect_retired(Duration::from_secs(5)).pending, 0);
}
