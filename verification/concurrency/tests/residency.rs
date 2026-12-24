//! Run repeated full queues in one process. No session, model or durable history.
#![cfg(all(feature = "scheduled", target_os = "linux"))]
use aios_kernel::{
    BlockingLimits, CallOptions, Concurrency, KernelBuilder, Manifest, QueueLimits, Replication,
    Service, ServiceHandle, ServiceId, ServiceSchedule,
};
use std::num::NonZeroUsize;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
    mpsc,
};
use std::time::Duration;
use tokio::sync::watch;

const CALLS: usize = 1000;
const WIDTH: usize = 4;
const BATCHES: usize = 1000;
const ONE: NonZeroUsize = NonZeroUsize::MIN;
const FOUR: NonZeroUsize = NonZeroUsize::new(WIDTH).unwrap();

struct Worker;
struct Handler(Arc<AtomicUsize>);
impl Drop for Handler {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}
impl Service for Worker {
    const ID: ServiceId = ServiceId {
        name: "test.worker",
        major: 1,
    };
    type Api = Handler;
}

fn sample(stage: &str, batch: usize) {
    let raw = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
    let rss = raw
        .lines()
        .find_map(|l| l.strip_prefix("Rss:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let threads = std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
        .filter(|name| name.trim() == "aios-blocking")
        .count();
    println!("sample,{stage},{batch},{rss},{threads}");
    if matches!(stage, "idle" | "start" | "closed") {
        assert_eq!(threads, 0);
    }
}

async fn blocking(k: &aios_kernel::Kernel, service: &ServiceHandle<Worker>, batch: usize) {
    let mut starts = Vec::new();
    let count = Arc::new(AtomicUsize::new(0));
    let receipts = service
        .call(|_, ctx| {
            (0..CALLS)
                .map(|id| {
                    let gate = (id < WIDTH).then(|| {
                        let (tx, rx) = mpsc::channel();
                        starts.push(tx);
                        rx
                    });
                    let data = vec![id; 128];
                    let count = count.clone();
                    ctx.spawn_blocking_tracked(
                        "decode",
                        std::mem::size_of_val(data.as_slice()),
                        move |_| {
                            if let Some(gate) = gate {
                                gate.recv_timeout(Duration::from_secs(10))?;
                            }
                            count.fetch_add(data.iter().sum::<usize>(), SeqCst);
                            Ok(())
                        },
                    )
                    .unwrap()
                })
                .collect::<Vec<_>>()
        })
        .unwrap();
    let load = k.blocking_load().unwrap();
    assert_eq!((load.running, load.queued), (WIDTH, CALLS - WIDTH));
    sample("blocked", batch);
    for gate in starts {
        gate.send(()).unwrap();
    }
    for receipt in receipts {
        receipt.await;
    }
    assert_eq!(count.load(SeqCst), 128 * CALLS * (CALLS - 1) / 2);
    let load = k.blocking_load().unwrap();
    assert_eq!(load.running + load.queued + load.queued_bytes, 0);
    assert_eq!(load.admitted, (batch * CALLS) as u64);
    let usage = k.scope_usage("qa").unwrap();
    assert_eq!(usage.queued_tasks + usage.managed_tasks, 0);
}

async fn elastic(service: &Arc<ServiceHandle<Worker>>, live: &AtomicUsize, batch: usize) {
    let (open, gate) = watch::channel(false);
    let mut replies = Vec::with_capacity(CALLS);
    for id in 0..CALLS {
        let service = service.clone();
        let mut gate = gate.clone();
        let data = vec![id; 128];
        let opts = CallOptions::default()
            .with_flow((id % 16) as u64)
            .with_payload_bytes(std::mem::size_of_val(data.as_slice()));
        replies.push(tokio::spawn(async move {
            service
                .call_async_with(opts, move |_, ctx| {
                    Box::pin(async move {
                        gate.wait_for(|v| *v).await.unwrap();
                        (ctx.replica(), data.iter().sum::<usize>())
                    })
                })
                .await
                .unwrap()
        }));
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while service.load().unwrap().unwrap().queued != CALLS - 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    service.resize_replicas(FOUR).await.unwrap();
    assert_eq!(live.load(SeqCst), WIDTH);
    let load = service.load().unwrap().unwrap();
    assert_eq!((load.running, load.queued), (WIDTH, CALLS - WIDTH));
    sample("expanded", batch);
    open.send(true).unwrap();
    let mut used = [false; WIDTH];
    for (id, reply) in replies.into_iter().enumerate() {
        let (index, sum) = reply.await.unwrap();
        assert_eq!(sum, 128 * id);
        used[index] = true;
    }
    assert!(used.iter().all(|v| *v));
    service.resize_replicas(ONE).await.unwrap();
    assert_eq!(live.load(SeqCst), 1);
    let load = service.load().unwrap().unwrap();
    assert_eq!(
        load.running + load.queued + load.queued_bytes + load.draining_replicas,
        0
    );
    assert_eq!(load.admitted, (batch * (CALLS + 1)) as u64);
}

async fn repeat() {
    let queue = QueueLimits::new(CALLS, 4 << 20).unwrap();
    let policy = ServiceSchedule::new(
        Concurrency::Single,
        Replication::Stateless,
        ONE,
        FOUR,
        queue,
    )
    .unwrap()
    .with_replica_range(ONE, FOUR)
    .unwrap();
    let mut builder = KernelBuilder::new();
    builder.blocking_pool(BlockingLimits::new(FOUR, queue));
    let live = Arc::new(AtomicUsize::new(0));
    let counter = live.clone();
    builder
        .register(
            Manifest::new("worker")
                .provides::<Worker>(0)
                .scheduled(policy),
            move |ctx| {
                let counter = counter.clone();
                ctx.publish_replicas::<Worker>(None, move |_| {
                    counter.fetch_add(1, SeqCst);
                    Ok(Box::new(Handler(counter.clone())))
                })
            },
        )
        .unwrap();
    let k = builder.build();
    k.commit(k.prepare("qa", &["worker"]).unwrap()).unwrap();
    let service = Arc::new(k.service::<Worker>("qa").unwrap());
    sample("start", 0);
    for batch in 1..=BATCHES {
        blocking(&k, &service, batch).await;
        elastic(&service, &live, batch).await;
        sample("drained", batch);
        if batch.is_multiple_of(100) {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            sample("idle", batch);
        }
    }
    drop(service);
    k.close_scope("qa");
    let report = k
        .collect_scope_retired("qa", Duration::from_secs(5))
        .unwrap();
    assert_eq!(report.pending, 0);
    assert!(
        report
            .cleaned
            .iter()
            .all(|r| r.failures.is_empty() && r.task_failures.is_empty())
    );
    assert_eq!(live.load(SeqCst), 0);
    sample("closed", BATCHES);
}

#[test]
#[ignore = "Linux RSS measurement, run explicitly in release mode"]
fn fixed_working_set() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(repeat());
}

// Force the exact same full-queue state each time. A fresh watch channel
// prevents accidental admission of work from an earlier batch.
async fn async_wave(k: &aios_kernel::Kernel, service: &ServiceHandle<Worker>, batch: usize) {
    use aios_kernel::{CallError, ScheduleError};
    let (open, gate) = watch::channel(false);
    let result = Arc::new(AtomicUsize::new(0));
    let receipts = service
        .call(|_, ctx| {
            let receipts = (0..CALLS)
                .map(|id| {
                    let result = result.clone();
                    let mut wait = gate.clone();
                    let data = vec![id; 128];
                    ctx.spawn_async_tracked(
                        "io",
                        std::mem::size_of_val(data.as_slice()),
                        move |_| {
                            Box::pin(async move {
                                wait.changed().await?;
                                result.fetch_add(data.iter().sum::<usize>(), SeqCst);
                                Ok(())
                            })
                        },
                    )
                    .unwrap()
                })
                .collect::<Vec<_>>();
            assert!(matches!(
                ctx.spawn_async_tracked("over", 1, |_| panic!("refused work ran")),
                Err(CallError::Scheduling(ScheduleError::QueueFull))
            ));
            receipts
        })
        .unwrap();
    let full = k.execution_load().unwrap();
    assert_eq!((full.active_async, full.queued_async), (64, CALLS - 64));
    assert_eq!(
        full.total.queued_bytes,
        (CALLS - 64) * 128 * size_of::<usize>()
    );
    // Cancel both waiting and in-flight jobs before making any I/O ready.
    let mut complete = Vec::with_capacity(CALLS);
    for (id, receipt) in receipts.into_iter().enumerate().rev() {
        if id.is_multiple_of(5) {
            receipt.cancel();
            receipt.await;
        } else {
            complete.push(receipt);
        }
    }
    open.send(true).unwrap();
    for receipt in complete {
        receipt.await;
    }
    let expected = (0..CALLS).filter(|i| !i.is_multiple_of(5)).sum::<usize>() * 128;
    assert_eq!(Arc::try_unwrap(result).unwrap().into_inner(), expected);
    let paths = k.execution_load().unwrap();
    let load = paths.total;
    assert_eq!(
        (
            paths.blocking_threads,
            paths.peak_blocking,
            paths.peak_async
        ),
        (0, 0, 64)
    );
    assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
    assert_eq!(
        (load.rejected, load.cancelled),
        (batch as u64, (batch * CALLS / 5) as u64)
    );
    assert_eq!(k.scope_usage("qa").unwrap().managed_tasks, 0);
}

#[test]
fn async_queue_recovers_from_repeated_overload_and_cancellation() {
    let rounds: usize = std::env::var("AIOS_ASYNC_WAVES")
        .map(|s| s.parse().unwrap())
        .unwrap_or(3);
    assert!(rounds > 0);
    let io = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(FOUR.get())
        .enable_time()
        .build()
        .unwrap();
    let exec = io.handle().clone();
    let mut b = KernelBuilder::new();
    let queue = QueueLimits::new(CALLS - 64, 4 << 20).unwrap();
    b.blocking_pool(BlockingLimits::new(ONE, queue).with_async_concurrency(64.try_into().unwrap()))
        .async_task_executor(move |f| drop(exec.spawn(f)));
    let live = Arc::new(AtomicUsize::new(1));
    let counter = live.clone();
    b.register(Manifest::new("worker").provides::<Worker>(0), move |ctx| {
        ctx.provide::<Worker>(Box::new(Handler(counter.clone())))
    })
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("qa", &["worker"]).unwrap()).unwrap();
    let service = k.service::<Worker>("qa").unwrap();
    io.block_on(async {
        for batch in 1..=rounds {
            tokio::time::timeout(Duration::from_secs(10), async_wave(&k, &service, batch))
                .await
                .unwrap();
            if batch == 1 || batch.is_multiple_of(100) || batch == rounds {
                sample("async-drained", batch);
            }
        }
    });
    k.close_scope("qa");
    let report = k
        .collect_scope_retired("qa", Duration::from_secs(5))
        .unwrap();
    assert_eq!(report.pending, 0);
    assert!(
        report
            .cleaned
            .iter()
            .all(|r| r.failures.is_empty() && r.task_failures.is_empty())
    );
    assert_eq!(live.load(SeqCst), 0);
    sample("async-closed", rounds);
}
