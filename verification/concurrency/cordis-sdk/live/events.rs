//! Source-identical native probe for both archives. Exactly one subscriber
//! matches each event. Other live components subscribe to a different topic.
use aios_kernel::{
    ComponentEvents, Concurrency, KernelBuilder, Manifest, QueueLimits, Replication, Service,
    ServiceId, ServiceSchedule, Topic, TopicId,
};
use std::{
    num::NonZeroUsize,
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Instant,
};

struct Pulse;
struct Background;
impl Topic for Pulse {
    const ID: TopicId = TopicId {
        name: "sample",
        major: 1,
    };
    type Payload = usize;
}
impl Topic for Background {
    const ID: TopicId = TopicId {
        name: "background",
        major: 1,
    };
    type Payload = usize;
}
struct Source;
impl Service for Source {
    const ID: ServiceId = ServiceId {
        name: "source",
        major: 1,
    };
    type Api = ComponentEvents;
}
fn argument(i: usize) -> usize {
    std::env::args().nth(i).unwrap().parse().unwrap()
}
fn main() {
    let (listeners, threads, per_thread) = (argument(1), argument(2), argument(3));
    assert!(
        (1..=4096).contains(&listeners)
            && (1..=8).contains(&threads)
            && (1..=1_000_000).contains(&per_thread)
    );
    let hits = Arc::new(AtomicUsize::new(0));
    let mut b = KernelBuilder::with_service_channels();
    b.register(
        Manifest::new("source")
            .emits::<Pulse>()
            .provides::<Source>(0),
        |c| c.publish::<Source>(Box::new(c.events())),
    )
    .unwrap();
    let mut ids = vec!["source"];
    let limit = NonZeroUsize::new(threads).unwrap();
    let policy = ServiceSchedule::new(
        Concurrency::Limited(limit),
        Replication::Singleton,
        NonZeroUsize::MIN,
        limit,
        QueueLimits::NONE,
    )
    .unwrap();
    let counter = hits.clone();
    b.register(
        Manifest::new("watch").observes::<Pulse>().scheduled(policy),
        move |c| {
            let count = counter.clone();
            c.on::<Pulse>(move |value| {
                count.fetch_add(*value, Ordering::Relaxed);
                Ok(())
            })?;
            Ok(())
        },
    )
    .unwrap();
    ids.push("watch");
    for i in 1..listeners {
        // Static component ids live exactly as long as this one-shot executable.
        let id: &'static str = Box::leak(format!("other-{i}").into_boxed_str());
        b.register(Manifest::new(id).observes::<Background>(), |c| {
            c.on::<Background>(|_| panic!("unrelated topic was delivered"))?;
            Ok(())
        })
        .unwrap();
        ids.push(id);
    }
    let k = b.build();
    k.commit(k.prepare("scope", &ids).unwrap()).unwrap();
    let emit = k
        .service::<Source>("scope")
        .unwrap()
        .call(|s, _| s.clone())
        .unwrap();
    let cold = Instant::now();
    emit.emit::<Pulse>(&1).unwrap();
    let first_ns = cold.elapsed().as_nanos();
    let ready = Barrier::new(threads + 1);
    let start = Barrier::new(threads + 1);
    let end = Barrier::new(threads + 1);
    let elapsed = thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                ready.wait();
                start.wait();
                for _ in 0..per_thread {
                    emit.emit::<Pulse>(&1).unwrap();
                }
                end.wait();
            });
        }
        ready.wait();
        let began = Instant::now();
        start.wait();
        end.wait();
        began.elapsed()
    });
    let total = threads * per_thread;
    assert_eq!(hits.load(Ordering::Relaxed), total + 1);
    println!(
        "{}",
        serde_json::json!({"listeners":listeners,"threads":threads,"delivered":total,"firstNs":first_ns,
        "elapsedMs":elapsed.as_secs_f64()*1000.0, "eventsPerSecond":total as f64/elapsed.as_secs_f64()})
    );
}
