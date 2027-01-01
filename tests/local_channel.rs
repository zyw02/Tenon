#![cfg(all(feature = "scheduling", feature = "contract-metadata"))]
use kernel::{
    CallError, ChannelLimits, Concurrency, Kernel, KernelBuilder, Load, Manifest, QueueLimits,
    Replication, ScheduleError, Service, ServiceHandle, ServiceId, ServiceSchedule, Target,
};
use std::{
    future::pending,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

struct Store;
#[cfg(feature = "ctx")]
#[test]
fn worker_callbacks_and_private_services_share_one_slot() {
    use kernel::{ScopeLabel, ServiceKey};
    let mut b = KernelBuilder::with_service_channels();
    let labels = [(ServiceKey::named(Store::ID, "private"), ScopeLabel::new())];
    b.register(
        Manifest::new("store")
            .with_dynamic_lookups()
            .provide::<Store>(0)
            .uses_optional_named::<Store>("private", 0),
        move |ctx| {
            ctx.provide::<Store>(Box::new(1))?;
            ctx.isolate_keys(&labels)
                .provide_named::<Store>("private", Box::new(23))
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["store"])).unwrap();
    k.service::<Store>("s")
        .unwrap()
        .call(|_, ctx| {
            let (lease, edits) = ctx.invocation_edits().unwrap();
            let private = lease.isolate_keys(&labels);
            let read = || private.with_dependency_named::<Store, _>("private", |value, _| *value);
            assert_eq!(read().unwrap(), 23);
            let group = edits.task_scope(None).unwrap();
            let mut wait = Box::pin(group.run(|_| pending::<()>()));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            assert!(matches!(
                read(),
                Err(CallError::Scheduling(ScheduleError::WouldDeadlock))
            ));
            drop(wait);
            assert_eq!(read().unwrap(), 23);
            assert_eq!(group.load().peak_running, 1);
        })
        .unwrap();
}

#[cfg(feature = "ctx")]
#[test]
fn multiple_worker_scopes_borrow_one_real_slot_and_die_with_the_call() {
    let mut b = KernelBuilder::with_service_channels();
    b.register(Manifest::new("store").provide::<Store>(0), |c| {
        c.provide::<Store>(Box::new(1))
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["store"])).unwrap();
    let service = k.service::<Store>("s").unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let mut call = Box::pin(service.call_async(|_, ctx| {
        Box::pin(async move {
            let mut cx = Context::from_waker(Waker::noop());
            let (valid, edits) = ctx.invocation_edits().unwrap();
            let top = edits.task_scope(None).unwrap();
            let sibling = edits.task_scope(None).unwrap();
            let mut first = Box::pin(top.run(|_| pending::<()>()));
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert_eq!(top.status().outstanding, 1);
            let mut second = Box::pin(sibling.run(|_| async { 21 }));
            assert!(matches!(
                second.as_mut().poll(&mut cx),
                Poll::Ready(Err(CallError::Scheduling(ScheduleError::WouldDeadlock)))
            ));
            assert_eq!(top.load().peak_running, 1);
            drop(first);
            let mut next = Box::pin(sibling.run(|_| async { 42 }));
            assert!(matches!(next.as_mut().poll(&mut cx), Poll::Ready(Ok(42))));
            let mut active = Box::pin(top.run(|_| pending::<()>()));
            assert!(active.as_mut().poll(&mut cx).is_pending());
            drop(valid);
            assert!(matches!(active.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
            assert!(edits.task_scope(None).is_err());
            assert!(top.child().is_err());
            assert_eq!(top.status().outstanding, 0);
            let native = ctx.task_scope().unwrap();
            let mut returned = Box::pin(native.run(|_| async { 19 }));
            assert!(matches!(
                returned.as_mut().poll(&mut cx),
                Poll::Ready(Ok(19))
            ));
        })
    }));
    assert!(matches!(call.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
}

#[cfg(feature = "ctx")]
#[test]
fn owner_thread_edits_require_the_live_invocation_and_its_generation() {
    let mut builder = KernelBuilder::with_service_channels();
    builder
        .register(
            Manifest::new("store")
                .with_dynamic_lookups()
                .provide::<Store>(0),
            |c| c.provide::<Store>(Box::new(1)),
        )
        .unwrap();
    builder
        .register(Manifest::new("other"), |_| Ok(()))
        .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("s", Target::from_ids(&["store"]))
        .unwrap();
    let store = kernel.service::<Store>("s").unwrap();
    let edits = store
        .call(|original, ctx| {
            let (valid, edits) = ctx.invocation_edits().unwrap();
            edits.set::<Store>(&[], None, Box::new(2)).unwrap();
            assert_eq!(*original, 1);
            drop(valid);
            edits
        })
        .unwrap();
    assert!(edits.set::<Store>(&[], None, Box::new(3)).is_err());
    store
        .call(|current, ctx| {
            assert_eq!(*current, 2);
            let (_valid, edits) = ctx.invocation_edits().unwrap();
            kernel
                .set_target("s", Target::from_ids(&["store", "other"]))
                .unwrap();
            assert!(edits.set::<Store>(&[], None, Box::new(4)).is_err());
            assert!(edits.effect(|| Ok(())).is_err());
        })
        .unwrap();
    assert_eq!(store.call(|value, _| *value).unwrap(), 2);
}
impl Service for Store {
    const ID: ServiceId = ServiceId {
        name: "store",
        major: 1,
    };
    type Api = u32;
}
fn n(i: usize) -> NonZeroUsize {
    NonZeroUsize::new(i).unwrap()
}
fn host(setup: impl FnOnce(&mut KernelBuilder)) -> (Kernel, ServiceHandle<Store>) {
    let mut b = KernelBuilder::with_service_channels();
    setup(&mut b);
    let schedule = ServiceSchedule::new(
        Concurrency::Limited(n(3)),
        Replication::Singleton,
        n(1),
        n(4),
        QueueLimits::new(6, 300).unwrap(),
    )
    .unwrap();
    b.service_channel(
        "store",
        ChannelLimits::new(n(2), QueueLimits::new(2, 200).unwrap()),
    );
    b.register(
        Manifest::new("store")
            .provides::<Store>(0)
            .scheduled(schedule),
        |c| c.publish::<Store>(Box::new(33)),
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["store"])).unwrap();
    let s = k.service::<Store>("app").unwrap();
    (k, s)
}
#[cfg(feature = "ctx")]
#[test]
fn cancelling_an_owner_call_preserves_the_credit_until_the_last_external_exit() {
    let (_k, service) = host(|_| {});
    let load = || service.load().unwrap().unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let mut other = Box::pin(service.call_async(|_, _| Box::pin(pending::<()>())));
    assert!(other.as_mut().poll(&mut cx).is_pending());

    let (tx, rx) = std::sync::mpsc::channel();
    let mut current = Box::pin(service.call_async(move |_, ctx| {
        let (lease, _) = ctx.invocation_edits().unwrap();
        let borrowed = lease.isolate_keys(&[]).hold_execution().unwrap();
        tx.send((ctx.hold_execution().unwrap(), borrowed)).unwrap();
        Box::pin(pending::<()>())
    }));
    assert!(current.as_mut().poll(&mut cx).is_pending());
    let (owner, borrowed) = rx.recv_timeout(Duration::from_secs(1)).unwrap();
    drop(current);
    assert_eq!(load().running, 2);
    let mut next = Box::pin(service.call_async(|_, _| Box::pin(async { 77 })));
    let flag = Arc::new(Flag(AtomicBool::new(false)));
    let waker = Waker::from(flag.clone());
    let mut wake = Context::from_waker(&waker);
    assert!(next.as_mut().poll(&mut wake).is_pending());
    assert_eq!(load().queued, 1);
    drop(owner);
    assert!(!flag.0.load(Ordering::Acquire));
    assert_eq!((load().running, load().queued), (2, 1));
    std::thread::spawn(move || drop(borrowed)).join().unwrap();
    assert!(flag.0.load(Ordering::Acquire));
    assert_eq!(next.as_mut().poll(&mut wake), Poll::Ready(Ok(77)));
    drop(other);
    assert_eq!(
        (load().running, load().pending(), load().queued_bytes),
        (0, 0, 0)
    );

    // If the worker finishes first, only the original caller can release.
    assert_eq!(
        service.call(|_, ctx| {
            drop(ctx.hold_execution().unwrap());
            load().running
        }),
        Ok(1)
    );
    assert_eq!(load().running, 0);
}

#[test]
fn a_transfer_excludes_native_entry_until_the_worker_drains() {
    let (k, s) = host(|_| {});
    let alias = k.service::<Store>("app").unwrap();
    let transfer = s.delegate_local().unwrap();
    assert_eq!(transfer.schedule().queue_limits(), (2, 200));
    assert_eq!(transfer.schedule().initial_concurrency().get(), 2);
    assert_eq!(alias.load().unwrap().unwrap().ready_replicas, 0);
    let busy = CallError::Scheduling(ScheduleError::Busy);
    assert_eq!(
        alias.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    let mut future = Box::pin(alias.call_async(|_, _| Box::pin(async { 42 })));
    assert_eq!(
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(busy))
    );
    assert!(matches!(
        alias.delegate_local(),
        Err(CallError::Scheduling(ScheduleError::Busy))
    ));
    let load = Load {
        peak_running: 2,
        peak_queued: 2,
        peak_queued_bytes: 80,
        admitted: 7,
        rejected: 1,
        ..Load::default()
    };
    for invalid in [
        Load { running: 1, ..load },
        Load { queued: 1, ..load },
        Load {
            queued_bytes: 1,
            ..load
        },
        Load {
            peak_running: 3,
            ..load
        },
        Load {
            peak_queued: 3,
            ..load
        },
        Load {
            peak_queued_bytes: 201,
            ..load
        },
        Load {
            admitted: 0,
            ..load
        },
        Load {
            peak_running: 1,
            ..load
        },
    ] {
        assert!(transfer.check_drain(&invalid).is_err());
    }
    transfer.drained(load).unwrap();
    assert_eq!(alias.call(|x, _| *x), Ok(33));
    let counts = s.load().unwrap().unwrap();
    assert_eq!(
        (counts.ready_replicas, counts.admitted, counts.rejected),
        (1, 8, 3)
    );
    assert_eq!(counts.peak_queued_bytes, 80);
}
#[test]
fn a_worker_grant_cannot_discard_sender_limits() {
    let mut b = KernelBuilder::with_service_channels();
    b.service_channel(
        "store",
        ChannelLimits::new(n(1), QueueLimits::NONE).with_sender_limits(Some(1), None),
    );
    b.register(Manifest::new("store").provide::<Store>(0), |ctx| {
        ctx.provide::<Store>(Box::new(33))
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["store"])).unwrap();
    let store = k.service::<Store>("s").unwrap();
    assert!(matches!(
        store.delegate_local(),
        Err(CallError::Scheduling(ScheduleError::Unsupported))
    ));
    assert_eq!(store.call(|v, _| *v), Ok(33));
}

#[test]
fn no_transfer_while_a_native_permit_is_held() {
    let (_k, s) = host(|_| {});
    let mut held = Box::pin(s.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(
        held.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(matches!(
        s.delegate_local(),
        Err(CallError::Scheduling(ScheduleError::Busy))
    ));
    drop(held);
    s.delegate_local().unwrap().worker_exited();
    assert_eq!(s.call(|x, _| *x), Ok(33));
}
#[test]
fn losing_the_link_is_not_evidence_of_drain() {
    let (k, s) = host(|_| {});
    drop(s.delegate_local().unwrap());
    assert_eq!(
        s.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    assert!(s.delegate_local().is_err());
    k.set_target("app", Target::default()).unwrap();
    k.set_target("app", Target::from_ids(&["store"])).unwrap();
    assert!(s.call(|_, _| ()).is_err());
    assert_eq!(k.service::<Store>("app").unwrap().call(|x, _| *x), Ok(33));
}
struct Flag(AtomicBool);
impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}
#[test]
fn withdrawal_wakes_the_owner_and_pins_the_original_activation_until_ack() {
    let (k, s) = host(|_| {});
    let mut grant = s.delegate_local().unwrap();
    let flag = Arc::new(Flag(AtomicBool::new(false)));
    let waker = Waker::from(flag.clone());
    let mut cx = Context::from_waker(&waker);
    let mut revoked = Box::pin(grant.revoked());
    assert!(revoked.as_mut().poll(&mut cx).is_pending());
    k.set_target("app", Target::default()).unwrap();
    assert!(flag.0.load(Ordering::Acquire));
    assert!(revoked.as_mut().poll(&mut cx).is_ready());
    drop(revoked);
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 1);
    grant.drained(Load::default()).unwrap();
    assert_eq!(k.collect_retired(Duration::from_secs(2)).pending, 0);
}
#[test]
fn scope_and_kernel_call_quotas_require_per_call_admission() {
    for global in [false, true] {
        let (_k, s) = host(|b| {
            if global {
                b.kernel_call_limit(n(2));
            } else {
                b.scope_call_limit(n(2));
            }
        });
        assert!(matches!(
            s.delegate_local(),
            Err(CallError::Scheduling(ScheduleError::Unsupported))
        ));
        assert_eq!(s.call(|x, _| *x), Ok(33));
    }
}

fn striped_host() -> (Kernel, ServiceHandle<Store>) {
    let mut builder = KernelBuilder::with_service_channels();
    let policy = ServiceSchedule::new(
        Concurrency::Unlimited,
        Replication::Singleton,
        n(1),
        n(11),
        QueueLimits::new(5, 20).unwrap(),
    )
    .unwrap();
    builder
        .register(
            Manifest::new("cache")
                .provides::<Store>(0)
                .scheduled(policy),
            |c| c.provide::<Store>(Box::new(1)),
        )
        .unwrap();
    let k = builder.build();
    k.set_target("app", Target::from_ids(&["cache"])).unwrap();
    let h = k.service::<Store>("app").unwrap();
    (k, h)
}

#[cfg(feature = "ctx")]
#[test]
fn simultaneous_exit_and_cancellation_return_one_stripe_and_allow_delegation() {
    use std::sync::mpsc;

    let (_k, store) = striped_host();
    let load = || store.load().unwrap().unwrap();
    let unused = store
        .call(|_, ctx| {
            let (_lender, edits) = ctx.invocation_edits().unwrap();
            edits
        })
        .unwrap();
    assert!(unused.task_scope(None).is_err());
    assert_eq!(load().running, 0);

    let (send, owner) = mpsc::channel();
    let (go, start) = mpsc::channel();
    let (done, exited) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    let rounds = 64;
    std::thread::scope(|threads| {
        threads.spawn(move || {
            for _ in 0..rounds {
                let hold = owner.recv_timeout(timeout).unwrap();
                start.recv_timeout(timeout).unwrap();
                drop(hold);
                done.send(()).unwrap();
            }
        });
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..rounds {
            let mut task = Box::pin(store.call_async(|_, ctx| {
                send.send(ctx.hold_execution().unwrap()).unwrap();
                Box::pin(pending::<()>())
            }));
            assert!(task.as_mut().poll(&mut cx).is_pending());
            assert_eq!(load().running, 1);
            go.send(()).unwrap();
            drop(task);
            exited.recv_timeout(timeout).unwrap();
            assert_eq!((load().running, load().pending()), (0, 0));
        }
    });
    assert_eq!(load().admitted, rounds + 1);
    assert!(store.delegate_local().is_ok());
}

#[test]
fn delegating_an_unused_service_excludes_the_first_native_call() {
    let (_k, h) = striped_host();
    assert_eq!(h.load().unwrap().unwrap().admitted, 0);
    let transfer = h.delegate_local().unwrap();
    assert_eq!(
        h.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    transfer.drained(Load::default()).unwrap();
    assert_eq!(h.call(|x, _| *x), Ok(1));
    let load = h.load().unwrap().unwrap();
    assert_eq!((load.running, load.admitted, load.rejected), (0, 1, 1));
}

#[test]
fn delegation_collects_live_stripes_and_closes_local_entry_until_drain() {
    let (_k, h) = striped_host();
    let mut f = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(
        f.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let acquired = h.delegate_local();
    let failed = matches!(acquired, Err(CallError::Scheduling(ScheduleError::Busy)));
    // Release before asserting so an intentionally broken guard remains testable.
    drop(f);
    assert!(failed);
    let transfer = h.delegate_local().unwrap();
    assert_eq!(
        h.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    transfer.drained(Load::default()).unwrap();
    assert_eq!(h.call(|x, _| *x), Ok(1));
    let load = h.load().unwrap().unwrap();
    assert_eq!((load.running, load.admitted, load.rejected), (0, 2, 1));
}
