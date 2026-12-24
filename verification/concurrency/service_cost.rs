//! Observe the public call path on a compiled kernel, without plugin work.
//! Identical source can be compiled against an earlier kernel. Never infer
//! a user-visible latency or a sustainable request rate from this probe.
use aios_kernel::{
    CallOptions, Concurrency, Kernel, KernelBuilder, Manifest, QueueLimits, Replication, Service,
    ServiceHandle, ServiceId, ServiceSchedule,
};
use std::future::{Future, pending};
use std::hint::black_box;
use std::num::NonZeroUsize;
use std::task::{Context, Waker};
use std::time::Instant;

struct Port;
impl Service for Port {
    const ID: ServiceId = ServiceId {
        name: "probe.port",
        major: 1,
    };
    type Api = usize;
}
fn n(x: usize) -> NonZeroUsize {
    NonZeroUsize::new(x).unwrap()
}

fn setup(r: usize, per: usize) -> (Kernel, ServiceHandle<Port>) {
    let schedule = ServiceSchedule::new(
        Concurrency::Limited(n(per)),
        if r == 1 {
            Replication::Singleton
        } else {
            Replication::Stateless
        },
        n(r),
        n(per * r),
        QueueLimits::new(4096, 4096).unwrap(),
    )
    .unwrap();
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("p").provides::<Port>(0).scheduled(schedule),
        |ctx| ctx.provide_factory::<Port>(None, |i| Ok(Box::new(i))),
    )
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let handle = k.service::<Port>("app").unwrap();
    (k, handle)
}

fn main() {
    println!("operation,size,ns_per_call");
    for (r, per) in [
        (1, 1),
        (2, 1),
        (4, 1),
        (16, 1),
        (64, 1),
        (256, 1),
        (1024, 1),
        (4, 4),
        (64, 4),
        (256, 4),
        (1024, 4),
    ] {
        let (_k, h) = setup(r, per);
        let call = || {
            black_box(
                h.call(|v, c| {
                    assert_eq!(*v, c.replica());
                    *v
                })
                .unwrap(),
            )
        };
        for _ in 0..1000 {
            call();
        }
        let start = Instant::now();
        for _ in 0..20000 {
            call();
        }
        let cost = start.elapsed().as_nanos() as f64 / 20000.;
        let name = if per == 1 { "serial" } else { "multiplex" };
        println!("{name},{r},{cost:.3}");
    }
    let (_k, h) = setup(1, 1);
    let mut cx = Context::from_waker(Waker::noop());
    let mut active = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(active.as_mut().poll(&mut cx).is_pending());
    for depth in [32, 1000, 4096] {
        let mut elapsed = 0;
        let mut cancels = 0;
        let reps = 8192 / depth;
        let mut waiting = Vec::with_capacity(depth);
        for _ in 0..reps {
            let start = Instant::now();
            for _ in 0..depth {
                let mut f = Box::pin(h.call_async_with::<()>(
                    CallOptions::default().with_payload_bytes(1),
                    |_, _| panic!("busy port"),
                ));
                assert!(f.as_mut().poll(&mut cx).is_pending());
                waiting.push(f);
            }
            let now = Instant::now();
            while let Some(f) = waiting.pop() {
                drop(f);
            }
            cancels += now.elapsed().as_nanos();
            elapsed += start.elapsed().as_nanos();
            let state = h.load().unwrap().unwrap();
            assert_eq!((state.running, state.queued, state.queued_bytes), (1, 0, 0));
        }
        println!(
            "queue_and_cancel,{depth},{:.3}",
            elapsed as f64 / (depth * reps) as f64
        );
        println!(
            "cancel_only,{depth},{:.3}",
            cancels as f64 / (depth * reps) as f64
        );
    }
}
