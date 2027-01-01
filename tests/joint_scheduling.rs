#![cfg(feature = "joint-scheduling")]
//! Deterministic checks at the public service boundary, no sleeps.
use kernel::{
    CallError, Concurrency, ExecutionLanes, Kernel, KernelBuilder, Manifest, QueueLimits,
    Replication, ScheduleError, Service, ServiceHandle, ServiceId, ServiceSchedule, Target,
};
use std::future::{Future, pending};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};

fn n(x: usize) -> NonZeroUsize {
    NonZeroUsize::new(x).unwrap()
}

struct Work;
impl Service for Work {
    const ID: ServiceId = ServiceId {
        name: "work",
        major: 1,
    };
    type Api = usize;
}
type Handle = ServiceHandle<Work>;
const IDS: [&str; 4] = ["fixed-a", "fixed-b", "both", "also-a"];

fn register(b: &mut KernelBuilder, id: &'static str, count: usize) {
    let policy = ServiceSchedule::new(
        Concurrency::Single,
        if count == 1 {
            Replication::Singleton
        } else {
            Replication::Stateless
        },
        n(count),
        n(count),
        QueueLimits::new(1024, 4096).unwrap(),
    )
    .unwrap();
    b.register(
        Manifest::new(id)
            .provides_named::<Work>(id, 0)
            .scheduled(policy),
        move |ctx| ctx.provide_factory::<Work>(Some(id), |i| Ok(Box::new(i))),
    )
    .unwrap();
}

fn setup(joint: bool) -> (Kernel, ExecutionLanes, [Handle; 4]) {
    let group = ExecutionLanes::new([n(1), n(1)]).unwrap();
    let mut b = KernelBuilder::new();
    for (name, mapping) in IDS.into_iter().zip([&[0][..], &[1], &[0, 1], &[0]]) {
        register(&mut b, name, mapping.len());
        if joint {
            b.service_lanes(name, &group, mapping).unwrap();
        }
    }
    let k = b.build();
    k.set_target("s", Target::from_ids(&IDS)).unwrap();
    let hs = IDS.map(|id| k.service_named::<Work>("s", id).unwrap());
    (k, group, hs)
}

fn poll<T: Future + ?Sized>(f: &mut Pin<Box<T>>) -> Poll<T::Output> {
    f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
}
// A scoped thread may drop this suspended call. Check Send at the
// point of construction, independently of the thread's closure type.
fn hold(h: &Handle) -> Pin<Box<impl Future<Output = Result<(), CallError>> + Send + '_>> {
    let mut p = Box::pin(h.call_async(|_, _| Box::pin(pending())));
    assert!(poll(&mut p).is_pending());
    p
}
fn submit(h: &Handle) -> Pin<Box<impl Future<Output = Result<usize, CallError>> + '_>> {
    Box::pin(h.call_async(|v, c| {
        Box::pin(async move {
            assert_eq!(*v, c.replica());
            *v
        })
    }))
}
fn get(h: &Handle) -> Result<usize, CallError> {
    h.call(|v, _| *v)
}
fn busy() -> CallError {
    CallError::Scheduling(ScheduleError::Busy)
}

#[test]
fn default_selector_and_joint_selector_see_the_same_first_busy_downstream() {
    for joint in [false, true] {
        let (_k, g, [a, _, both, _]) = setup(joint);
        let locked = hold(&a);
        assert_eq!(get(&both), Ok(usize::from(joint)));
        assert_eq!(g.in_flight(0), Some(usize::from(joint)));
        assert_eq!(g.in_flight(1), Some(0));
        drop(locked);
        assert_eq!(g.in_flight(0), Some(0));
    }
}

#[test]
fn no_provider_hold_while_all_lanes_busy_and_grant_can_be_cancelled() {
    let (_k, g, [a, b, both, other]) = setup(true);
    let first = hold(&a);
    let second = hold(&b);
    assert_eq!(get(&both), Err(busy()));
    let mut pending_a = submit(&both);
    let mut pending_b = submit(&other);
    assert!(poll(&mut pending_a).is_pending());
    assert!(poll(&mut pending_b).is_pending());
    let l = both.load().unwrap().unwrap();
    assert_eq!((l.running, l.queued), (0, 1));
    drop(first);
    assert_eq!(get(&a), Err(busy()));
    assert_eq!(both.load().unwrap().unwrap().running, 1);
    drop(pending_a);
    assert_eq!(poll(&mut pending_b), Poll::Ready(Ok(0)));
    assert_eq!(g.in_flight(0), Some(0));
    assert_eq!(g.in_flight(1), Some(1));
    assert_eq!(get(&both), Ok(0));
    drop(second);
    let l = both.load().unwrap().unwrap();
    assert_eq!((l.running, l.queued, l.cancelled), (0, 0, 1));
}

#[test]
fn old_activation_unsubscribes_without_interfering_with_the_new_one() {
    let (k, g, [a, b, both, _]) = setup(true);
    let first = hold(&a);
    let _second = hold(&b);
    let mut old = submit(&both);
    assert!(poll(&mut old).is_pending());
    k.set_target("s", Target::from_ids(&["fixed-a", "fixed-b", "also-a"]))
        .unwrap();
    assert!(matches!(poll(&mut old), Poll::Ready(Err(_))));
    k.set_target("s", Target::from_ids(&IDS)).unwrap();
    let fresh = k.service_named::<Work>("s", "both").unwrap();
    let mut call = submit(&fresh);
    assert!(poll(&mut call).is_pending());
    drop(first);
    assert_eq!(poll(&mut call), Poll::Ready(Ok(0)));
    assert_eq!(g.in_flight(0), Some(0));
    assert!(get(&both).is_err());
}

struct Notify(AtomicUsize);
impl Wake for Notify {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn one_thousand_waiters_have_one_handoff_per_available_slot() {
    let (_k, g, [a, b, both, _]) = setup(true);
    let first = hold(&a);
    let _second = hold(&b);
    let hits = Arc::new(Notify(AtomicUsize::new(0)));
    let w = Waker::from(hits.clone());
    let mut calls: Vec<_> = (0..1000).map(|_| submit(&both)).collect();
    for f in &mut calls {
        assert!(f.as_mut().poll(&mut Context::from_waker(&w)).is_pending());
    }
    assert_eq!(both.load().unwrap().unwrap().queued, 1000);
    drop(first);
    for (i, mut f) in calls.into_iter().enumerate() {
        assert_eq!(hits.0.load(Ordering::Relaxed), i + 1);
        assert_eq!(poll(&mut f), Poll::Ready(Ok(0)));
    }
    assert_eq!(hits.0.load(Ordering::Relaxed), 1000);
    assert_eq!(g.in_flight(0), Some(0));
    let load = both.load().unwrap().unwrap();
    assert_eq!((load.queued, load.running, load.admitted), (0, 0, 1000));
}

#[test]
fn bad_wiring_is_rejected_during_registration_or_before_activation() {
    let mut b = KernelBuilder::new();
    let g = ExecutionLanes::new([n(1)]).unwrap();
    assert!(b.service_lanes("both", &g, &[]).is_err());
    assert!(b.service_lanes("both", &g, &[1]).is_err());
    b.service_lanes("both", &g, &[0]).unwrap();
    assert!(b.service_lanes("both", &g, &[0]).is_err());
    register(&mut b, "both", 2);
    let k = b.build();
    assert!(k.prepare("s", &["both"]).is_err());
    assert_eq!(g.in_flight(0), Some(0));
}

#[test]
fn leaving_a_blocked_queue_does_not_leak_a_subscription_or_an_available_slot() {
    let (_k, g, [a, b, both, other]) = setup(true);
    let held = hold(&a);
    let _second = hold(&b);
    let mut old = submit(&both);
    let mut next = submit(&other);
    assert!(poll(&mut old).is_pending());
    assert!(poll(&mut next).is_pending());
    drop(old);
    drop(held);
    assert_eq!(get(&a), Err(busy()));
    assert_eq!(poll(&mut next), Poll::Ready(Ok(0)));
    assert_eq!(g.in_flight(0), Some(0));
    assert_eq!(get(&a), Ok(0));
}

#[test]
fn independently_released_lanes_reserve_distinct_jobs_in_the_same_pool() {
    let (_k, g, [a, b, both, _]) = setup(true);
    let x = hold(&a);
    let y = hold(&b);
    let mut p = submit(&both);
    let mut q = submit(&both);
    assert!(poll(&mut p).is_pending());
    assert!(poll(&mut q).is_pending());
    let barrier = std::sync::Barrier::new(2);
    let sync = &barrier;
    std::thread::scope(|s| {
        s.spawn(move || {
            sync.wait();
            drop(x);
        });
        sync.wait();
        drop(y);
    });
    assert_eq!(both.load().unwrap().unwrap().running, 2);
    let (Poll::Ready(Ok(i)), Poll::Ready(Ok(j))) = (poll(&mut p), poll(&mut q)) else {
        panic!()
    };
    assert_ne!(i, j);
    assert_eq!((g.in_flight(0), g.in_flight(1)), (Some(0), Some(0)));
}

#[test]
fn panicking_provider_does_not_leak_a_cross_provider_permit() {
    let (_k, g, [a, _, _, other]) = setup(true);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        a.call(|_, _| panic!("body"))
    }));
    assert!(r.is_err());
    assert_eq!(g.in_flight(0), Some(0));
    assert_eq!(get(&other), Ok(0));
}

#[test]
fn share_physical_limit_without_merging_lifetimes_or_overbooking_duplicates() {
    let group = ExecutionLanes::new([n(2)]).unwrap();
    let mut b = KernelBuilder::new();
    register(&mut b, "both", 3);
    b.service_lanes("both", &group, &[0, 0, 0]).unwrap();
    let k = b.build();
    for scope in ["first", "second"] {
        k.set_target(scope, Target::from_ids(&["both"])).unwrap();
    }
    let first = k.service_named::<Work>("first", "both").unwrap();
    let second = k.service_named::<Work>("second", "both").unwrap();
    let p = hold(&first);
    let q = hold(&first);
    assert_eq!(get(&first), Err(busy()));
    assert_eq!(get(&second), Err(busy()));
    let mut r = submit(&second);
    assert!(poll(&mut r).is_pending());
    k.set_target("first", Target::from_ids(&[])).unwrap();
    assert_eq!(group.in_flight(0), Some(2));
    drop(p);
    assert_eq!(poll(&mut r), Poll::Ready(Ok(0)));
    assert_eq!(group.in_flight(0), Some(1));
    drop(q);
    assert_eq!(group.in_flight(0), Some(0));
}

#[test]
fn nested_call_cannot_wait_for_its_own_shared_resource() {
    let group = ExecutionLanes::new([n(1)]).unwrap();
    let mut b = KernelBuilder::new();
    register(&mut b, "inner", 1);
    let policy = ServiceSchedule::new(
        Concurrency::Single,
        Replication::Singleton,
        n(1),
        n(1),
        QueueLimits::new(2, 2).unwrap(),
    )
    .unwrap();
    b.register(
        Manifest::new("outer")
            .provides::<Work>(0)
            .requires_named::<Work>("inner", 0)
            .scheduled(policy),
        |ctx| ctx.provide::<Work>(Box::new(8)),
    )
    .unwrap();
    for name in ["inner", "outer"] {
        b.service_lanes(name, &group, &[0]).unwrap();
    }
    let k = b.build();
    k.set_target("test", Target::from_ids(&["inner", "outer"]))
        .unwrap();
    let outer = k.service::<Work>("test").unwrap();
    let mut call = Box::pin(outer.call_async(|_, c| {
        Box::pin(async move {
            c.with_dependency_named_async::<Work, _>("inner", |_, _| Box::pin(async {}))
                .await
        })
    }));
    assert_eq!(
        poll(&mut call),
        Poll::Ready(Ok(Err(CallError::Scheduling(ScheduleError::WouldDeadlock))))
    );
    assert_eq!(group.in_flight(0), Some(0));
}

#[test]
fn keyed_and_resizable_providers_keep_their_original_routing_contract() {
    for keyed in [true, false] {
        let mut b = KernelBuilder::new();
        let g = ExecutionLanes::new([n(1)]).unwrap();
        let mut schedule = ServiceSchedule::new(
            Concurrency::Single,
            if keyed {
                Replication::Keyed
            } else {
                Replication::Stateless
            },
            n(1),
            n(1),
            QueueLimits::NONE,
        )
        .unwrap();
        if !keyed {
            schedule = schedule.with_replica_range(n(1), n(2)).unwrap();
        }
        b.register(
            Manifest::new("work")
                .provides::<Work>(0)
                .scheduled(schedule),
            |ctx| ctx.provide_factory::<Work>(None, |j| Ok(Box::new(j))),
        )
        .unwrap();
        b.service_lanes("work", &g, &[0]).unwrap();
        let k = b.build();
        assert!(
            matches!(k.prepare("s",&["work"]),Err(kernel::PrepareError::Component {reason,..}) if reason=="unsupported")
        );
    }
}

#[test]
fn ticket_ownership_prevents_fresh_arrivals_from_bypassing_earlier_providers() {
    let (_k, g, [a, b, both, other]) = setup(true);
    let x = hold(&a);
    let y = hold(&b);
    let mut first = submit(&other);
    let mut later = submit(&both);
    assert!(poll(&mut first).is_pending());
    assert!(poll(&mut later).is_pending());
    drop(x);
    assert!(poll(&mut later).is_pending());
    assert_eq!(get(&a), Err(busy()));
    drop(y);
    assert_eq!(poll(&mut later), Poll::Ready(Ok(1)));
    assert_eq!(poll(&mut first), Poll::Ready(Ok(0)));
    assert_eq!(g.in_flight(0), Some(0));
    assert_eq!(g.in_flight(1), Some(0));
}

#[test]
fn arbitrary_cancel_and_release_orders_preserve_a_shared_lane_permit() {
    // Four distinct providers wait behind one pinned worker. Every subset
    // can withdraw before handoff, and every subset after it. Poll FIFO
    // survivors in the same order as the initial registrations.
    for before in 0_u32..16 {
        for after in 0_u32..16 {
            let g = ExecutionLanes::new([n(1)]).unwrap();
            let mut b = KernelBuilder::new();
            register(&mut b, "owner", 1);
            b.service_lanes("owner", &g, &[0]).unwrap();
            for name in IDS {
                register(&mut b, name, 1);
                b.service_lanes(name, &g, &[0]).unwrap();
            }
            let k = b.build();
            k.set_target(
                "s",
                Target::from_ids(&["owner", IDS[0], IDS[1], IDS[2], IDS[3]]),
            )
            .unwrap();
            let blocker = k.service_named::<Work>("s", "owner").unwrap();
            let handles = IDS.map(|id| k.service_named::<Work>("s", id).unwrap());
            let current = hold(&blocker);
            let mut waiting = handles.iter().map(|h| Some(submit(h))).collect::<Vec<_>>();
            for f in &mut waiting {
                assert!(poll(f.as_mut().unwrap()).is_pending());
            }
            for (i, f) in waiting.iter_mut().enumerate() {
                if before & (1 << i) != 0 {
                    drop(f.take());
                }
            }
            drop(current);
            for (i, f) in waiting.iter_mut().enumerate() {
                let Some(mut call) = f.take() else { continue };
                assert_eq!(g.in_flight(0), Some(1));
                assert_eq!(get(&blocker), Err(busy()));
                if after & (1 << i) == 0 {
                    assert_eq!(poll(&mut call), Poll::Ready(Ok(0)));
                }
                drop(call);
            }
            assert_eq!(g.in_flight(0), Some(0));
            assert_eq!(get(&blocker), Ok(0));
            for h in &handles {
                let state = h.load().unwrap().unwrap();
                assert_eq!((state.queued, state.running, state.queued_bytes), (0, 0, 0));
            }
        }
    }
}

#[test]
fn dropping_a_thousand_jobs_and_a_full_queue_never_changes_the_other_budget() {
    let (_k, g, [a, b, both, _]) = setup(true);
    let first = hold(&a);
    let second = hold(&b);
    let mut pending = Vec::new();
    for _ in 0..1024 {
        let mut f = submit(&both);
        assert!(poll(&mut f).is_pending());
        pending.push(f);
    }
    let mut extra = submit(&both);
    assert_eq!(
        poll(&mut extra),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)))
    );
    while pending.pop().is_some() {}
    assert_eq!(both.load().unwrap().unwrap().queued, 0);
    assert_eq!((g.in_flight(0), g.in_flight(1)), (Some(1), Some(1)));
    drop(first);
    drop(second);
    assert_eq!(get(&both), Ok(0));
}
