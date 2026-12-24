//! One registered service. Compare serialized, replicated and reentrant
//! handlers under the same host. The decision to resize belongs to the host.
use super::*;
use aios_kernel::{
    CallOptions, Concurrency, KernelBuilder, Manifest, QueueLimits, Replication, Service,
    ServiceId, ServiceSchedule,
};
use std::num::NonZeroUsize;
use std::sync::atomic::Ordering::SeqCst;

struct Audit;
impl Service for Audit {
    const ID: ServiceId = ServiceId {
        name: "probe.audit",
        major: 1,
    };
    type Api = AtomicUsize;
}

pub async fn run(args: &[String]) -> Value {
    let n: usize = args[2].parse().unwrap();
    let width = std::thread::available_parallelism().unwrap().get().min(4);
    let max = NonZeroUsize::new(width).unwrap();
    let one = NonZeroUsize::MIN;
    let shared = args[1] == "shared";
    let elastic = args[1] == "elastic";
    let schedule = ServiceSchedule::new(
        if shared {
            Concurrency::Limited(max)
        } else {
            Concurrency::Single
        },
        if shared {
            Replication::Singleton
        } else {
            Replication::Stateless
        },
        one,
        max,
        QueueLimits::new(4096, 256 << 20).unwrap(),
    )
    .unwrap();
    let mut b = KernelBuilder::new();
    let policy = if shared {
        schedule
    } else {
        schedule.with_replica_range(one, max).unwrap()
    };
    b.register(
        Manifest::new("audit")
            .provides::<Audit>(0)
            .scheduled(policy),
        move |ctx| {
            if shared {
                ctx.publish::<Audit>(Box::default())
            } else {
                ctx.publish_replicas::<Audit>(None, |_| Ok(Box::default()))
            }
        },
    )
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["audit"]).unwrap()).unwrap();
    let service = Arc::new(k.service::<Audit>("app").unwrap());
    let idle = stat();

    // Each request decodes and verifies 512 configuration entries. No sleeps,
    // network, artificial thread count changes or per-request worker creation.
    let blob = Arc::new(
        serde_json::to_vec(
            &(0..512)
                .map(|i| {
                    json!({
                        "component": format!("component-{i}"), "revision": i, "enabled": i % 3 == 0,
                        "labels": ["api", "stable"]
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    );
    let expected: u64 = (0..512).filter(|v| v % 3 == 0).sum();
    let options = CallOptions::default().with_payload_bytes(blob.len());
    let (start, start_wait) = watch::channel(false);
    let (open, processing) = watch::channel(false);
    let origin = Arc::new(OnceLock::<Instant>::new());
    let ready = Arc::new(AtomicUsize::new(0));
    let issued = Arc::new(AtomicUsize::new(0));
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::with_capacity(n);
    for _ in 0..n {
        let mut go = start_wait.clone();
        let mut gate = processing.clone();
        let ready = ready.clone();
        let issued = issued.clone();
        let origin = origin.clone();
        let handle = service.clone();
        let blob = blob.clone();
        let (live, peak) = (live.clone(), peak.clone());
        tasks.push(tokio::spawn(async move {
            ready.fetch_add(1, SeqCst);
            go.changed().await.unwrap();
            let work = handle.call_async_with(options, move |local, ctx| {
                Box::pin(async move {
                    let prior = local.fetch_add(1, SeqCst);
                    assert!(prior < if shared { width } else { 1 });
                    gate.wait_for(|v| *v).await.unwrap();
                    peak.fetch_max(live.fetch_add(1, SeqCst) + 1, SeqCst);
                    let records: Vec<Value> = serde_json::from_slice(&blob).unwrap();
                    let sum: u64 = records
                        .iter()
                        .filter(|r| r["enabled"] == true)
                        .map(|r| r["revision"].as_u64().unwrap())
                        .sum();
                    assert_eq!(sum, expected);
                    drop(records);
                    live.fetch_sub(1, SeqCst);
                    local.fetch_sub(1, SeqCst);
                    ctx.replica()
                })
            });
            let mut work = std::pin::pin!(work);
            std::future::poll_fn(|cx| {
                assert!(work.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            issued.fetch_add(1, SeqCst);
            let slot = work.await.unwrap();
            (slot, origin.get().unwrap().elapsed().as_micros() as u64)
        }));
    }
    while ready.load(SeqCst) != n {
        tokio::task::yield_now().await;
    }
    origin.set(Instant::now()).unwrap();
    start.send(true).unwrap();
    while issued.load(SeqCst) != n {
        tokio::task::yield_now().await;
    }
    let backlog = service.load().unwrap().unwrap();
    assert_eq!(backlog.running + backlog.queued, n);
    let mut expand_us = None;
    let mut shrink_us = None;
    if elastic && backlog.queued >= width {
        let begin = Instant::now();
        service.resize_replicas(max).await.unwrap();
        expand_us = Some(begin.elapsed().as_micros() as u64);
    }
    let ready = service.load().unwrap().unwrap().ready_replicas;
    open.send(true).unwrap();
    let mut samples = Vec::with_capacity(n);
    let mut counts = vec![0; width];
    for task in tasks {
        let (slot, elapsed) = task.await.unwrap();
        counts[slot] += 1;
        samples.push(elapsed);
    }
    let after_work = service.load().unwrap().unwrap();
    assert_eq!(
        after_work.running + after_work.queued + after_work.queued_bytes,
        0
    );
    assert_eq!(after_work.admitted, n as u64);
    assert_eq!(ready, if elastic { width } else { 1 });
    assert_eq!(counts.iter().filter(|v| **v > 0).count(), ready);
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 1);
    if elastic {
        let begin = Instant::now();
        service.resize_replicas(one).await.unwrap();
        shrink_us = Some(begin.elapsed().as_micros() as u64);
    }
    let back_to = service.load().unwrap().unwrap().ready_replicas;
    assert_eq!(back_to, 1);
    let after = stat();
    k.close_scope("app");
    assert_eq!(k.collect_retired(Duration::from_secs(5)).pending, 0);
    json!({"n":n,"idle":idle,"after":after,"width":width,"peak":peak.load(SeqCst),"ready":ready,
        "expand_us":expand_us,"shrink_us":shrink_us,"queued":backlog.queued,"back_to":back_to,
        "by_slot":counts,"samples":samples,"bytes":blob.len()})
}
