//! Focused queue comparison. Reuses the original StatsTool::execute and
//! input. No gateway, Agent Loop, sessions, model, artificial sleep or IPC.
//! All three alternatives use the same four-worker harness.
use agentcore::Tool;
use aios_kernel::transport::{DispatchQueue, RequestQueue};
use aios_kernel::{
    Concurrency, KernelBuilder, Manifest, QueueLimits, Replication, Service, ServiceId,
    ServiceSchedule,
};
use instance_check::{StatsTool, proc_cpu};
use serde_json::json;
use std::num::NonZeroUsize;
use std::sync::{Arc, Barrier, Condvar, Mutex, OnceLock};
use std::time::Instant;

const G: usize = 4;
const N: usize = 1000;
const TARGETS: [&str; 16] = [
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
];
fn n(v: usize) -> NonZeroUsize {
    NonZeroUsize::new(v).unwrap()
}

struct Reader;
impl Service for Reader {
    const ID: ServiceId = ServiceId {
        name: "probe.trace",
        major: 1,
    };
    type Api = Arc<StatsTool>;
}

#[derive(Debug, Copy, Clone)]
struct Job {
    target: usize,
    id: usize,
}
enum Waiting {
    Old(RequestQueue<usize, Job>),
    New(DispatchQueue<usize, Job>),
}
struct Host {
    q: Waiting,
    busy: [usize; 16],
    left: usize,
    local: usize,
    submitted: usize,
    refills: Vec<(usize, u64)>,
}
impl Host {
    fn enqueue(&mut self, job: Job) {
        let size = std::mem::size_of::<Job>();
        match &mut self.q {
            Waiting::Old(q) => q.try_push(job.target, size, job).unwrap(),
            Waiting::New(q) => {
                q.try_push(
                    job.target,
                    n(self.local),
                    self.busy[job.target] < self.local,
                    size,
                    job,
                )
                .unwrap();
            }
        }
        self.left += 1;
        self.submitted += 1;
    }
    fn next(&mut self) -> Option<Job> {
        let job = match &mut self.q {
            Waiting::Old(q) => {
                let target = q.next_eligible(|&t| self.busy[t] < self.local)?.target;
                q.take(&target)?
            }
            Waiting::New(q) => q.take_ready()?,
        };
        let t = job.target;
        self.busy[t] += 1;
        assert!(self.busy[t] <= self.local);
        if self.busy[t] == self.local
            && let Waiting::New(q) = &mut self.q
        {
            q.set_ready(&t, false);
        }
        self.left -= 1;
        Some(job)
    }
    fn finish(&mut self, t: usize) {
        self.busy[t] -= 1;
        if let Waiting::New(q) = &mut self.q {
            q.set_ready(&t, true);
        }
    }
}

fn percentile(times: &[u64], pct: usize) -> f64 {
    if times.is_empty() {
        return 0.;
    }
    let mut values = times.to_vec();
    values.sort_unstable();
    values[(values.len() * pct).div_ceil(100) - 1] as f64 / 1e6
}

fn main() {
    let mut args = std::env::args().skip(1);
    let layout = args.next().unwrap();
    let policy = args.next().unwrap();
    let (targets, local) = match layout.as_str() {
        "single" => (1, G),
        "skew" | "refill" => (16, 1),
        _ => panic!("expected single, skew or refill"),
    };
    let count = if layout == "refill" { 2 * N } else { N };
    let bytes = N * std::mem::size_of::<Job>();
    let q = match policy.as_str() {
        "old" => Waiting::Old(RequestQueue::new(N, bytes)),
        "new" => Waiting::New(DispatchQueue::new(n(G), N, bytes)),
        "balanced" => Waiting::New(DispatchQueue::balanced(n(G), N, bytes)),
        _ => panic!("expected old, new or balanced"),
    };
    let mut builder = KernelBuilder::new();
    builder.kernel_call_limit(n(G));
    for &name in &TARGETS[..targets] {
        let schedule = ServiceSchedule::new(
            Concurrency::Limited(n(local)),
            Replication::Singleton,
            n(1),
            n(local),
            QueueLimits::NONE,
        )
        .unwrap();
        builder
            .register(
                Manifest::new(name)
                    .provides_named::<Reader>(name, 0)
                    .scheduled(schedule),
                move |ctx| {
                    ctx.provide_named::<Reader>(name, Box::new(Arc::new(StatsTool::new(N, false))))
                },
            )
            .unwrap();
    }
    let kernel = builder.build();
    kernel
        .commit(kernel.prepare("bench", &TARGETS[..targets]).unwrap())
        .unwrap();
    let handles: Vec<_> = TARGETS[..targets]
        .iter()
        .map(|name| kernel.service_named::<Reader>("bench", name).unwrap())
        .collect();
    let jobs: Vec<_> = (0..count)
        .map(|id| Job {
            id,
            target: if id < 800 {
                id % targets
            } else if id < N || (id - N).is_multiple_of(G) {
                0
            } else {
                (id - N) / G % 5 * 3 + (id - N) % G
            },
        })
        .collect();
    let host = Mutex::new(Host {
        q,
        busy: [0; 16],
        left: 0,
        local,
        submitted: 0,
        refills: Vec::with_capacity(count - N),
    });
    let changed = Condvar::new();
    let ready = Barrier::new(G + 1);
    let start = Barrier::new(G + 1);
    let times: Vec<OnceLock<(u64, u64)>> = (0..count).map(|_| OnceLock::new()).collect();
    let origin = OnceLock::<Instant>::new();
    let cpu = std::thread::scope(|scope| {
        for _ in 0..G {
            scope.spawn(|| {
                ready.wait();
                start.wait();
                loop {
                    let job = {
                        let mut s = host.lock().unwrap();
                        loop {
                            if s.left == 0 {
                                return;
                            }
                            if let Some(j) = s.next() {
                                if s.left == 0 {
                                    changed.notify_all();
                                }
                                break j;
                            }
                            s = changed.wait(s).unwrap();
                        }
                    };
                    let entered = origin.get().unwrap().elapsed().as_nanos() as u64;
                    let out = handles[job.target]
                        .call(|tool, _| tool.execute(&json!({"request":job.id})))
                        .unwrap()
                        .unwrap();
                    assert_eq!(out, StatsTool::expect(job.id));
                    times[job.id]
                        .set((entered, origin.get().unwrap().elapsed().as_nanos() as u64))
                        .unwrap();
                    let mut s = host.lock().unwrap();
                    s.finish(job.target);
                    // Closed workload. Every returned slot admits exactly one
                    // new request until the second cohort is fully submitted.
                    if let Some(&next) = jobs.get(s.submitted) {
                        s.refills
                            .push((job.id, origin.get().unwrap().elapsed().as_nanos() as u64));
                        s.enqueue(next);
                    }
                    changed.notify_one();
                }
            });
        }
        ready.wait();
        let cpu = proc_cpu();
        origin.set(Instant::now()).unwrap();
        {
            let mut s = host.lock().unwrap();
            for &job in &jobs[..N] {
                s.enqueue(job);
            }
        }
        start.wait();
        cpu
    });
    let cpu_ms = (proc_cpu() - cpu) as f64 / 1e6;
    let peak = instance_check::snapshot()["VmHWM"].as_u64().unwrap();
    let intervals: Vec<_> = times.into_iter().map(|x| x.into_inner().unwrap()).collect();
    let elapsed: Vec<_> = intervals.iter().map(|&(_, end)| end).collect();
    let occupied = intervals
        .iter()
        .map(|&(start, end)| end - start)
        .sum::<u64>();
    let span = *elapsed.iter().max().unwrap();
    let hot: Vec<_> = jobs[..N]
        .iter()
        .filter(|j| j.target == 0)
        .map(|j| elapsed[j.id])
        .collect();
    let light: Vec<_> = jobs[..N]
        .iter()
        .filter(|j| j.target != 0)
        .map(|j| elapsed[j.id])
        .collect();
    let state = host.into_inner().unwrap();
    assert_eq!(state.busy, [0; 16]);
    assert_eq!((state.left, state.submitted), (0, count));
    assert_eq!(state.refills.len(), count - N);
    for (i, h) in handles.iter().enumerate() {
        let load = h.load().unwrap().unwrap();
        assert_eq!(
            load.admitted,
            jobs.iter().filter(|job| job.target == i).count() as u64
        );
        assert_eq!((load.running, load.queued, load.rejected), (0, 0, 0));
    }
    println!(
        "{}",
        json!({"layout":layout,"policy":policy,"completed":elapsed.len(),
      "p50_ms":percentile(&elapsed[..N],50),"p95_ms":percentile(&elapsed[..N],95),
      "initial_last_ms":percentile(&elapsed[..N],100),
      "last_ms":percentile(&elapsed,100),"other_p95_ms":percentile(&light,95),
      "target0_p95_ms":percentile(&hot,95),"other_last_ms":percentile(&light,100),
      "cpu_ms":cpu_ms, "peak_kib":peak,
      "avg_occupied":occupied as f64/span as f64, "service_ms":occupied as f64/1e6,
      "free_ms":(G as u64 * span - occupied) as f64 / 1e6,
      "intervals_ns":intervals,"refills":state.refills})
    );
}
