//! Deterministic public API differential test for sticky service scheduling.
//! Compile this file against each kernel and compare stdout byte for byte.
//! A cancelled reservation is deliberately not polled before being dropped.
#![forbid(unsafe_code)]
use aios_kernel::{
    CallError, CallOptions, Concurrency, KernelBuilder, Manifest, QueueLimits, Replication,
    Service, ServiceId, ServiceSchedule, Target,
};
use std::future::{Future, pending};
use std::io::{BufWriter, Write, stdout};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::task::{Context, Wake, Waker};

struct Handler;
impl Service for Handler {
    type Api = usize;
    const ID: ServiceId = ServiceId {
        name: "trace",
        major: 1,
    };
}

struct Signal {
    ready: AtomicBool,
    lane: AtomicUsize,
}
impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.ready.store(true, Relaxed);
    }
}
struct Call<'a> {
    key: usize,
    ticket: usize,
    signal: Arc<Signal>,
    future: Pin<Box<dyn Future<Output = Result<(), CallError>> + 'a>>,
}

impl Call<'_> {
    fn poll(&mut self, out: &mut impl Write) {
        self.signal.ready.store(false, Relaxed);
        let w = Waker::from(self.signal.clone());
        assert!(
            self.future
                .as_mut()
                .poll(&mut Context::from_waker(&w))
                .is_pending()
        );
        let slot = self.signal.lane.load(Relaxed);
        if slot != NONE {
            writeln!(out, "+{} {} {}", self.ticket, self.key, slot).unwrap();
        }
    }
}
const NONE: usize = usize::MAX;

fn trace(n: usize, width: usize, cap: usize, out: &mut impl Write) {
    let nz = |x| NonZeroUsize::new(x).unwrap();
    let policy = ServiceSchedule::new(
        Concurrency::Limited(nz(width)),
        Replication::Keyed,
        nz(n),
        nz(cap),
        QueueLimits::new(2048, 32768).unwrap(),
    )
    .unwrap();
    let mut b = KernelBuilder::with_service_channels();
    b.register(
        Manifest::new("p").provides::<Handler>(0).scheduled(policy),
        |c| c.provide_factory::<Handler>(None, |i| Ok(Box::new(i))),
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["p"])).unwrap();
    let h = k.service::<Handler>("s").unwrap();
    let keys: Vec<_> = (0..(3 * n + 19)).map(|_| h.open_route().unwrap()).collect();
    let mut bound = vec![NONE; keys.len()];
    let mut jobs: Vec<Call<'_>> = Vec::new();
    let mut counts = vec![0; n];
    let mut seed = 0xbadb00bu64;
    let mut pick = |len| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as usize % len
    };
    writeln!(out, "pool {n} {width} {cap}").unwrap();
    let mut next = 0;
    let mut step = 0;
    while step < 4096 || !jobs.is_empty() {
        step += 1;
        let max_waiting = 3 * n + 16;
        if step <= 4096 && (jobs.is_empty() || jobs.len() < max_waiting && pick(100) < 55) {
            let key = if pick(4) == 0 { 0 } else { pick(keys.len()) };
            let o = CallOptions::default()
                .with_route(&keys[key])
                .with_flow(1 + pick(11) as u64)
                .with_payload_bytes(8);
            next += 1;
            let signal = Arc::new(Signal {
                ready: AtomicBool::new(false),
                lane: AtomicUsize::new(NONE),
            });
            let seen = signal.clone();
            let mut job = Call {
                key,
                ticket: next,
                signal,
                future: Box::pin(h.call_async_with::<()>(o, move |slot, c| {
                    assert_eq!(*slot, c.replica());
                    assert_eq!(seen.lane.swap(*slot, Relaxed), NONE);
                    Box::pin(pending())
                })),
            };
            job.poll(out);
            jobs.push(job);
        } else {
            let i = pick(jobs.len());
            let j = jobs.swap_remove(i);
            writeln!(out, "-{} {}", j.ticket, j.signal.ready.load(Relaxed)).unwrap();
            drop(j);
        }
        // Delay some wakes, allowing their turns to be cancelled or followed
        // by another arrival. Poll only those that actually received a wake.
        for j in &mut jobs {
            if j.signal.ready.load(Relaxed) {
                writeln!(out, "reserved {}", j.ticket).unwrap();
                if pick(3) != 0 {
                    j.poll(out);
                }
            }
        }
        // A lane remains pinned for the whole key lifetime. No call may pass
        // a still-live earlier request of its key, even after a cell is reused.
        let mut active = 0;
        let mut reservations = 0;
        counts.fill(0);
        let mut first = vec![NONE; keys.len()];
        for j in &jobs {
            first[j.key] = first[j.key].min(j.ticket);
        }
        for j in &jobs {
            let slot = j.signal.lane.load(Relaxed);
            if slot != NONE {
                assert_eq!(first[j.key], j.ticket);
                if bound[j.key] == NONE {
                    bound[j.key] = slot;
                }
                assert_eq!(bound[j.key], slot);
                counts[slot] += 1;
                assert!(counts[slot] <= width);
                active += 1;
            } else if j.signal.ready.load(Relaxed) {
                assert_eq!(first[j.key], j.ticket);
                reservations += 1;
            }
        }
        let l = h.load().unwrap().unwrap();
        assert_eq!(l.running, active + reservations);
        assert_eq!(l.queued + l.running, jobs.len());
        assert_eq!(l.queued_bytes, l.queued * 8);
        assert!(l.peak_running <= cap && l.rejected == 0);
        writeln!(
            out,
            "{} {} {} {}",
            l.running, l.queued, l.admitted, l.cancelled
        )
        .unwrap();
    }
    writeln!(out, "bindings {bound:?}").unwrap();
}
fn main() {
    let mut out = BufWriter::new(stdout().lock());
    for n in [1, 2, 3, 7, 8, 31, 32, 33, 63, 64, 65, 93, 128] {
        for width in [1, 3] {
            for cap in [1, (n * width) / 2 + 1, n * width] {
                trace(n, width, cap, &mut out);
            }
        }
    }
    out.flush().unwrap();
}
