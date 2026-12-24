//! Isolate worker reuse and flow fairness from model and ledger latency.
use super::*;
use aios_kernel::{CallContext, KernelBuilder, Manifest, Service, ServiceId, Topic, TopicId};
use std::sync::atomic::Ordering::SeqCst;
use tokio::sync::{Barrier, oneshot};

struct Root;
impl Service for Root {
    const ID: ServiceId = ServiceId {
        name: "probe.root",
        major: 1,
    };
    type Api = ();
}

struct Reader;
impl Service for Reader {
    const ID: ServiceId = ServiceId {
        name: "probe.reader",
        major: 1,
    };
    type Api = Meter;
}

struct Completed;
impl Topic for Completed {
    const ID: TopicId = TopicId {
        name: "probe.processed",
        major: 1,
    };
    type Payload = usize;
}

#[derive(Default)]
struct Meter {
    active: AtomicUsize,
    peak: AtomicUsize,
}
struct Entered<'a>(&'a Meter);
impl Meter {
    fn start(&self) -> Entered<'_> {
        self.peak
            .fetch_max(self.active.fetch_add(1, SeqCst) + 1, SeqCst);
        Entered(self)
    }
}
impl Drop for Entered<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, SeqCst);
    }
}

fn assemble(case: &str, mode: &str, width: usize) -> (Arc<Kernel>, Arc<AtomicUsize>) {
    let mut b = KernelBuilder::new();
    if case == "jobs" {
        configure(&mut b, mode, width);
    }
    let provider = Manifest::new("reader")
        .provides::<Reader>(0)
        .emits::<Completed>();
    #[cfg(feature = "scheduled")]
    let replicas = mode == "replicas";
    #[cfg(feature = "scheduled")]
    let provider = if mode != "before" && case != "jobs" {
        use aios_kernel::{Concurrency, QueueLimits, Replication, ServiceSchedule};
        let (policy, kind, count) = if replicas {
            (Concurrency::Single, Replication::Stateless, width)
        } else {
            (
                Concurrency::Limited(width.try_into().unwrap()),
                Replication::Singleton,
                1,
            )
        };
        provider.scheduled(
            ServiceSchedule::new(
                policy,
                kind,
                count.try_into().unwrap(),
                width.try_into().unwrap(),
                QueueLimits::new(4096, 1 << 26).unwrap(),
            )
            .unwrap(),
        )
    } else {
        provider
    };
    b.register(provider, move |ctx| {
        #[cfg(feature = "scheduled")]
        if replicas {
            return ctx.publish_replicas::<Reader>(None, |_| Ok(Box::default()));
        }
        ctx.publish::<Reader>(Box::default())
    })
    .unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let observer = seen.clone();
    b.register(
        Manifest::new("observer").observes::<Completed>(),
        move |ctx| {
            let observer = observer.clone();
            ctx.on::<Completed>(move |count| {
                assert_eq!(*count, 64);
                observer.fetch_add(1, SeqCst);
                Ok(())
            })?;
            Ok(())
        },
    )
    .unwrap();
    b.register(
        Manifest::new("root")
            .provides::<Root>(0)
            .requires::<Reader>(0),
        |ctx| ctx.publish::<Root>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("qa", &["root", "reader", "observer"]).unwrap())
        .unwrap();
    (Arc::new(k), seen)
}

/// A component call plus one dependency and one real synchronous event.
/// No queuing, payload parsing, I/O or per-invocation clock reads. Reuse
/// the lookup and make only the reader's admission policy optional.
pub fn dispatch(args: &[String]) -> Value {
    let width: usize = args[2].parse().unwrap();
    let n: usize = args[3].parse().unwrap();
    assert!(matches!(width, 1 | 4) && n.is_multiple_of(width));
    let (kernel, seen) = assemble("dispatch", &args[1], width);
    let handle = kernel.service::<Root>("qa").unwrap();
    let call = || {
        handle
            .call(|_, ctx| {
                ctx.with_dependency::<Reader, _>(|_, child| child.emit::<Completed>(&64).unwrap())
                    .unwrap()
            })
            .unwrap();
    };
    for _ in 0..2000 {
        call();
    }
    assert_eq!(seen.swap(0, SeqCst), 2000);
    let ready = std::sync::Barrier::new(width + 1);
    let start = std::sync::Barrier::new(width + 1);
    let stop = std::sync::Barrier::new(width + 1);
    let elapsed = std::thread::scope(|s| {
        for _ in 0..width {
            s.spawn(|| {
                ready.wait();
                start.wait();
                for _ in 0..(n / width) {
                    call();
                }
                stop.wait();
            });
        }
        ready.wait();
        let t0 = Instant::now();
        start.wait();
        stop.wait();
        t0.elapsed().as_nanos() as u64
    });
    assert_eq!(seen.load(SeqCst), n);
    #[cfg(feature = "scheduled")]
    {
        let load = kernel.service::<Reader>("qa").unwrap().load().unwrap();
        assert_eq!(load.is_some(), args[1] == "pool");
        if let Some(load) = load {
            assert_eq!(load.admitted, (n + 2000) as u64);
            assert_eq!(load.rejected + load.peak_queued as u64, 0);
        }
    }
    json!({"elapsed_ns": elapsed, "events": n, "threads": width})
}

fn read(ctx: CallContext<'_>, bytes: &[u8], meter: &Meter) -> usize {
    ctx.with_dependency::<Reader, _>(|local, child| {
        let _local = local.start();
        let _global = meter.start();
        let entries: Vec<Value> = serde_json::from_slice(std::hint::black_box(bytes)).unwrap();
        let sum: usize = entries
            .iter()
            .map(|v| v["count"].as_u64().unwrap() as usize)
            .sum();
        child.emit::<Completed>(&entries.len()).unwrap();
        sum
    })
    .unwrap()
}

// Force every call to enter the service or its wait queue before processing
// starts. Flow B arrives behind the entire A backlog, identical in both arms.
async fn fair(
    ctx: CallContext<'_>,
    window: Option<Arc<Semaphore>>,
    meter: Arc<Meter>,
    mut gate: watch::Receiver<bool>,
    slots: Arc<Vec<AtomicUsize>>,
    replicated: bool,
) -> usize {
    ctx.with_dependency_async::<Reader, _>(move |local, child| {
        Box::pin(async move {
            let _external = match &window {
                Some(s) => Some(s.acquire().await.unwrap()),
                None => None,
            };
            let _local = local.start();
            let _global = meter.start();
            if replicated {
                assert_eq!(local.active.load(SeqCst), 1);
            }
            #[cfg(feature = "scheduled")]
            let index = child.replica();
            #[cfg(not(feature = "scheduled"))]
            let index = 0;
            slots[index].fetch_add(1, SeqCst);
            gate.wait_for(|open| *open).await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
            child.emit::<Completed>(&64).unwrap();
            2016
        })
    })
    .await
    .unwrap()
}

pub async fn run(args: &[String]) -> Value {
    let case = args[0].as_str();
    let mode = args[1].as_str();
    let n: usize = args[2].parse().unwrap();
    let jobs = case == "jobs";
    let width = if jobs { 4 } else { 8 };
    let pool = mode != "before";
    let replicated = mode == "replicas";
    let (k, seen) = assemble(case, mode, width);
    let idle = stat();
    let meter = Arc::new(Meter::default());
    let bytes = Arc::new(serde_json::to_vec(&(0..64).map(|i|json!({
        "count":i,"id":format!("work-item-{i}"),"name":"核对服务器配置","flags":["dev","active"]
    })).collect::<Vec<_>>()).unwrap());
    let slots: Arc<Vec<_>> = Arc::new((0..width).map(|_| AtomicUsize::new(0)).collect());
    let window = (!pool || jobs).then(|| Arc::new(Semaphore::new(width)));
    let (open, gate) = watch::channel(false);
    let ready = Arc::new(AtomicUsize::new(0));
    let origin = Arc::new(OnceLock::<Instant>::new());
    let barrier = Arc::new(Barrier::new(n + 1));
    let mut tasks = Vec::with_capacity(n);
    let light = if jobs { 0 } else { 16 };
    for i in 0..n {
        let k = k.clone();
        let gate = gate.clone();
        let meter = meter.clone();
        let window = window.clone();
        let barrier = barrier.clone();
        let ready = ready.clone();
        let origin = origin.clone();
        let bytes = bytes.clone();
        let slots = slots.clone();
        let minority = i >= n - light;
        if !jobs && i == n - light {
            while ready.load(SeqCst) != n - light {
                tokio::task::yield_now().await;
            }
        }
        tasks.push(tokio::spawn(async move {
            let p = k.service::<Root>("qa").unwrap();
            if jobs {
                ready.fetch_add(1, SeqCst);
                barrier.wait().await;
                // Same caller-side window and same payload on both sides.
                // Isolate thread creation from queuing and completion polling.
                let _permit = window.as_ref().unwrap().acquire().await.unwrap();
                let (tx, rx) = oneshot::channel();
                let len = bytes.len();
                p.call(|_, ctx| {
                    let work = move |task: aios_kernel::TaskContext<'_>| {
                        let sum = task.with_services(move |ctx| read(ctx, &bytes, &meter))?;
                        tx.send(sum).unwrap();
                        Ok(())
                    };
                    #[cfg(feature = "scheduled")]
                    if pool {
                        return ctx.spawn_blocking("read", len, work);
                    }
                    let _ = len;
                    ctx.spawn_task("read", work)
                })
                .unwrap()
                .unwrap();
                assert_eq!(rx.await.unwrap(), 2016);
            } else {
                #[cfg(feature = "scheduled")]
                let f = p.call_async_with(
                    aios_kernel::CallOptions::default()
                        .with_flow(u64::from(minority))
                        .with_payload_bytes(256),
                    move |_, ctx| Box::pin(fair(ctx, window, meter, gate, slots, replicated)),
                );
                #[cfg(not(feature = "scheduled"))]
                let f = p.call_async(move |_, ctx| {
                    Box::pin(fair(ctx, window, meter, gate, slots, replicated))
                });
                let mut f = std::pin::pin!(f);
                std::future::poll_fn(|cx| {
                    assert!(f.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                ready.fetch_add(1, SeqCst);
                assert_eq!(f.await.unwrap(), 2016);
            }
            (
                i,
                minority,
                origin.get().unwrap().elapsed().as_micros() as u64,
            )
        }));
    }
    while ready.load(SeqCst) != n {
        tokio::task::yield_now().await;
    }
    origin.set(Instant::now()).unwrap();
    if jobs {
        barrier.wait().await;
    } else {
        open.send(true).unwrap();
    }
    let mut samples = Vec::new();
    for t in tasks {
        samples.push(t.await.unwrap());
    }
    assert_eq!(seen.load(SeqCst), n);
    let high = meter.peak.load(SeqCst);
    assert!(high <= width);
    let replicas: Vec<_> = slots.iter().map(|v| v.load(SeqCst)).collect();
    if !jobs {
        assert_eq!(replicas.iter().sum::<usize>(), n);
        if mode == "replicas" {
            assert!(replicas.iter().all(|v| *v > 0));
        } else {
            assert_eq!(replicas[0], n);
        }
    }
    let after = stat();
    json!({"n":n,"idle":idle,"after":after,"samples":samples,"events":seen.load(SeqCst),
        "peak":high,"load":load(&k),"replicas":replicas,"bytes":bytes.len()})
}
