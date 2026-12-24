#![cfg(feature = "scheduling")]
//! Deterministic service-level tests. No sleeps or assumptions about OS scheduling.
use aios_kernel::{
    CallError, CallOptions, Concurrency, Kernel, KernelBuilder, Manifest, QueueLimits, Replication,
    RouteGrant, ScheduleError, Service, ServiceHandle, ServiceId, ServiceSchedule, Target,
};
use std::future::{Future, pending};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, mpsc};
use std::task::{Context, Poll, Wake, Waker};

fn n(x: usize) -> NonZeroUsize {
    NonZeroUsize::new(x).unwrap()
}

struct Work;
impl Service for Work {
    const ID: ServiceId = ServiceId {
        name: "test.work",
        major: 1,
    };
    type Api = usize;
}

struct Entry;
impl Service for Entry {
    const ID: ServiceId = ServiceId {
        name: "test.entry",
        major: 1,
    };
    type Api = ();
}

fn policy(count: usize, parallel: usize, budget: usize) -> ServiceSchedule {
    ServiceSchedule::new(
        Concurrency::Limited(n(parallel)),
        Replication::Keyed,
        n(count),
        n(budget),
        QueueLimits::new(1024, 4096).unwrap(),
    )
    .unwrap()
    .with_replica_range(n(1), n(8))
    .unwrap()
}

fn setup(schedule: ServiceSchedule) -> (Kernel, ServiceHandle<Work>) {
    let mut b = KernelBuilder::new();
    for name in ["work", "successor"] {
        b.register(
            Manifest::new(name)
                .provides::<Work>(0)
                .provides_named::<Work>("alt", 0)
                .scheduled(schedule),
            |ctx| {
                ctx.provide_factory::<Work>(None, |i| Ok(Box::new(i)))?;
                ctx.provide_factory::<Work>(Some("alt"), |i| Ok(Box::new(100 + i)))
            },
        )
        .unwrap();
    }
    b.register(
        Manifest::new("entry")
            .provides::<Entry>(0)
            .requires::<Work>(0),
        |ctx| ctx.provide::<Entry>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["entry", "work"]))
        .unwrap();
    let s = k.service::<Work>("app").unwrap();
    (k, s)
}

fn options(key: &RouteGrant) -> CallOptions {
    CallOptions::default().with_route(key).with_payload_bytes(4)
}

fn poll<F: Future + ?Sized>(f: &mut Pin<Box<F>>) -> Poll<F::Output> {
    f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
}

fn get(s: &ServiceHandle<Work>, o: CallOptions) -> Result<usize, CallError> {
    s.call_with(o, |value, ctx| {
        assert_eq!(ctx.replica(), *value % 100);
        *value
    })
}

fn hold<'a>(
    s: &'a ServiceHandle<Work>,
    key: &RouteGrant,
) -> Pin<Box<impl Future<Output = Result<(), CallError>> + 'a>> {
    let mut f = Box::pin(s.call_async_with(options(key), |_, _| Box::pin(pending())));
    assert!(poll(&mut f).is_pending());
    f
}

fn submit(
    s: &ServiceHandle<Work>,
    o: CallOptions,
) -> Pin<Box<impl Future<Output = Result<usize, CallError>> + '_>> {
    Box::pin(s.call_async_with(o, |value, ctx| {
        Box::pin(async move {
            assert_eq!(ctx.replica(), *value % 100);
            *value
        })
    }))
}

fn err(e: ScheduleError) -> CallError {
    CallError::Scheduling(e)
}

#[test]
fn one_key_serializes_across_aliases_even_when_a_replica_allows_parallel_calls() {
    let (k, s) = setup(policy(2, 2, 4));
    let alt = k.service_named::<Work>("app", "alt").unwrap();
    let a = s.open_route().unwrap();
    let b = s.open_route().unwrap();
    let c = s.open_route().unwrap();
    assert_eq!(
        get(&s, CallOptions::default()),
        Err(err(ScheduleError::RouteRequired))
    );
    let active = hold(&s, &a);
    assert_eq!(
        get(&alt, options(&a).with_flow(99)),
        Err(err(ScheduleError::Busy))
    );
    let mut first = submit(&alt, options(&a).with_flow(9));
    let mut second = submit(&s, options(&a).with_flow(3));
    assert!(poll(&mut first).is_pending());
    assert!(poll(&mut second).is_pending());
    let other = hold(&s, &b);
    // An independent key from the same flow can use a free handler.
    assert!(get(&s, options(&c)).is_ok());
    assert_eq!(s.load().unwrap().unwrap().queued_bytes, 8);
    drop(active);
    assert!(poll(&mut second).is_pending());
    assert_eq!(poll(&mut first), Poll::Ready(Ok(100)));
    assert_eq!(poll(&mut second), Poll::Ready(Ok(0)));
    assert_eq!(get(&s, options(&b)), Err(err(ScheduleError::Busy)));
    drop(other);
    assert_eq!(get(&s, options(&b)), Ok(1));
    let load = s.load().unwrap().unwrap();
    assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
}

#[test]
fn cancellation_during_handoff_promotes_exactly_one_successor_and_close_drains() {
    let (_k, s) = setup(policy(2, 1, 2));
    let a = s.open_route().unwrap();
    let keep = a.clone();
    let o = options(&a);
    let active = hold(&s, &a);
    let mut first = submit(&s, o);
    let mut middle = submit(&s, o);
    let mut last = submit(&s, o);
    for f in [&mut first, &mut middle, &mut last] {
        assert!(poll(f).is_pending());
    }
    drop(a);
    assert_eq!(get(&s, o), Err(err(ScheduleError::Busy)));
    drop(middle);
    drop(active);
    drop(keep);
    assert_eq!(get(&s, o), Err(err(ScheduleError::PermissionDenied)));
    assert_eq!(s.load().unwrap().unwrap().queued, 1);
    assert!(poll(&mut last).is_pending());
    drop(first); // granted but never polled
    assert_eq!(poll(&mut last), Poll::Ready(Ok(0)));
    let load = s.load().unwrap().unwrap();
    assert_eq!(
        (load.queued, load.running, load.queued_bytes, load.cancelled),
        (0, 0, 0, 2)
    );
    assert_eq!(
        poll(&mut submit(&s, o)),
        Poll::Ready(Err(err(ScheduleError::PermissionDenied)))
    );
}

#[test]
fn resize_does_not_migrate_or_forget_an_owned_replica() {
    let (_k, s) = setup(policy(1, 1, 4));
    let old = s.open_route().unwrap();
    let new = s.open_route().unwrap();
    assert_eq!(get(&s, options(&old)), Ok(0));
    let active = hold(&s, &old);
    let mut extra = submit(&s, options(&new));
    assert!(poll(&mut extra).is_pending());
    assert_eq!(
        poll(&mut Box::pin(s.resize_replicas(n(2)))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(poll(&mut extra), Poll::Ready(Ok(1)));
    drop(active);
    assert_eq!(
        poll(&mut Box::pin(s.resize_replicas(n(1)))),
        Poll::Ready(Err(err(ScheduleError::Busy)))
    );
    assert_eq!(get(&s, options(&new)), Ok(1));
    let active = hold(&s, &new);
    drop(new);
    assert_eq!(
        poll(&mut Box::pin(s.resize_replicas(n(1)))),
        Poll::Ready(Err(err(ScheduleError::Busy)))
    );
    drop(active);
    assert_eq!(
        poll(&mut Box::pin(s.resize_replicas(n(1)))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(get(&s, options(&old)), Ok(0));
}

#[test]
fn host_key_flows_through_a_regular_entry_and_is_scoped_to_one_provider_activation() {
    let (k, s) = setup(policy(2, 1, 2));
    let entry = k.service::<Entry>("app").unwrap();
    assert!(matches!(
        entry.open_route(),
        Err(CallError::Scheduling(ScheduleError::Unsupported))
    ));
    let key = s.open_route().unwrap();
    let o = options(&key);
    assert_eq!(
        entry.call_with(o, |_, ctx| ctx.with_dependency::<Work, _>(
            |value, child| {
                assert_eq!(child.route_id(), Some(key.id()));
                *value
            }
        )),
        Ok(Ok(0))
    );
    let mut nested = Box::pin(entry.call_async_with(o, |_, ctx| {
        Box::pin(async move {
            ctx.with_dependency_async::<Work, _>(|value, child| {
                Box::pin(async move {
                    assert_eq!(child.replica(), *value);
                    *value
                })
            })
            .await
        })
    }));
    let active = hold(&s, &key);
    assert!(poll(&mut nested).is_pending());
    drop(active);
    assert_eq!(poll(&mut nested), Poll::Ready(Ok(Ok(0))));
    k.set_target("app", Target::from_ids(&["entry", "successor"]))
        .unwrap();
    let replacement = k.service::<Work>("app").unwrap();
    assert_eq!(
        get(&replacement, o),
        Err(err(ScheduleError::PermissionDenied))
    );
    assert_eq!(get(&s, o), Err(CallError::Retired));
}

#[test]
fn imported_key_neither_crosses_scopes_nor_survives_a_new_import() {
    let (k, s) = setup(policy(2, 1, 2));
    let import = || {
        k.set_target(
            "child",
            Target::from_ids(&[]).inherit(&k.registry("app").unwrap()),
        )
        .unwrap()
    };
    import();
    let child = k.service::<Work>("child").unwrap();
    let key = child.open_route().unwrap();
    let o = options(&key);
    assert_eq!(get(&child, o), Ok(0));
    assert_eq!(get(&s, o), Err(err(ScheduleError::PermissionDenied)));
    let active = hold(&child, &key);
    let mut wait = submit(&child, o);
    assert!(poll(&mut wait).is_pending());
    k.close_scope("child");
    assert_eq!(poll(&mut wait), Poll::Ready(Err(CallError::Retired)));
    drop(active);
    assert_eq!(
        k.collect_scope_retired("child", std::time::Duration::from_secs(1))
            .unwrap()
            .pending,
        0
    );
    import();
    let renewed = k.service::<Work>("child").unwrap();
    assert_eq!(get(&renewed, o), Err(err(ScheduleError::PermissionDenied)));
    let fresh = renewed.open_route().unwrap();
    assert_ne!(key.id(), fresh.id());
    assert!(get(&renewed, options(&fresh)).is_ok());
}

#[test]
fn different_keys_of_one_flow_cannot_take_the_whole_fresh_queue() {
    let (_k, s) = setup(policy(2, 1, 1));
    let keys: Vec<_> = (0..5).map(|_| s.open_route().unwrap()).collect();
    let active = hold(&s, &keys[0]);
    let mut a = submit(&s, options(&keys[1]).with_flow(1));
    let mut b = submit(&s, options(&keys[2]).with_flow(1));
    let mut c = submit(&s, options(&keys[3]).with_flow(2));
    let mut d = submit(&s, options(&keys[4]).with_flow(1));
    for f in [&mut a, &mut b, &mut c, &mut d] {
        assert!(poll(f).is_pending());
    }
    drop(active);
    assert!(poll(&mut a).is_ready());
    assert!(poll(&mut b).is_pending());
    assert!(poll(&mut c).is_ready());
    assert!(poll(&mut b).is_ready());
    assert!(poll(&mut d).is_ready());
}

struct Notify(usize, mpsc::Sender<usize>);
impl Wake for Notify {
    fn wake(self: Arc<Self>) {
        self.1.send(self.0).unwrap();
    }
}

/// All 1000 futures go through the public channel. A 'wave' completes
/// exactly the reservations woken before that wave, each for one unit.
/// This tests actual routing, not elapsed time or thread throughput.
#[test]
fn staggered_completions_balance_a_thousand_ordered_calls_without_idle_permits() {
    let (_k, s) = setup(policy(2, 1, 2));
    let a = s.open_route().unwrap();
    let b = s.open_route().unwrap();
    let x = s.open_route().unwrap();
    let old_a = hold(&s, &a);
    let old_b = hold(&s, &b);
    let (tx, rx) = mpsc::channel();
    let mut calls = Vec::new();
    for (count, key) in [(498, &x), (500, &a), (2, &b)] {
        for _ in 0..count {
            let mut f = submit(&s, options(key));
            let w = Waker::from(Arc::new(Notify(calls.len(), tx.clone())));
            assert!(f.as_mut().poll(&mut Context::from_waker(&w)).is_pending());
            calls.push(f);
        }
    }
    let load = s.load().unwrap().unwrap();
    assert_eq!((load.queued, load.queued_bytes), (1000, 4000));
    drop(old_a);
    assert_eq!(s.load().unwrap().unwrap().running, 2);
    drop(old_b);
    let mut done = [0; 2];
    let mut waves = 0;
    let mut next = [0, 498, 998];
    while done[0] + done[1] < 1000 {
        let ready: Vec<_> = rx.try_iter().collect();
        assert_eq!(ready.len(), 2);
        for i in ready {
            let group = if i < 498 {
                0
            } else if i < 998 {
                1
            } else {
                2
            };
            assert_eq!(i, next[group]);
            next[group] += 1;
            let Poll::Ready(Ok(slot)) = poll(&mut calls[i]) else {
                panic!("no reservation")
            };
            assert_eq!(slot, [1, 0, 1][group]);
            done[slot] += 1;
        }
        waves += 1;
    }
    assert_eq!((done, waves), ([500, 500], 500));
    let load = s.load().unwrap().unwrap();
    assert_eq!(
        (
            load.running,
            load.queued,
            load.queued_bytes,
            load.peak_running
        ),
        (0, 0, 0, 2)
    );
}

#[test]
fn a_fresh_head_can_yield_only_once_if_the_other_replica_stays_busy() {
    let (_k, s) = setup(policy(2, 1, 2));
    let a = s.open_route().unwrap();
    let b = s.open_route().unwrap();
    let x = s.open_route().unwrap();
    let active = hold(&s, &a);
    let _busy = hold(&s, &b);
    let mut fresh = submit(&s, options(&x));
    assert!(poll(&mut fresh).is_pending());
    let mut older: Vec<_> = (0..5).map(|_| submit(&s, options(&a))).collect();
    for f in &mut older {
        assert!(poll(f).is_pending());
    }
    drop(active);
    assert!(poll(&mut fresh).is_pending());
    assert_eq!(poll(&mut older[0]), Poll::Ready(Ok(0)));
    // Even though A remains heavier and B is unavailable, X goes next.
    assert_eq!(poll(&mut fresh), Poll::Ready(Ok(0)));
    for f in &mut older[1..] {
        assert_eq!(poll(f), Poll::Ready(Ok(0)));
    }
}

#[test]
fn simultaneous_first_calls_cannot_split_a_key_or_exceed_either_quota() {
    let (_k, s) = setup(policy(2, 2, 4));
    let keys: Vec<_> = (0..8).map(|_| s.open_route().unwrap()).collect();
    for same in [true, false] {
        let begin = std::sync::Barrier::new(keys.len());
        let decision = std::sync::Barrier::new(keys.len());
        let grants = std::thread::scope(|scope| {
            let runners: Vec<_> = keys
                .iter()
                .map(|key| {
                    let o = options(if same { &keys[0] } else { key });
                    let s = &s;
                    let (start, hold) = (&begin, &decision);
                    scope.spawn(move || {
                        start.wait();
                        let result = s.call_with(o, |_, ctx| {
                            hold.wait();
                            ctx.replica()
                        });
                        if result.is_err() {
                            hold.wait();
                        }
                        result
                    })
                })
                .collect();
            runners
                .into_iter()
                .map(|r| r.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut counts = [0, 0];
        for g in grants {
            match g {
                Ok(slot) => counts[slot] += 1,
                Err(e) => assert_eq!(e, err(ScheduleError::Busy)),
            }
        }
        if same {
            assert_eq!(counts, [1, 0]);
        } else {
            assert_eq!(counts, [2, 2]);
        }
        assert_eq!(s.load().unwrap().unwrap().running, 0);
    }
}

#[test]
fn a_withdrawn_head_releases_exactly_one_queue_charge_during_saturation() {
    let (_k, s) = setup(policy(2, 1, 1));
    let live = s.open_route().unwrap();
    let blocked = hold(&s, &live);
    let keys: Vec<_> = (0..2).map(|_| s.open_route().unwrap()).collect();
    let mut q: Vec<_> = (0..1024)
        .map(|i| {
            let mut f = submit(&s, options(&keys[i % 2]));
            assert!(poll(&mut f).is_pending());
            Some(f)
        })
        .collect();
    assert_eq!(
        poll(&mut submit(&s, options(&live))),
        Poll::Ready(Err(err(ScheduleError::QueueFull)))
    );
    for i in [0, 1, 500, 1023] {
        drop(q[i].take());
    }
    let l = s.load().unwrap().unwrap();
    assert_eq!(
        (l.running, l.queued, l.queued_bytes, l.cancelled, l.rejected),
        (1, 1020, 4080, 4, 1)
    );
    drop(blocked);
    // Drop in reverse rather than polling every cancelled future again.
    while let Some(f) = q.pop() {
        drop(f);
    }
    let l = s.load().unwrap().unwrap();
    assert_eq!(
        (l.running, l.queued, l.queued_bytes, l.cancelled),
        (0, 0, 0, 1024)
    );
    assert!(get(&s, options(&live)).is_ok());
}

#[test]
fn a_fresh_key_sees_active_bound_calls_and_released_slots() {
    let (_k, s) = setup(policy(2, 1, 2));
    let a = s.open_route().unwrap();
    let b = s.open_route().unwrap();
    assert_eq!(get(&s, options(&a)), Ok(0));
    assert_eq!(get(&s, options(&b)), Ok(1));
    for _ in 0..64 {
        // The previous two leases have equal weight. A stale index would
        // choose the occupied lane zero even though lane one is free.
        let held = hold(&s, &a);
        let c = s.open_route().unwrap();
        assert_eq!(get(&s, options(&c)), Ok(1));
        drop(held);
        let d = s.open_route().unwrap();
        assert_eq!(get(&s, options(&d)), Ok(0));
        drop((d, c));
        let load = s.load().unwrap().unwrap();
        assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
    }
}

#[test]
fn a_global_limit_must_not_be_returned_only_to_the_releasing_lane() {
    let (_k, service) = setup(policy(2, 1, 1));
    let left = service.open_route().unwrap();
    let right = service.open_route().unwrap();
    assert_eq!(get(&service, options(&left)), Ok(0));
    assert_eq!(get(&service, options(&right)), Ok(1));
    let first = hold(&service, &left);
    let mut other = submit(&service, options(&right));
    let mut again = submit(&service, options(&left));
    assert_eq!(poll(&mut other), Poll::Pending);
    assert_eq!(poll(&mut again), Poll::Pending);
    drop(first);
    assert_eq!(poll(&mut again), Poll::Pending);
    assert_eq!(poll(&mut other), Poll::Ready(Ok(1)));
    assert_eq!(poll(&mut again), Poll::Ready(Ok(0)));
    let load = service.load().unwrap().unwrap();
    assert_eq!((load.running, load.queued, load.peak_running), (0, 0, 1));
}

#[test]
fn recycled_positions_never_overtake_an_older_ordered_head() {
    let (_k, service) = setup(policy(1, 1, 1));
    let routes: Vec<_> = (0..4).map(|_| service.open_route().unwrap()).collect();
    for _ in 0..50 {
        let first = hold(&service, &routes[0]);
        let mut gone = submit(&service, options(&routes[1]));
        let mut older = submit(&service, options(&routes[2]));
        assert!(poll(&mut gone).is_pending());
        assert!(poll(&mut older).is_pending());
        drop(gone);
        let mut newer = submit(&service, options(&routes[3]));
        assert!(poll(&mut newer).is_pending());
        drop(first);
        assert_eq!(poll(&mut newer), Poll::Pending);
        assert_eq!(poll(&mut older), Poll::Ready(Ok(0)));
        assert_eq!(poll(&mut newer), Poll::Ready(Ok(0)));
    }
    let l = service.load().unwrap().unwrap();
    assert_eq!(
        (l.running, l.queued, l.queued_bytes, l.cancelled),
        (0, 0, 0, 50)
    );
}

#[test]
fn bound_lane_handoff_rotates_flows_and_survives_a_cancelled_reservation() {
    let (_k, s) = setup(policy(2, 1, 2));
    let keys: Vec<_> = (0..7).map(|_| s.open_route().unwrap()).collect();
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(get(&s, options(k)), Ok(i % 2));
    }
    let held = hold(&s, &keys[0]);
    let mut a = submit(&s, options(&keys[2]).with_flow(1));
    let mut b = submit(&s, options(&keys[4]).with_flow(1));
    let mut c = submit(&s, options(&keys[6]).with_flow(2));
    for f in [&mut a, &mut b, &mut c] {
        assert!(poll(f).is_pending());
    }
    drop(held);
    assert_eq!(get(&s, options(&keys[0])), Err(err(ScheduleError::Busy)));
    drop(a);
    assert!(poll(&mut b).is_pending());
    assert_eq!(poll(&mut c), Poll::Ready(Ok(0)));
    assert_eq!(poll(&mut b), Poll::Ready(Ok(0)));
    assert_eq!(s.load().unwrap().unwrap().queued_bytes, 0);
}
