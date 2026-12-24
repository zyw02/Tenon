//! Exercise the shipped plugin API, including ingress with an ordinary builder.
//! Every request enters an actual second plugin via a generated client.
use plugin_sdk::{
    host::{self, CallOptions, ChannelLimits, Kernel, KernelBuilder, QueueLimits, Target},
    prelude::*,
};
use std::{
    num::NonZeroUsize,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

fn n(k: usize) -> NonZeroUsize {
    NonZeroUsize::new(k).unwrap()
}
fn step<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}
fn limits(slots: usize, queue: usize, bytes: usize) -> ChannelLimits {
    ChannelLimits::new(n(slots), QueueLimits::new(queue, bytes).unwrap())
}
fn check_error<T: std::fmt::Debug>(value: Result<T>, code: ScheduleError) {
    assert_eq!(
        value.unwrap_err().downcast_ref::<CallError>(),
        Some(&CallError::Scheduling(code))
    );
}

#[service(key = "work", version = "1.0", accessor = "work")]
pub trait Work {
    async fn run(&self, input: String) -> Result<String>;
    fn slot(&self) -> Result<usize>;
}
struct Worker(Arc<Semaphore>, usize);
impl Work for Worker {
    async fn run(&self, input: String) -> Result<String> {
        // Hold completions until every caller has reached the receiving channel.
        self.0.acquire().await?.forget();
        Ok(input)
    }
    fn slot(&self) -> Result<usize> {
        Ok(self.1)
    }
}
#[service(key = "entry", version = "1.0", accessor = "entry")]
pub trait Entry {
    async fn submit(&self, ctx: &Ctx<'_, Call>, input: String, named: bool) -> Result<String>;
}
struct Front;
impl Entry for Front {
    async fn submit(&self, ctx: &Ctx<'_, Call>, input: String, named: bool) -> Result<String> {
        if named {
            ctx.get_named::<WorkService>("alias")?
                .unwrap()
                .run(input)
                .await
        } else {
            ctx.work().run(input).await
        }
    }
}
fn declared(concurrency: Concurrency) -> Scheduling {
    Scheduling {
        concurrency,
        execution: Execution::Async,
        ..Scheduling::default()
    }
}
fn setup(
    declaration: Option<Scheduling>,
    product: Option<ChannelLimits>,
    total: usize,
    wait: bool,
) -> (Kernel, Arc<Semaphore>) {
    let mut b = KernelBuilder::new();
    if !wait {
        b.service_backpressure(false);
    }
    let gate = Arc::new(Semaphore::new(0));
    let w = gate.clone();
    let mut worker = Manifest::new("worker")
        .provide::<WorkService>(0)
        .provide_named::<WorkService>("alias", 0);
    if let Some(p) = declaration {
        worker = worker.scheduling(p);
    }
    host::register(&mut b, worker, move |ctx| {
        ctx.provide::<WorkService>(Worker(w.clone(), 0))?;
        ctx.provide_named::<WorkService>("alias", Worker(w.clone(), 1))
    })
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("front")
            .inject::<WorkService>(0)
            .inject_named::<WorkService>("alias", 0)
            .provide::<EntryService>(0)
            .scheduling(declared(Concurrency::Unlimited)),
        |ctx| ctx.provide::<EntryService>(Front),
    )
    .unwrap();
    if let Some(p) = product {
        b.service_channel("worker", p);
    }
    b.service_channel("front", ChannelLimits::new(n(total), QueueLimits::NONE));
    let k = b.build();
    k.set_target("app", Target::from_ids(&["front", "worker"]))
        .unwrap();
    (k, gate)
}

#[tokio::test]
async fn sdk_enforces_the_lower_bound_across_names_and_methods_without_opt_in() {
    let plugin = |n_max| Some(declared(Concurrency::Limited(n(n_max))));
    let budget = |k| Some(ChannelLimits::new(n(k), QueueLimits::NONE));
    for (declaration, product, effective) in [
        (
            None,
            None,
            std::thread::available_parallelism().unwrap_or(n(1)).get(),
        ),
        (None, budget(8), 8),
        (Some(Scheduling::SINGLE), budget(8), 1),
        (
            plugin(8),
            None,
            std::thread::available_parallelism()
                .unwrap_or(n(1))
                .get()
                .min(8),
        ),
        (plugin(8), budget(3), 3),
        (plugin(2), budget(8), 2),
        (Some(declared(Concurrency::Unlimited)), budget(5), 5),
    ] {
        let (k, gate) = setup(declaration, product, effective + 1, true);
        let h = k.service::<WorkService>("app").unwrap();
        let a = k.service_named::<WorkService>("app", "alias").unwrap();
        let front = k.service::<EntryService>("app").unwrap();
        let f = EntryService::bind(&front);
        let mut calls = Vec::new();
        for i in 0..effective {
            // Synchronous aliases use exactly the same budget, including
            // while previously admitted async handlers are suspended.
            assert_eq!(WorkService::bind(&a).slot().unwrap(), 1);
            let mut call = Box::pin(f.submit(i.to_string(), i % 2 == 1));
            assert!(step(call.as_mut()).is_pending());
            calls.push(call);
        }
        assert_eq!(h.load().unwrap().unwrap().running, effective);
        assert_eq!(a.load().unwrap(), h.load().unwrap());
        check_error(WorkService::bind(&a).slot(), ScheduleError::Busy);
        let mut extra = Box::pin(f.submit("excess".into(), true));
        assert!(step(extra.as_mut()).is_pending());
        let blocked = a.load().unwrap().unwrap();
        assert_eq!(
            (blocked.running, blocked.queued, blocked.backpressured),
            (effective, 0, 1)
        );
        drop(extra);
        assert_eq!(h.load().unwrap().unwrap().backpressured, 0);
        gate.add_permits(effective);
        for (i, call) in calls.into_iter().enumerate() {
            assert_eq!(call.await.unwrap(), i.to_string());
        }
        assert_eq!(WorkService::bind(&a).slot().unwrap(), 1);
        assert_eq!(h.load().unwrap().unwrap().running, 0);
    }
}

#[tokio::test]
async fn queued_payload_cancellation_deadline_and_recovery_use_one_channel() {
    let (k, gate) = setup(Some(Scheduling::SINGLE), Some(limits(3, 2, 8)), 12, false);
    let h = k.service::<WorkService>("app").unwrap();
    let a = k.service_named::<WorkService>("app", "alias").unwrap();
    let load = || h.load().unwrap().unwrap();
    let front = k.service::<EntryService>("app").unwrap();
    let f = EntryService::bind(&front);
    let mut held = Box::pin(f.submit("hold".into(), false));
    assert!(step(held.as_mut()).is_pending());
    let mut queued = Box::pin(f.submit("123456".into(), true));
    assert!(step(queued.as_mut()).is_pending());
    assert_eq!(
        (load().running, load().queued, load().queued_bytes),
        (1, 1, 6)
    );
    check_error(
        f.submit("abc".into(), false).await,
        ScheduleError::QueueFull,
    );
    let mut last = Box::pin(f.submit("xy".into(), false));
    assert!(step(last.as_mut()).is_pending());
    assert_eq!((load().queued, load().queued_bytes), (2, 8));
    check_error(
        f.submit(String::new(), true).await,
        ScheduleError::QueueFull,
    );
    drop(queued);
    drop(last);
    assert_eq!(
        (load().running, load().queued, load().queued_bytes),
        (1, 0, 0)
    );
    let soon = || CallOptions::default().with_deadline(Instant::now() + Duration::from_millis(25));
    check_error(
        WorkService::bind_with(&a, soon()).run("timed".into()).await,
        ScheduleError::DeadlineExceeded,
    );
    assert_eq!(
        (load().running, load().queued, load().queued_bytes),
        (1, 0, 0)
    );
    drop(held);
    assert_eq!(load().running, 0);
    check_error(
        WorkService::bind_with(&h, soon()).run("slow".into()).await,
        ScheduleError::DeadlineExceeded,
    );
    assert_eq!(load().running, 0);
    gate.add_permits(1);
    assert_eq!(
        f.submit("recovered".into(), true).await.unwrap(),
        "recovered"
    );
    assert_eq!(
        (load().running, load().queued, load().queued_bytes),
        (0, 0, 0)
    );
}
#[tokio::test]
async fn sibling_calls_on_one_generated_proxy_keep_separate_byte_charges() {
    struct Pair;
    impl Entry for Pair {
        async fn submit(&self, ctx: &Ctx<'_, Call>, input: String, _: bool) -> Result<String> {
            let charged = ctx.with_payload_bytes(4);
            let client = charged.work();
            let (left, right) = tokio::try_join!(client.run(input), client.run("x".into()))?;
            Ok(left + &right)
        }
    }
    let mut b = host::builder();
    let gate = Arc::new(Semaphore::new(0));
    let worker = gate.clone();
    host::register(
        &mut b,
        Manifest::new("worker").provide::<WorkService>(0),
        move |ctx| ctx.provide::<WorkService>(Worker(worker.clone(), 0)),
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("pair")
            .inject::<WorkService>(0)
            .provide::<EntryService>(0),
        |ctx| ctx.provide::<EntryService>(Pair),
    )
    .unwrap();
    b.service_channel("worker", limits(1, 2, 10));
    let k = b.build();
    k.set_target("app", Target::from_ids(&["pair", "worker"]))
        .unwrap();
    let work = k.service::<WorkService>("app").unwrap();
    let entry = k.service::<EntryService>("app").unwrap();
    let owner = WorkService::bind(&work);
    let client = EntryService::bind(&entry);
    let mut running = Box::pin(owner.run("hold".into()));
    assert!(step(running.as_mut()).is_pending());
    // The first sibling has six UTF-8 bytes. The second owes only the
    // four-byte minimum, even though both use the very same proxy.
    let mut calls = Box::pin(client.submit("插件".into(), false));
    assert!(step(calls.as_mut()).is_pending());
    let l = work.load().unwrap().unwrap();
    assert_eq!((l.running, l.queued, l.queued_bytes), (1, 2, 10));
    drop(running);
    gate.add_permits(2);
    assert_eq!(calls.await.unwrap(), "插件x");
    let l = work.load().unwrap().unwrap();
    assert_eq!(
        (l.running, l.queued, l.queued_bytes, l.rejected),
        (0, 0, 0, 0)
    );
}

#[test]
fn host_observes_one_shared_queue_and_two_execution_limits() {
    assert!(host::builder().build().execution_resources().is_none());
    let mut b = host::builder();
    let bounds = host::BlockingLimits::new(n(2), QueueLimits::new(11, 600).unwrap())
        .with_async_concurrency(n(5));
    b.blocking_pool(bounds);
    let k = b.build();
    let snap: host::ExecutionResources = k.execution_resources().unwrap();
    let original: host::ExecutionLoad = k.execution_load().unwrap();
    assert_eq!(snap.load, original);
    assert_eq!((snap.async_limit, snap.blocking_limit), (5, 2));
    assert_eq!((snap.queue_capacity, snap.queue_bytes), (11, 600));
    assert_eq!(
        (snap.queued_async_bytes, snap.queued_blocking_bytes),
        (0, 0)
    );
    assert_eq!(snap.load.blocking_threads, 0);
}

#[tokio::test]
async fn sdk_factory_can_resize_only_within_host_budget() {
    let mut b = host::builder();
    let gate = Arc::new(Semaphore::new(0));
    let w = gate.clone();
    let policy = Scheduling {
        replication: Replication::Stateless,
        ..declared(Concurrency::Single)
    };
    host::register(
        &mut b,
        Manifest::new("worker")
            .provide::<WorkService>(0)
            .scheduling(policy),
        move |ctx| {
            let g = w.clone();
            ctx.provide_factory::<WorkService>(None, move |slot| Ok(Worker(g.clone(), slot).into()))
        },
    )
    .unwrap();
    b.service_channel(
        "worker",
        limits(3, 4, 100).with_replicas(n(1), n(4)).unwrap(),
    );
    let k = b.build();
    k.set_target("app", Target::from_ids(&["worker"])).unwrap();
    let h = k.service::<WorkService>("app").unwrap();
    let w = WorkService::bind(&h);
    assert_eq!(h.load().unwrap().unwrap().ready_replicas, 1);
    h.resize_replicas(n(4)).await.unwrap();
    assert!(h.resize_replicas(n(5)).await.is_err());
    let mut calls = Vec::new();
    for _ in 0..4 {
        let mut pending = Box::pin(w.run("test".into()));
        assert!(step(pending.as_mut()).is_pending());
        calls.push(pending);
    }
    let load = h.load().unwrap().unwrap();
    assert_eq!((load.ready_replicas, load.running, load.queued), (4, 3, 1));
    gate.add_permits(4);
    for call in calls {
        call.await.unwrap();
    }
    h.resize_replicas(n(1)).await.unwrap();
    assert_eq!(h.load().unwrap().unwrap().ready_replicas, 1);
}

#[tokio::test]
async fn bursts_validate_delivery_overload_and_recovery_across_two_plugins() {
    for (total, slots, queue, wait) in [
        (1000usize, 8, 1000, true),
        (2000, 8, 2000, true),
        (1000, 4, 16, false),
        (1000, 4, 16, true),
        (2000, 3, 0, true),
    ] {
        let (k, gate) = setup(
            Some(declared(Concurrency::Limited(n(8)))),
            Some(limits(slots, queue, if queue == 0 { 0 } else { 1 << 20 })),
            total,
            wait,
        );
        let h = k.service::<WorkService>("app").unwrap();
        let ingress = Arc::new(k.service::<EntryService>("app").unwrap());
        let mut requests = tokio::task::JoinSet::new();
        for i in 0..total {
            let handle = ingress.clone();
            requests.spawn(async move {
                (
                    i,
                    EntryService::bind(&handle)
                        .submit(i.to_string(), i % 2 == 1)
                        .await,
                )
            });
        }
        let before = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let l = h.load().unwrap().unwrap();
                if l.running + l.pending() + l.rejected as usize == total {
                    break l;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(before.running, slots);
        assert_eq!(before.queued, queue.min(total - slots));
        let overflow = total - slots - before.queued;
        assert_eq!(before.backpressured, if wait { overflow } else { 0 });
        assert_eq!(before.rejected as usize, if wait { 0 } else { overflow });
        gate.add_permits(total);
        let mut ok = 0;
        let mut rejected = 0;
        while let Some(response) = requests.join_next().await {
            let (i, result) = response.unwrap();
            match result {
                Ok(payload) => {
                    assert_eq!(payload, i.to_string());
                    ok += 1;
                }
                Err(e) => {
                    check_error::<String>(Err(e), ScheduleError::QueueFull);
                    rejected += 1;
                }
            }
        }
        assert_eq!(
            ok,
            if wait {
                total
            } else {
                (slots + queue).min(total)
            }
        );
        assert_eq!(ok + rejected, total);
        let end = h.load().unwrap().unwrap();
        assert_eq!((end.running, end.pending(), end.queued_bytes), (0, 0, 0));
        assert_eq!(end.peak_backpressured, before.backpressured);
        assert_eq!(
            (end.peak_running, end.peak_queued, end.rejected as usize),
            (slots, before.queued, rejected)
        );
        assert_eq!(ingress.load().unwrap().unwrap().running, 0);
        gate.add_permits(1);
        assert_eq!(
            EntryService::bind(&ingress)
                .submit("probe".into(), true)
                .await
                .unwrap(),
            "probe"
        );
        println!(
            "offered={total} executing={} queued={} completed={ok} rejected={rejected} residual=0 recovery=ok",
            end.peak_running, end.peak_queued
        );
    }
}

#[event(topic="control/ping",version="1.0",dispatch="emit",payload=String)]
struct Ping;

#[tokio::test]
async fn events_and_services_share_the_budget_and_busy_does_not_consume_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut b = KernelBuilder::new();
    b.service_channel("worker", ChannelLimits::new(n(2), QueueLimits::NONE));
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    host::register(
        &mut b,
        Manifest::new("worker")
            .observes::<Ping>()
            .provide::<WorkService>(0),
        move |ctx| {
            let count = count.clone();
            ctx.once::<Ping>(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })?;
            ctx.provide::<WorkService>(Worker(Arc::new(Semaphore::new(0)), 0))
        },
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("front")
            .emits::<Ping>()
            .provide::<EntryService>(0),
        |ctx| ctx.provide::<EntryService>(Front),
    )
    .unwrap();
    let k = b.build();
    k.set_target("test", Target::from_ids(&["worker", "front"]))
        .unwrap();
    let h = k.service::<WorkService>("test").unwrap();
    let service = WorkService::bind(&h);
    let entry = k.service::<EntryService>("test").unwrap();
    let emit = || entry.call(|_, c| c.emit::<Ping>(&String::new())).unwrap();
    let mut held = Box::pin(service.run("busy".into()));
    assert!(step(held.as_mut()).is_pending());
    let mut second = Box::pin(service.run("other".into()));
    assert!(step(second.as_mut()).is_pending());
    assert_eq!(h.load().unwrap().unwrap().running, 2);
    let EmitError::Aggregate(errors) = emit().unwrap_err() else {
        panic!("expected an aggregate")
    };
    assert_eq!(
        errors,
        [EmitError::Admission(CallError::Scheduling(
            ScheduleError::Busy
        ))]
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    drop(held);
    emit().unwrap();
    emit().unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(h.load().unwrap().unwrap().running, 1);
    drop(second);
    assert_eq!(h.load().unwrap().unwrap().running, 0);
}

#[service(key = "alpha", version = "1.0")]
trait Alpha {
    async fn run(&self, c: &Ctx<'_, Call>, nested: bool) -> Result<usize>;
}
#[service(key = "beta", version = "1.0")]
trait Beta {
    async fn go(&self, c: &Ctx<'_, Call>) -> Result<usize>;
}
struct A;
struct B;
impl Alpha for A {
    async fn run(&self, c: &Ctx<'_, Call>, nested: bool) -> Result<usize> {
        if nested {
            return Ok(1);
        }
        c.beta().go().await
    }
}
impl Beta for B {
    async fn go(&self, c: &Ctx<'_, Call>) -> Result<usize> {
        c.alpha().run(true).await
    }
}
#[tokio::test]
async fn optional_service_callback_never_waits_for_its_own_call() {
    for slots in [1, 2] {
        let mut b = host::builder();
        host::register(
            &mut b,
            Manifest::new("alpha")
                .provide::<AlphaService>(0)
                .uses_optional::<BetaService>(0)
                .scheduling(declared(Concurrency::Unlimited)),
            |c| c.provide::<AlphaService>(A),
        )
        .unwrap();
        host::register(
            &mut b,
            Manifest::new("beta")
                .provide::<BetaService>(0)
                .uses_optional::<AlphaService>(0),
            |c| c.provide::<BetaService>(B),
        )
        .unwrap();
        b.service_channel("alpha", limits(slots, 8, 1024));
        let k = b.build();
        k.set_target("s", Target::from_ids(&["alpha", "beta"]))
            .unwrap();
        let h = k.service::<AlphaService>("s").unwrap();
        let c = AlphaService::bind(&h);
        let res = tokio::time::timeout(Duration::from_millis(250), c.run(false))
            .await
            .expect("a callback queued behind its own ancestor");
        if slots == 1 {
            check_error(res, ScheduleError::WouldDeadlock);
        } else {
            assert_eq!(res.unwrap(), 1);
        }
        let l = h.load().unwrap().unwrap();
        assert_eq!((l.running, l.queued), (0, 0));
        assert_eq!(c.run(true).await.unwrap(), 1);
    }
}

// Two independent entries can each hold a serial instance before asking
// for the other. No single request's ancestor list contains the whole cycle.
#[service(key = "peer", version = "1.0")]
trait Peer {
    async fn visit(&self, c: &Ctx<'_, Call>, nested: bool) -> Result<String>;
}
struct Endpoint(&'static str, Arc<Semaphore>);
impl Peer for Endpoint {
    async fn visit(&self, c: &Ctx<'_, Call>, nested: bool) -> Result<String> {
        if nested {
            return Ok(c.component().into());
        }
        self.1.acquire().await?.forget();
        c.get_named::<PeerService>(self.0)?
            .unwrap()
            .visit(true)
            .await
    }
}
#[tokio::test]
async fn two_independent_serial_entries_cannot_deadlock_each_other() {
    let mut b = host::builder();
    let gate = Arc::new(Semaphore::new(0));
    for (owner, other) in [("left", "right"), ("right", "left")] {
        let g = gate.clone();
        host::register(
            &mut b,
            Manifest::new(owner)
                .provide_named::<PeerService>(owner, 0)
                .uses_optional_named::<PeerService>(other, 0),
            move |c| c.provide_named::<PeerService>(owner, Endpoint(other, g.clone())),
        )
        .unwrap();
        b.service_channel(owner, limits(1, 8, 1024));
    }
    let k = b.build();
    k.set_target("s", Target::from_ids(&["left", "right"]))
        .unwrap();
    let a = k.service_named::<PeerService>("s", "left").unwrap();
    let b = k.service_named::<PeerService>("s", "right").unwrap();
    let (left, right) = (PeerService::bind(&a), PeerService::bind(&b));
    for cancel_first in [true, false] {
        let mut first = Box::pin(left.visit(false));
        let mut second = Box::pin(right.visit(false));
        assert!(step(first.as_mut()).is_pending());
        assert!(step(second.as_mut()).is_pending());
        gate.add_permits(2);
        assert!(step(first.as_mut()).is_pending());
        assert_eq!(b.load().unwrap().unwrap().queued, 1);
        if cancel_first {
            drop(first);
            assert_eq!(
                step(second.as_mut()).map(|r| r.unwrap()),
                Poll::Ready("left".to_string())
            );
        } else {
            let Poll::Ready(rejected) = step(second.as_mut()) else {
                panic!("cycle still waiting")
            };
            check_error(rejected, ScheduleError::WouldDeadlock);
            assert_eq!(
                step(first.as_mut()).map(|r| r.unwrap()),
                Poll::Ready("right".to_string())
            );
        }
        for h in [&a, &b] {
            let l = h.load().unwrap().unwrap();
            assert_eq!((l.running, l.queued), (0, 0));
        }
    }
}

// Fill every permit on both sides through generated SDK clients. Only the
// call closing the full wait cycle may fail; all its peers must drain.
#[tokio::test]
async fn concurrent_sdk_peers_reject_the_closing_edge_and_keep_serving() {
    const WIDTH: usize = 8;
    let mut builder = host::builder();
    let gate = Arc::new(Semaphore::new(0));
    for (owner, peer) in [("left", "right"), ("right", "left")] {
        let barrier = gate.clone();
        host::register(
            &mut builder,
            Manifest::new(owner)
                .provide_named::<PeerService>(owner, 0)
                .uses_optional_named::<PeerService>(peer, 0)
                .scheduling(declared(Concurrency::Limited(n(WIDTH)))),
            move |ctx| ctx.provide_named::<PeerService>(owner, Endpoint(peer, barrier.clone())),
        )
        .unwrap();
        builder.service_channel(owner, limits(WIDTH, WIDTH, 1024));
    }
    let kernel = builder.build();
    kernel
        .set_target("s", Target::from_ids(&["left", "right"]))
        .unwrap();
    let endpoints = ["left", "right"]
        .map(|name| Arc::new(kernel.service_named::<PeerService>("s", name).unwrap()));
    tokio::time::timeout(Duration::from_secs(10), async {
        for round in 1..=4 {
            let mut tasks = tokio::task::JoinSet::new();
            for side in 0..2 * WIDTH {
                let h = endpoints[side % 2].clone();
                tasks.spawn(async move { (side % 2, PeerService::bind(&h).visit(false).await) });
            }
            while endpoints
                .iter()
                .any(|e| e.load().unwrap().unwrap().running != WIDTH)
            {
                tokio::task::yield_now().await;
            }
            gate.add_permits(2 * WIDTH);
            let mut closed = 0;
            let mut served = 0;
            while let Some(row) = tasks.join_next().await {
                let (side, response) = row.unwrap();
                match response {
                    Ok(text) => {
                        assert_eq!(text, ["right", "left"][side]);
                        served += 1;
                    }
                    Err(err) => {
                        check_error::<String>(Err(err), ScheduleError::WouldDeadlock);
                        closed += 1;
                    }
                }
            }
            assert_eq!((served, closed), (2 * WIDTH - 1, 1));
            let mut rejected = 0;
            for h in &endpoints {
                let l = h.load().unwrap().unwrap();
                assert_eq!((l.running, l.queued, l.queued_bytes), (0, 0, 0));
                assert_eq!(l.peak_running, WIDTH);
                rejected += l.rejected;
            }
            assert_eq!(rejected, round);
        }
    })
    .await
    .expect("SDK peer cycle failed to drain");
}
