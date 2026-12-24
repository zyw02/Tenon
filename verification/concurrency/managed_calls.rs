//! Fixed-work public API probes. Compile the same file against both kernels.
//! No timers, worker threads, network or plugin logic in the measured region.
//! All waves submit N requests before handing off a single reserved permit.
use aios_kernel::{
    CallOptions, Concurrency, Kernel, KernelBuilder, Manifest, QueueLimits, Replication, Service,
    ServiceHandle, ServiceId, ServiceSchedule, Target,
};
use std::future::{Future, pending, ready};
use std::hint::black_box;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Instant;

struct Port;
impl Service for Port {
    const ID: ServiceId = ServiceId {
        name: "probe",
        major: 1,
    };
    type Api = usize;
}
fn n(x: usize) -> NonZeroUsize {
    NonZeroUsize::new(x).unwrap()
}
fn install(
    mode: Replication,
    replicas: usize,
    limit: usize,
    budget: usize,
) -> (Kernel, ServiceHandle<Port>) {
    let s = ServiceSchedule::new(
        Concurrency::Limited(n(limit)),
        mode,
        n(replicas),
        n(budget),
        QueueLimits::new(4096, 4096).unwrap(),
    )
    .unwrap();
    let mut b = KernelBuilder::with_service_channels();
    b.register(Manifest::new("p").provides::<Port>(0).scheduled(s), |c| {
        c.provide_factory::<Port>(None, |i| Ok(Box::new(i)))
    })
    .unwrap();
    let k = b.build();
    k.set_target("bench", Target::from_ids(&["p"])).unwrap();
    let h = k.service::<Port>("bench").unwrap();
    (k, h)
}
struct Count(AtomicUsize);
impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Relaxed);
    }
}
fn report(label: &str, n: usize, f: impl FnOnce()) {
    let start = Instant::now();
    f();
    println!("{label},{n},{}", start.elapsed().as_nanos());
}
fn burst(mode: Replication, r: usize, groups: usize, cancel: bool, sticky: bool, count: usize) {
    const DEPTH: usize = 1000;
    let (_kernel, h) = install(mode, r, 1, 1);
    let c = Arc::new(Count(0.into()));
    let w = Waker::from(c.clone());
    let mut cx = Context::from_waker(&w);
    let keys = if mode == Replication::Keyed {
        (0..if sticky { 1 } else { DEPTH })
            .map(|_| h.open_route().unwrap())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let opts = (0..DEPTH)
        .map(|i| {
            let mut opt = CallOptions::default()
                .with_payload_bytes(1)
                .with_flow((i % groups) as u64);
            if !keys.is_empty() {
                opt = opt.with_route(&keys[i % keys.len()]);
            }
            opt
        })
        .collect::<Vec<_>>();
    let mut q = Vec::with_capacity(DEPTH);
    let label = format!(
        "{}-r{r}-g{groups}",
        match (mode, cancel, sticky) {
            (_, true, _) => "cancel",
            (Replication::Keyed, _, true) => "same_key",
            (Replication::Keyed, _, _) => "many_keys",
            _ => "queue",
        }
    );
    // The queue is in sender order for ordinary flows with equal round sizes.
    // Keyed work can be reordered as slots become eligible. Poll only notified
    // jobs by key index below. Use a distinct wake for each key in that case.
    if mode == Replication::Keyed && !sticky {
        // Prebind every key. Only the woken request may claim the single free permit.
        let mut addresses = Vec::new();
        for opt in &opts {
            addresses.push(h.call_with(*opt, |v, _| *v).unwrap());
        }
        let mut counts = vec![0usize; r];
        for &slot in &addresses {
            counts[slot] += 1;
        }
        assert!(counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1);
        let next = Arc::new(AtomicUsize::new(usize::MAX));
        struct Notify(usize, Arc<AtomicUsize>);
        impl Wake for Notify {
            fn wake(self: Arc<Self>) {
                assert_eq!(self.1.swap(self.0, Relaxed), usize::MAX)
            }
        }
        let receivers = (0..DEPTH)
            .map(|i| Waker::from(Arc::new(Notify(i, next.clone()))))
            .collect::<Vec<_>>();
        report(&label, DEPTH * count, || {
            for _ in 0..count {
                let mut jobs = Vec::with_capacity(DEPTH);
                {
                    let mut hold = std::pin::pin!(
                        h.call_async_with::<()>(opts[0], |_, _| Box::pin(pending()))
                    );
                    assert!(hold.as_mut().poll(&mut cx).is_pending());
                    for (i, opt) in opts.iter().enumerate() {
                        let mut job =
                            Box::pin(h.call_async_with(*opt, move |v, _| Box::pin(ready(*v))));
                        assert!(
                            job.as_mut()
                                .poll(&mut Context::from_waker(&receivers[i]))
                                .is_pending()
                        );
                        jobs.push(job);
                    }
                }
                for _ in 0..DEPTH {
                    let i = next.swap(usize::MAX, Relaxed);
                    assert_eq!(
                        jobs[i].as_mut().poll(&mut cx),
                        Poll::Ready(Ok(addresses[i]))
                    );
                }
                assert_eq!(next.load(Relaxed), usize::MAX);
            }
        });
    } else {
        report(&label, DEPTH * count, || {
            for _ in 0..count {
                {
                    let mut hold = std::pin::pin!(
                        h.call_async_with::<()>(opts[0], |_, _| Box::pin(pending()))
                    );
                    assert!(hold.as_mut().poll(&mut cx).is_pending());
                    for (i, opt) in opts.iter().enumerate() {
                        let mut job = Box::pin(h.call_async_with(*opt, move |v, c| {
                            assert_eq!(c.replica(), *v);
                            Box::pin(ready(i))
                        }));
                        assert!(job.as_mut().poll(&mut cx).is_pending());
                        q.push(job);
                    }
                    assert_eq!(h.load().unwrap().unwrap().queued, DEPTH);
                    if cancel {
                        q.clear();
                    }
                }
                for (i, mut job) in q.drain(..).enumerate() {
                    assert_eq!(job.as_mut().poll(&mut cx), Poll::Ready(Ok(i)));
                }
                assert_eq!(c.0.swap(0, Relaxed), if cancel { 0 } else { DEPTH });
            }
        });
    }
    let load = h.load().unwrap().unwrap();
    assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
    assert_eq!(load.peak_running, 1);
    assert_eq!(load.peak_queued, DEPTH);
}
fn direct(mode: Replication, r: usize, count: usize) {
    let (_k, h) = install(mode, r, 4, r * 4);
    let keys = (0..if mode == Replication::Keyed { 1024 } else { 0 })
        .map(|_| h.open_route().unwrap())
        .collect::<Vec<_>>();
    let mut options = vec![];
    for i in 0..1024 {
        let mut opt = CallOptions::default();
        if mode == Replication::Keyed {
            opt = opt.with_route(&keys[i]);
        }
        let slot = h.call_with(opt, |v, _| *v).unwrap();
        options.push((opt, slot));
    }
    let mut loads = vec![0usize; r];
    let w = Waker::from(Arc::new(Count(0.into())));
    let mut cx = Context::from_waker(&w);
    report(&format!("ready-{mode:?}-r{r}"), 1024 * count, || {
        for _ in 0..count {
            for &(o, s) in &options {
                let mut j = std::pin::pin!(h.call_async_with(o, |v, _| Box::pin(ready(*v))));
                let Poll::Ready(Ok(slot)) = j.as_mut().poll(&mut cx) else {
                    panic!()
                };
                if mode == Replication::Keyed {
                    assert_eq!(s, slot);
                }
                loads[slot] += 1;
            }
        }
    });
    assert!(loads.iter().max().unwrap() - loads.iter().min().unwrap() <= 1);
    assert_eq!(h.load().unwrap().unwrap().peak_running, 1);
}
fn nested(count: usize) {
    let mut b = KernelBuilder::with_service_channels();
    b.register(
        Manifest::new("entry")
            .provides_named::<Port>("entry", 0)
            .requires::<Port>(0),
        |c| c.provide_named::<Port>("entry", Box::new(8)),
    )
    .unwrap();
    b.register(Manifest::new("worker").provides::<Port>(0), |c| {
        c.provide::<Port>(Box::new(3))
    })
    .unwrap();
    let k = b.build();
    k.set_target("x", Target::from_ids(&["worker", "entry"]))
        .unwrap();
    let h = k.service_named::<Port>("x", "entry").unwrap();
    let w = Waker::from(Arc::new(Count(0.into())));
    let mut cx = Context::from_waker(&w);
    h.call(|_, ctx| {
        let job = || ctx.with_dependency_async::<Port, _>(|v, _| Box::pin(ready(black_box(*v))));
        println!("nested_future_bytes,1,{}", std::mem::size_of_val(&job()));
        report("nested", count, || {
            for _ in 0..count {
                assert_eq!(std::pin::pin!(job()).poll(&mut cx), Poll::Ready(Ok(3)));
            }
        });
    })
    .unwrap();
}
fn main() {
    // One installed provider, eight serial handlers and an empty bounded
    // queue. Hold the process for the Linux footprint sampler, without an
    // async executor or any helper threads.
    if std::env::args().nth(1).as_deref() == Some("--hold") {
        let (kernel, handle) = install(Replication::Stateless, 8, 1, 8);
        let load = handle.load().unwrap().unwrap();
        assert_eq!((load.ready_replicas, load.running, load.queued), (8, 0, 0));
        println!("ready at revision {}", kernel.status("bench").revision);
        std::io::stdin().read_line(&mut String::new()).unwrap();
        drop((kernel, handle));
        return;
    }
    let repeats = std::env::args()
        .nth(1)
        .map(|n| n.parse().unwrap())
        .unwrap_or(32);
    println!("operation,count,total_ns_or_bytes");
    use Replication::*;
    nested(2048 * repeats);
    direct(Singleton, 1, repeats);
    for r in [4, 16, 128] {
        direct(Stateless, r, repeats);
        direct(Keyed, r, repeats);
    }
    for g in [1, 10, 1000] {
        burst(Singleton, 1, g, false, false, repeats);
        burst(Singleton, 1, g, true, false, repeats);
    }
    burst(Stateless, 16, 1, false, false, repeats);
    burst(Keyed, 16, 1, false, true, repeats);
    burst(Keyed, 16, 1, false, false, repeats);
}
