//! Compare the unmodified per-service selector and joint admission in the
//! same binary over the same physical workers, input and real StatsTool.
use agentcore::Tool;
use aios_kernel::{
    Concurrency, ExecutionLanes, KernelBuilder, Manifest, QueueLimits, Replication, Service,
    ServiceId, ServiceSchedule,
};
use instance_check::{StatsTool, proc_cpu};
use serde_json::json;
use std::num::NonZeroUsize;
use std::sync::{Arc, mpsc};
use std::time::Instant;
use tokio::sync::oneshot;

const N: usize = 1000;
const WORKERS: usize = 4;
struct Run;
impl Service for Run {
    const ID: ServiceId = ServiceId {
        name: "joint.stats",
        major: 1,
    };
    type Api = usize;
}
fn n(x: usize) -> NonZeroUsize {
    NonZeroUsize::new(x).unwrap()
}

use aios_kernel::{CallError, CallOptions};
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

const IDS: [&str; 16] = [
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
];
struct Job {
    id: usize,
    reply: oneshot::Sender<(usize, u64, u64, u64)>,
}

struct Notify(usize, mpsc::Sender<usize>);
impl Wake for Notify {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref()
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.1.send(self.0).unwrap()
    }
}

fn target(i: usize, single: bool) -> usize {
    if single {
        0
    } else if i < 800 {
        i % 16
    } else if i < N || (i - N).is_multiple_of(4) {
        0
    } else {
        ((i - N) / 4 % 5) * 3 + (i - N) % 4
    }
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let case = args[1].as_str();
    let joint = match args[2].as_str() {
        "current" => false,
        "joint" => true,
        _ => panic!(),
    };
    assert!(matches!(
        case,
        "single" | "flex" | "fixed" | "shared" | "spare" | "even" | "concentrated"
    ));
    let count: usize = args[3].parse().unwrap();
    assert!(count == N || count == 2 * N);
    let single = case == "single";
    let mut builder = KernelBuilder::new();
    let names = &IDS[..if single { 1 } else { IDS.len() }];
    let lanes = ExecutionLanes::new([n(1); WORKERS]).unwrap();
    for (i, &name) in names.iter().enumerate() {
        // Each service has the same total admission limit in both runs.
        // "fixed": the largest stream only has access to worker 0.
        // "shared": every replica ultimately uses the same downstream.
        let mapping: &'static [usize] = match case {
            "fixed" if i == 0 => &[0],
            "even" | "spare" | "concentrated" if i > 0 => {
                // Only the hot service is interchangeable. Keep four workers
                // throughout. The 15 singleton neighbours use 4, 3 or 2.
                let width = match case {
                    "even" => 4,
                    "spare" => 3,
                    _ => 2,
                };
                const ONE: [[usize; 1]; 4] = [[0], [1], [2], [3]];
                &ONE[(i - 1) % width]
            }
            "shared" => &[0, 0, 0, 0],
            _ => &[0, 1, 2, 3],
        };
        let schedule = ServiceSchedule::new(
            Concurrency::Single,
            if mapping.len() == 1 {
                Replication::Singleton
            } else {
                Replication::Stateless
            },
            n(mapping.len()),
            n(if single { 4 } else { 1 }),
            QueueLimits::new(N, N * 16).unwrap(),
        )
        .unwrap();
        builder
            .register(
                Manifest::new(name)
                    .provides_named::<Run>(name, 0)
                    .scheduled(schedule),
                move |ctx| {
                    ctx.provide_factory::<Run>(Some(name), move |s| Ok(Box::new(mapping[s])))
                },
            )
            .unwrap();
        if joint {
            builder.service_lanes(name, &lanes, mapping).unwrap();
        }
    }
    let k = builder.build();
    k.commit(k.prepare("trace", names).unwrap()).unwrap();
    let handles: Vec<_> = names
        .iter()
        .map(|&key| k.service_named::<Run>("trace", key).unwrap())
        .collect();
    let tool = Arc::new(StatsTool::new(count, false));
    let ready = Arc::new(std::sync::Barrier::new(WORKERS + 1));
    let epoch = Arc::new(OnceLock::<Instant>::new());
    let mut workers = Vec::new();
    let mut outputs = Vec::new();
    for _ in 0..WORKERS {
        let (tx, rx) = mpsc::sync_channel::<Job>(N);
        outputs.push(tx);
        let (tool, ready, epoch) = (tool.clone(), ready.clone(), epoch.clone());
        workers.push(std::thread::spawn(move || {
            ready.wait();
            for Job { id, reply } in rx {
                let clock = epoch.get().unwrap();
                let before = clock.elapsed().as_nanos() as u64;
                let cpu = instance_check::cpu(libc::CLOCK_THREAD_CPUTIME_ID);
                let result = tool.execute(&json!({"request":id})).unwrap();
                assert_eq!(result, StatsTool::expect(id));
                let cost = instance_check::cpu(libc::CLOCK_THREAD_CPUTIME_ID) - cpu;
                let after = clock.elapsed().as_nanos() as u64;
                reply.send((id, before, after, cost)).unwrap();
            }
        }));
    }
    ready.wait();
    let outputs = Arc::new(outputs);
    let (tx, rx) = mpsc::channel();
    let wakers: Vec<_> = (0..count)
        .map(|i| Waker::from(Arc::new(Notify(i, tx.clone()))))
        .collect();
    type Reply = Result<(usize, u64, u64, u64, u64), CallError>;
    type Call<'a> = Pin<Box<dyn Future<Output = Reply> + 'a>>;
    let mut calls: Vec<Option<Call<'_>>> = (0..count)
        .map(|id| {
            let outputs = outputs.clone();
            let epoch = epoch.clone();
            let service = &handles[target(id, single)];
            let f: Call<'_> = Box::pin(service.call_async_with(
                CallOptions::default().with_payload_bytes(16),
                move |&lane, _| {
                    Box::pin(async move {
                        let (reply, receipt) = oneshot::channel();
                        let send = epoch.get().unwrap().elapsed().as_nanos() as u64;
                        outputs[lane]
                            .try_send(Job { id, reply })
                            .expect("bounded physical worker");
                        let (returned, start, finish, cost) = receipt.await.unwrap();
                        assert_eq!(returned, id);
                        (lane, send, start, finish, cost)
                    })
                },
            ));
            Some(f)
        })
        .collect();
    let mut times = vec![[0_u64; 7]; count];
    let mut costs = vec![0_u64; count];
    let mut first = 0;
    let mut submitted = N;
    let mut done = 0;
    let mut notifications = 0;
    let startup = instance_check::snapshot();
    let cpu = proc_cpu();
    let start = Instant::now();
    epoch.set(start).unwrap();
    while done < count {
        let i = if first < submitted {
            let n = first;
            first += 1;
            n
        } else {
            notifications += 1;
            rx.recv_timeout(Duration::from_secs(20))
                .expect("no progress")
        };
        let Some(call) = &mut calls[i] else { continue };
        let mut context = Context::from_waker(&wakers[i]);
        if let Poll::Ready(result) = call.as_mut().poll(&mut context) {
            let (lane, send, b, e, cost) = result.unwrap();
            costs[i] = cost;
            let end = start.elapsed().as_nanos() as u64;
            times[i] = [
                times[i][0],
                send,
                b,
                e,
                end,
                target(i, single) as u64,
                lane as u64,
            ];
            calls[i] = None;
            done += 1;
            if submitted < count {
                times[submitted][0] = start.elapsed().as_nanos() as u64;
                submitted += 1;
            }
        }
    }
    let elapsed_cpu = proc_cpu() - cpu;
    let peak = instance_check::snapshot();
    let mut admitted = 0;
    for h in &handles {
        let load = h.load().unwrap().unwrap();
        assert_eq!(
            (
                load.queued,
                load.running,
                load.rejected,
                load.cancelled,
                load.queued_bytes
            ),
            (0, 0, 0, 0, 0)
        );
        admitted += load.admitted;
    }
    assert_eq!(admitted, count as u64);
    for lane in 0..WORKERS {
        assert_eq!(lanes.in_flight(lane), Some(0))
    }
    drop(calls);
    drop(outputs);
    for worker in workers {
        worker.join().unwrap();
    }
    println!(
        "{}",
        json!({"mode":args[2],"layout":case,"n":count,"workers":WORKERS,"notifications":notifications,
        "cpu_ns":elapsed_cpu,"rss_kib":peak["VmRSS"],"peak_kib":peak["VmHWM"],"threads":startup["Threads"],
        "initial_kib":startup["VmRSS"],"completed":admitted,"times":times,"worker_cpu_ns":costs})
    );
}
