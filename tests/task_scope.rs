#![cfg(feature = "scheduling")]
//! Public API tests. All contention is arranged by polling or handshakes.
use aios_kernel::{
    BlockingLimits, CallError, CallOptions, ChannelLimits, Concurrency, Kernel, KernelBuilder,
    Manifest, QueueLimits, Replication, ScheduleError, Service, ServiceHandle, ServiceId,
    ServiceSchedule, TaskScope,
};
use std::future::{Future, pending};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, mpsc};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
const CANCELLED: CallError = CallError::Scheduling(ScheduleError::Cancelled);
fn n(v: usize) -> NonZeroUsize {
    NonZeroUsize::new(v).unwrap()
}
fn step<F: Future>(f: &mut Pin<Box<F>>) -> Poll<F::Output> {
    f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
}
struct Notify(mpsc::Sender<()>);
impl Wake for Notify {
    fn wake(self: Arc<Self>) {
        let _ = self.0.send(());
    }
}
fn finish<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let (tx, rx) = mpsc::channel();
    let w = Waker::from(Arc::new(Notify(tx)));
    let until = Instant::now() + WAIT;
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(&w)) {
            return v;
        }
        rx.recv_timeout(until.saturating_duration_since(Instant::now()))
            .unwrap();
    }
}
struct Port;
impl Service for Port {
    const ID: ServiceId = ServiceId {
        name: "test.port",
        major: 1,
    };
    type Api = usize;
}
fn setup(width: usize) -> (Kernel, ServiceHandle<Port>, TaskScope<'static>) {
    let (tx, rx) = mpsc::channel();
    let mut b = KernelBuilder::with_service_channels();
    b.blocking_pool(BlockingLimits::new(
        n(1),
        QueueLimits::new(1000, 2000).unwrap(),
    ))
    .task_limit(n(1024))
    .kernel_task_limit(n(1024));
    let schedule = ServiceSchedule::new(
        Concurrency::Limited(n(width)),
        Replication::Singleton,
        n(1),
        n(width),
        QueueLimits::new(2, 100).unwrap(),
    )
    .unwrap();
    b.register(
        Manifest::new("p").provides::<Port>(0).scheduled(schedule),
        move |ctx| {
            tx.send(ctx.task_scope()?)?;
            ctx.publish::<Port>(Box::new(42))
        },
    )
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let h = k.service::<Port>("app").unwrap();
    (k, h, rx.recv_timeout(WAIT).unwrap())
}

#[test]
fn unmodified_provider_is_guarded_without_sdk_or_manifest_changes() {
    let mut b = KernelBuilder::with_service_channels();
    b.register(Manifest::new("p").provides::<Port>(0), |ctx| {
        ctx.publish::<Port>(Box::new(7))
    })
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let h = k.service::<Port>("app").unwrap();
    let mut held = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(step(&mut held).is_pending());
    assert_eq!(
        h.call(|p, _| *p),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    assert_eq!(h.load().unwrap().unwrap().running, 1);
    drop(held);
    assert_eq!(h.call(|p, _| *p), Ok(7));
    assert_eq!(k.blocking_load(), None);
}

#[test]
fn reclaimed_queue_cells_preserve_fifo_order_and_accounting() {
    let mut b = KernelBuilder::with_service_channels();
    b.service_backpressure(false); // Exercise strict byte and item limits.
    b.default_service_channel(ChannelLimits::new(
        n(5),
        QueueLimits::new(1000, 4000).unwrap(),
    ));
    b.register(Manifest::new("p").provides::<Port>(0), |ctx| {
        ctx.publish::<Port>(Box::new(7))
    })
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let h = k.service::<Port>("app").unwrap();
    let mut held = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(step(&mut held).is_pending());
    let req = |i| {
        Box::pin(
            h.call_async_with(CallOptions::default().with_payload_bytes(4), move |_, _| {
                Box::pin(async move { i })
            }),
        )
    };
    let mut jobs: Vec<_> = (0..1000).map(|i| (i, req(i))).collect();
    for (_, f) in &mut jobs {
        assert!(step(f).is_pending());
    }
    assert_eq!(
        step(&mut req(-1)),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)))
    );
    jobs.retain(|(i, _)| i % 2 == 0);
    for i in 1000..1500 {
        let mut f = req(i);
        assert!(step(&mut f).is_pending());
        jobs.push((i, f));
    }
    let load = h.load().unwrap().unwrap();
    assert_eq!(
        (load.queued, load.queued_bytes, load.cancelled),
        (1000, 4000, 500)
    );
    drop(held);
    for (i, mut job) in jobs {
        assert_eq!(step(&mut job), Poll::Ready(Ok(i)));
    }
    let load = h.load().unwrap().unwrap();
    assert_eq!(
        (
            load.running,
            load.queued,
            load.queued_bytes,
            load.peak_running
        ),
        (0, 0, 0, 1)
    );
}

#[test]
fn roots_children_and_service_calls_compete_for_one_channel() {
    let (k, h, root) = setup(1);
    let child = root.child().unwrap();
    let mut active = Box::pin(root.run(|_| pending::<()>()));
    assert!(step(&mut active).is_pending());
    assert_eq!(
        h.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    let mut queued = Box::pin(child.run(|_| async { panic!("cancelled callback entered") }));
    let mut normal = Box::pin(h.call_async(|p, _| Box::pin(async { *p })));
    assert!(step(&mut queued).is_pending());
    assert!(step(&mut normal).is_pending());
    assert_eq!((root.load().running, root.load().queued), (1, 2));
    assert_eq!(root.status().outstanding, 2);
    assert_eq!(root.load(), h.load().unwrap().unwrap());
    let mut overflow = Box::pin(child.run(|_| async { panic!("cancelled sender ran") }));
    assert!(step(&mut overflow).is_pending());
    assert_eq!((root.load().queued, root.load().backpressured), (2, 1));
    drop(overflow);
    assert_eq!(root.load().backpressured, 0);
    assert_eq!(root.status().outstanding, 2);
    drop(active); // first waiter has a grant, but has not started
    child.cancel();
    assert_eq!(step(&mut queued), Poll::Ready(Err(CANCELLED)));
    assert_eq!(step(&mut normal), Poll::Ready(Ok(42)));
    assert_eq!(root.status().outstanding, 0);
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
    assert_eq!(finish(root.run(|_| async { 8 })), Ok(8));
}

#[test]
fn nested_work_borrows_once_even_with_a_derived_ctx() {
    for width in [1, 2] {
        let (_k, h, _root) = setup(width);
        h.call(|_, ctx| {
            let group = ctx.task_scope().unwrap();
            let derived = ctx.with_timeout(WAIT);
            let second = derived.task_scope().unwrap();
            let mut first = Box::pin(group.run(|_| pending::<()>()));
            assert!(step(&mut first).is_pending());
            assert_eq!(group.load().running, 1);
            let mut other = Box::pin(second.run(|_| pending::<()>()));
            if width == 2 {
                assert!(step(&mut other).is_pending());
            }
            let error = finish(second.run(|_| async {}));
            assert_eq!(
                error,
                Err(CallError::Scheduling(ScheduleError::WouldDeadlock))
            );
            assert_eq!(group.load().running, width);
            drop(first);
            assert_eq!(finish(second.run(|_| async { 5 })), Ok(5));
            drop(other);
            assert_eq!(group.load().running, 1);
            assert_eq!(group.load().peak_running, width);
            assert!(matches!(
                ctx.with_timeout(Duration::ZERO).task_scope(),
                Err(CallError::Scheduling(ScheduleError::DeadlineExceeded))
            ));
        })
        .unwrap();
        assert_eq!(h.load().unwrap().unwrap().running, 0);
    }
}

#[test]
fn cancelling_a_branch_wakes_only_its_descendants_and_join_waits_for_drop() {
    let (_k, _h, root) = setup(2);
    let left = root.child().unwrap();
    let leaf = left.child().unwrap();
    let right = root.child().unwrap();
    let mut a = Box::pin(leaf.run(|_| pending::<()>()));
    let mut b = Box::pin(right.run(|_| pending::<()>()));
    let (tx, rx) = mpsc::channel();
    let wake = Waker::from(Arc::new(Notify(tx)));
    assert!(
        a.as_mut()
            .poll(&mut Context::from_waker(&wake))
            .is_pending()
    );
    assert!(step(&mut b).is_pending());
    left.cancel();
    assert!(leaf.status().cancelled);
    assert!(!right.status().cancelled);
    rx.recv_timeout(WAIT).unwrap();
    let mut join = Box::pin(left.join());
    assert!(step(&mut join).is_pending());
    assert_eq!(step(&mut a), Poll::Ready(Err(CANCELLED)));
    assert!(step(&mut join).is_ready());
    assert_eq!((root.status().outstanding, root.load().running), (1, 1));
    let mut drain = Box::pin(root.join());
    assert!(step(&mut drain).is_pending());
    assert!(right.status().closed && !right.status().cancelled);
    assert!(matches!(right.child(), Err(CANCELLED)));
    assert_eq!(finish(right.run(|_| async {})), Err(CANCELLED));
    drop(b);
    assert!(step(&mut drain).is_ready());
    assert_eq!(root.status().peak_outstanding, 2);
}

#[test]
fn dropped_parent_cannot_orphan_work_and_panics_release_admission() {
    let (k, h, root) = setup(1);
    let child = root.child().unwrap();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = finish(child.run(|_| async { panic!("intentional") }));
    }));
    assert!(failure.is_err());
    assert_eq!(
        (
            child.status().outstanding,
            h.load().unwrap().unwrap().running
        ),
        (0, 0)
    );
    let mut running = Box::pin(child.run(|_| pending::<()>()));
    assert!(step(&mut running).is_pending());
    drop(root);
    assert_eq!(step(&mut running), Poll::Ready(Err(CANCELLED)));
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
}

#[test]
fn plugin_withdrawal_seals_its_tree_without_poisoning_the_next_activation() {
    let (tx, rx) = mpsc::channel();
    let mut b = KernelBuilder::with_service_channels();
    b.register(Manifest::new("p").provides::<Port>(0), move |ctx| {
        tx.send(ctx.task_scope()?)?;
        ctx.publish::<Port>(Box::new(42))
    })
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let old = rx.recv_timeout(WAIT).unwrap();
    let mut running = Box::pin(old.run(|_| pending::<()>()));
    assert!(step(&mut running).is_pending());
    k.close_scope("app");
    assert!(old.status().cancelled);
    assert!(step(&mut Box::pin(old.join())).is_pending());
    assert_eq!(step(&mut running), Poll::Ready(Err(CANCELLED)));
    assert_eq!(k.collect_scope_retired("app", WAIT).unwrap().pending, 0);
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let new = rx.recv_timeout(WAIT).unwrap();
    old.cancel();
    assert_eq!(finish(old.run(|_| async {})), Err(CANCELLED));
    assert_eq!(finish(new.run(|_| async { 13 })), Ok(13));
}

#[test]
fn group_cancellation_compacts_once_and_preserves_surviving_job_order() {
    let (k, _h, root) = setup(1);
    let drop_group = root.child().unwrap();
    let keep = root.child().unwrap();
    let (ready, started) = mpsc::channel();
    let (go, release) = mpsc::channel();
    root.spawn_blocking("hold", 0, move |_| {
        ready.send(())?;
        release.recv_timeout(WAIT)?;
        Ok(())
    })
    .unwrap();
    started.recv_timeout(WAIT).unwrap();
    let (tx, rx) = mpsc::channel();
    for i in 0..1000 {
        let send = tx.clone();
        let g = if i % 4 == 0 { &keep } else { &drop_group };
        g.spawn_blocking("queued", 2, move |_| {
            send.send(i)?;
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(
        keep.spawn_blocking("overflow", 2, |_| Ok(())),
        Err(CallError::Scheduling(ScheduleError::QueueFull))
    );
    assert_eq!(root.status().outstanding, 1001);
    finish(drop_group.cancel_and_wait());
    let load = k.blocking_load().unwrap();
    assert_eq!(
        (load.running, load.queued, load.queued_bytes, load.cancelled),
        (1, 250, 500, 750)
    );
    let usage = k.scope_usage("app").unwrap();
    assert_eq!((usage.managed_tasks, usage.queued_tasks), (1, 250));
    assert_eq!(root.status().outstanding, 251);
    go.send(()).unwrap();
    finish(root.join());
    assert_eq!(
        rx.try_iter().collect::<Vec<_>>(),
        (0..1000).step_by(4).collect::<Vec<_>>()
    );
    assert_eq!(k.scope_usage("app").unwrap().managed_tasks, 0);
    assert_eq!(k.blocking_load().unwrap().running, 0);
}

#[test]
fn cancellation_waits_for_running_code_and_propagates_through_task_ctx() {
    let (k, _h, root) = setup(1);
    let (tx, rx) = mpsc::channel();
    let (go, release) = mpsc::channel();
    root.spawn_blocking("cooperative", 1, move |task| {
        let child = task.task_scope()?;
        task.with_services(|ctx| {
            let nested = ctx.task_scope().unwrap();
            tx.send(0).unwrap();
            assert!(task.wait(WAIT));
            assert!(ctx.cancelled() && child.status().cancelled && nested.status().cancelled);
            assert!(matches!(ctx.task_scope(), Err(CANCELLED)));
            assert_eq!(ctx.spawn_task("stale", |_| Ok(())), Err(CANCELLED));
            assert_eq!(
                ctx.spawn_critical_task_async("stale", |_| Box::pin(async { Ok(()) })),
                Err(CANCELLED)
            );
            assert_eq!(
                ctx.spawn_blocking("after-cancel", 0, |_| Ok(())),
                Err(CANCELLED)
            );
            tx.send(1).unwrap();
        })?;
        release.recv_timeout(WAIT)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), 0);
    root.cancel();
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), 1);
    let mut join = Box::pin(root.join());
    assert!(step(&mut join).is_pending());
    assert_eq!(k.blocking_load().unwrap().running, 1);
    go.send(()).unwrap();
    finish(join);
    assert_eq!(k.blocking_load().unwrap().running, 0);
    assert_eq!(k.scope_usage("app").unwrap().managed_tasks, 0);
}

#[test]
fn queued_work_does_not_charge_global_quota_or_pin_a_retired_revision() {
    let (tx, rx) = mpsc::channel();
    let mut b = KernelBuilder::with_service_channels();
    b.kernel_call_limit(n(1))
        .scope_call_limit(n(1))
        .default_service_channel(ChannelLimits::new(n(1), QueueLimits::new(2, 8).unwrap()));
    b.register(Manifest::new("p").provides::<Port>(0), move |ctx| {
        tx.send(ctx.task_scope()?)?;
        ctx.publish::<Port>(Box::new(13))
    })
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let root = rx.recv_timeout(WAIT).unwrap();
    let h = k.service::<Port>("app").unwrap();
    let mut active = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(step(&mut active).is_pending());
    let mut first = Box::pin(root.run(|_| async { 12 }));
    let mut second = Box::pin(root.run(|_| async { 23 }));
    assert!(step(&mut first).is_pending());
    assert!(step(&mut second).is_pending());
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 1);
    assert_eq!(root.load().queued, 2);
    drop(active);
    assert_eq!(step(&mut first), Poll::Ready(Ok(12)));
    // The last grant has not been polled. The kernel can reclaim the
    // activation without waiting for that executor to poll it again.
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
    k.close_scope("app");
    assert_eq!(k.collect_scope_retired("app", WAIT).unwrap().pending, 0);
    assert_eq!(step(&mut second), Poll::Ready(Err(CANCELLED)));
    assert_eq!((root.load().running, root.load().queued), (0, 0));
}

#[test]
fn adapter_can_supply_a_missing_declaration_but_cannot_raise_an_existing_limit() {
    let mut b = KernelBuilder::with_service_channels();
    let parallel = ServiceSchedule::new(
        Concurrency::Limited(n(4)),
        Replication::Singleton,
        n(1),
        n(4),
        QueueLimits::NONE,
    )
    .unwrap();
    assert!(b.declare_service_schedule("unknown", parallel).is_err());
    b.register(Manifest::new("p").provides::<Port>(0), |ctx| {
        ctx.publish::<Port>(Box::new(1))
    })
    .unwrap();
    b.register(
        Manifest::new("q")
            .provides_named::<Port>("q", 0)
            .scheduled(ServiceSchedule::default()),
        |ctx| ctx.publish_named::<Port>("q", Box::new(2)),
    )
    .unwrap();
    assert!(b.declare_service_schedule("q", parallel).is_err());
    b.declare_service_schedule("p", parallel).unwrap();
    assert!(b.declare_service_schedule("p", parallel).is_err());
    b.default_service_channel(ChannelLimits::new(n(2), QueueLimits::NONE));
    let k = b.build();
    k.commit(k.prepare("app", &["p", "q"]).unwrap()).unwrap();
    let h = k.service::<Port>("app").unwrap();
    let mut first = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(step(&mut first).is_pending());
    h.call(|_, _| {
        assert_eq!(
            h.call(|_, _| ()),
            Err(CallError::Scheduling(ScheduleError::Busy))
        );
    })
    .unwrap();
    assert_eq!(h.load().unwrap().unwrap().peak_running, 2);
}
