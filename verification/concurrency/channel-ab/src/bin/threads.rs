//! A starts its own OS threads. B measures actual entries in plugin code.
//! The service callback is held until all calls are inside, queued or rejected.
use aios_kernel::{
    CallError, ChannelLimits, Concurrency, KernelBuilder, Manifest, QueueLimits, Replication,
    ScheduleError, Service, ServiceId, ServiceSchedule,
};
use serde_json::json;
use std::{
    num::NonZeroUsize as N,
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

struct A;
struct B;
impl Service for A {
    const ID: ServiceId = ServiceId {
        name: "caller",
        major: 1,
    };
    type Api = ();
}
impl Service for B {
    const ID: ServiceId = ServiceId {
        name: "target",
        major: 1,
    };
    type Api = Arc<Meter>;
}

#[derive(Default)]
struct Meter {
    active: AtomicUsize,
    peak: AtomicUsize,
    calls: AtomicUsize,
}
struct Visit<'a>(&'a Meter);
impl Drop for Visit<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, SeqCst);
    }
}
impl Meter {
    fn enter(&self) -> Visit<'_> {
        let count = self.active.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(count, SeqCst);
        self.calls.fetch_add(1, SeqCst);
        Visit(self)
    }
}
const COUNT: usize = 20;

// Example of the API a generated client could expose to the caller. The
// plugin can share one client across threads. Each method owns one admission.
struct TargetClient<'a, 'v>(&'a aios_kernel::CallContext<'v>);

impl TargetClient<'_, '_> {
    async fn work(&self, mut release: watch::Receiver<bool>) -> Result<(), CallError> {
        self.0
            .with_dependency_async::<B, _>(move |target, _| {
                Box::pin(async move {
                    let _visit = target.enter();
                    release.wait_for(|v| *v).await.unwrap();
                })
            })
            .await
    }
}

fn trial(
    name: &str,
    asynchronous: bool,
    declared: Option<usize>,
    host: Option<usize>,
    capacity: usize,
    expected: usize,
) {
    let meter = Arc::new(Meter::default());
    let mut b = if name == "off" {
        KernelBuilder::new()
    } else {
        KernelBuilder::with_service_channels()
    };
    let wait = QueueLimits::new(capacity, capacity * 256).unwrap();
    if let Some(max) = host {
        b.service_channel("b", ChannelLimits::new(N::new(max).unwrap(), wait));
    }
    let mut manifest = Manifest::new("b").provides::<B>(0);
    if let Some(width) = declared {
        let width = N::new(width).unwrap();
        manifest = manifest.scheduled(
            ServiceSchedule::new(
                Concurrency::Limited(width),
                Replication::Singleton,
                N::MIN,
                width,
                wait,
            )
            .unwrap(),
        );
    }
    let measured = meter.clone();
    b.register(manifest, move |ctx| {
        ctx.provide::<B>(Box::new(measured.clone()))
    })
    .unwrap();
    b.register(
        Manifest::new("a").provides::<A>(0).requires::<B>(0),
        |ctx| ctx.provide::<A>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["a", "b"]).unwrap()).unwrap();
    let handle = k.service::<B>("app").unwrap();
    let barrier = Barrier::new(COUNT + 1);
    let (release, hold) = watch::channel(false);
    let busy = AtomicUsize::new(0);
    let full = AtomicUsize::new(0);
    let ok = AtomicUsize::new(0);
    let mut queued = 0;
    k.service::<A>("app")
        .unwrap()
        .call(|_, ctx| {
            let api = &ctx;
            let proxy = TargetClient(api);
            std::thread::scope(|threads| {
                for _ in 0..COUNT {
                    threads.spawn(|| {
                        let mut wait = hold.clone();
                        barrier.wait();
                        let result = if name == "method-proxy" {
                            tokio::runtime::Builder::new_current_thread()
                                .build()
                                .unwrap()
                                .block_on(proxy.work(wait))
                        } else if asynchronous {
                            tokio::runtime::Builder::new_current_thread()
                                .build()
                                .unwrap()
                                .block_on(api.with_dependency_async::<B, _>(move |target, _| {
                                    Box::pin(async move {
                                        let _visit = target.enter();
                                        wait.wait_for(|v| *v).await.unwrap();
                                    })
                                }))
                        } else {
                            api.with_dependency::<B, _>(|target, _| {
                                let _visit = target.enter();
                                while !*wait.borrow() {
                                    std::thread::park_timeout(Duration::from_micros(100));
                                }
                            })
                        };
                        match result {
                            Ok(()) => {
                                ok.fetch_add(1, SeqCst);
                            }
                            Err(CallError::Scheduling(ScheduleError::Busy)) => {
                                busy.fetch_add(1, SeqCst);
                            }
                            Err(CallError::Scheduling(ScheduleError::QueueFull)) => {
                                full.fetch_add(1, SeqCst);
                            }
                            e => panic!("unexpected {e:?}"),
                        }
                    });
                }
                barrier.wait();
                let until = Instant::now() + Duration::from_secs(6);
                loop {
                    queued = handle.load().unwrap().map_or(0, |l| l.queued);
                    if meter.active.load(SeqCst) + queued + busy.load(SeqCst) + full.load(SeqCst)
                        == COUNT
                    {
                        break;
                    }
                    if Instant::now() >= until {
                        release.send_replace(true);
                        panic!("not all callers reached admission");
                    }
                    std::thread::yield_now();
                }
                release.send_replace(true);
            })
        })
        .unwrap();
    let peak = meter.peak.load(SeqCst);
    let ok = ok.into_inner();
    let busy = busy.into_inner();
    let full = full.into_inner();
    assert_eq!(peak, expected);
    assert_eq!(meter.calls.load(SeqCst), ok);
    assert_eq!(meter.active.load(SeqCst), 0);
    assert_eq!(
        queued,
        if asynchronous {
            capacity.min(COUNT - expected)
        } else {
            0
        }
    );
    assert_eq!(
        (ok, busy + full),
        (expected + queued, COUNT - expected - queued)
    );
    if asynchronous && capacity > 0 {
        assert_eq!(busy, 0);
    } else {
        assert_eq!(full, 0);
    }
    if let Some(l) = handle.load().unwrap() {
        assert_eq!(
            (l.running, l.queued, l.queued_bytes, l.peak_running),
            (0, 0, 0, expected)
        );
    }
    println!(
        "{}",
        json!({"mode":name,"caller_threads":COUNT,"async":asynchronous,"declared":declared,
        "product":host,"capacity":capacity,"inside_b":peak,"queued":queued,"ok":ok,"busy":busy,"queue_full":full})
    );
    k.close_scope("app");
    assert_eq!(k.collect_retired(Duration::from_secs(3)).pending, 0);
}
// Negative controls. The object can be used from multiple threads inside
// one borrow or, for a clonable API, even after the callback returns.
fn shared_object(returned: bool) {
    let mut b = KernelBuilder::with_service_channels();
    b.register(Manifest::new("b").provides::<B>(0), |ctx| {
        ctx.provide::<B>(Box::default())
    })
    .unwrap();
    b.register(
        Manifest::new("a").provides::<A>(0).requires::<B>(0),
        |ctx| ctx.provide::<A>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["a", "b"]).unwrap()).unwrap();
    let handle = k.service::<B>("app").unwrap();
    let use_directly = |meter: &Meter| {
        let ready = Barrier::new(COUNT + 1);
        let release = Barrier::new(COUNT + 1);
        std::thread::scope(|scope| {
            for _ in 0..COUNT {
                scope.spawn(|| {
                    let _guard = meter.enter();
                    ready.wait();
                    release.wait();
                });
            }
            ready.wait();
            let state = handle.load().unwrap().unwrap();
            let inside = meter.active.load(SeqCst);
            release.wait();
            assert_eq!(
                (state.admitted, state.running, inside),
                (1, usize::from(!returned), COUNT)
            );
            let mode = if returned {
                "returned-object"
            } else {
                "borrowed-object"
            };
            let observed = json!({
                "mode": mode,
                "caller_threads": COUNT,
                "inside_b":inside,
                "channel_admitted":state.admitted,
                "channel_running":state.running
            });
            println!("{observed}");
        });
    };
    k.service::<A>("app")
        .unwrap()
        .call(|_, ctx| {
            if returned {
                let target = ctx
                    .with_dependency::<B, _>(|target, _| target.clone())
                    .unwrap();
                use_directly(&target);
            } else {
                ctx.with_dependency::<B, _>(|target, _| use_directly(target))
                    .unwrap();
            }
        })
        .unwrap();
    k.close_scope("app");
    assert_eq!(k.collect_retired(Duration::from_secs(3)).pending, 0);
}
fn main() {
    trial("off", false, None, None, 0, 20);
    trial("auto", false, None, None, 0, 1);
    trial("auto", true, None, None, 0, 1);
    trial("serial-wait", true, None, Some(20), 19, 1);
    trial("limited", true, Some(8), Some(20), 19, 8);
    trial("tight", true, Some(8), Some(4), 19, 4);
    trial("overload", true, Some(8), Some(4), 5, 4);
    shared_object(true);
    shared_object(false);
    trial("method-proxy", true, None, Some(20), 19, 1);
}

#[test]
fn twenty_caller_threads_and_private_calls() {
    main();
}
