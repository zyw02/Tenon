//! AIOS observations paired with behavior_compare/cordis.test.mjs.
//! These assert native behavior; passing does not mean the two runtimes agree.

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use aios_kernel::{
    CallError, ComponentEvents, Kernel, KernelBuilder, Manifest, Service, ServiceId, Topic, TopicId,
};

struct Changed;
impl Topic for Changed {
    const ID: TopicId = TopicId {
        name: "parity.changed",
        major: 1,
    };
    type Payload = u64;
}

macro_rules! service {
    ($marker:ident, $name:literal, $api:ty) => {
        struct $marker;
        impl Service for $marker {
            const ID: ServiceId = ServiceId {
                name: $name,
                major: 1,
            };
            type Api = $api;
        }
    };
}

service!(Events, "parity.events", ComponentEvents);
service!(A, "parity.a", u64);
service!(B, "parity.b", u64);
service!(Consumer, "parity.consumer", ());

fn assemble(kernel: &Kernel, scope: &str, components: &[&'static str]) {
    kernel
        .commit(kernel.prepare(scope, components).unwrap())
        .unwrap();
}

fn register_a(builder: &mut KernelBuilder, id: &'static str, value: u64) {
    builder
        .register(Manifest::new(id).provides::<A>(0), move |ctx| {
            ctx.publish::<A>(Box::new(value))
        })
        .unwrap();
}

fn register_b(builder: &mut KernelBuilder, id: &'static str, value: u64) {
    builder
        .register(Manifest::new(id).provides::<B>(0), move |ctx| {
            ctx.publish::<B>(Box::new(value))
        })
        .unwrap();
}

#[test]
fn emit_return_boundary() {
    let inline_seen = Arc::new(AtomicUsize::new(0));
    let observed = inline_seen.clone();
    let mut builder = KernelBuilder::new();
    builder
        .register(
            Manifest::new("messenger")
                .provides::<Events>(0)
                .emits::<Changed>()
                .observes::<Changed>(),
            move |ctx| {
                let seen = observed.clone();
                ctx.on::<Changed>(move |payload| {
                    assert_eq!(*payload, 7);
                    seen.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })?;
                ctx.publish::<Events>(Box::new(ctx.events()))
            },
        )
        .unwrap();
    let kernel = builder.build();
    assemble(&kernel, "app", &["messenger"]);
    let events = kernel
        .service::<Events>("app")
        .unwrap()
        .call(|bus, _| bus.clone())
        .unwrap();
    let mut subscription = events.subscribe::<Changed>().unwrap();
    let mut read = pin!(subscription.wait_async());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(read.as_mut().poll(&mut cx).is_pending());
    events.emit::<Changed>(&7).unwrap();
    assert_eq!(inline_seen.load(Ordering::Relaxed), 1);
    assert!(read.as_mut().poll(&mut cx).is_pending());

    // The subscriber cannot make progress on this executor without another poll.
    let sequence = events.publish::<Changed>(42).unwrap();
    let Poll::Ready(Ok(batch)) = read.as_mut().poll(&mut cx) else {
        panic!("expected the published message on the next subscriber poll");
    };
    assert!(!batch.lagged);
    assert_eq!(batch.messages.len(), 1);
    assert_eq!(batch.messages[0].sequence, sequence);
    assert_eq!(*batch.messages[0].payload, 42);
    assert_eq!(inline_seen.load(Ordering::Relaxed), 1);
}

#[test]
fn dependency_withdrawal() {
    let mut builder = KernelBuilder::new();
    register_a(&mut builder, "primary", 1);
    register_a(&mut builder, "fallback", 2);
    register_b(&mut builder, "healthy", 9);
    let cleanups = Arc::new(AtomicUsize::new(0));
    let owner = cleanups.clone();
    builder
        .register(
            Manifest::new("consumer")
                .requires::<A>(0)
                .provides::<Consumer>(0),
            move |ctx| {
                let owner = owner.clone();
                ctx.defer(move |_| {
                    owner.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                });
                ctx.publish::<Consumer>(Box::new(()))
            },
        )
        .unwrap();
    let kernel = builder.build();
    assemble(&kernel, "app", &["primary", "consumer", "healthy"]);
    let old = kernel.service::<Consumer>("app").unwrap();
    let health = kernel.service::<B>("app").unwrap();
    assert_eq!(
        old.call(|_, ctx| ctx.with_dependency::<A, _>(|a, _| *a)),
        Ok(Ok(1))
    );

    let ready = Arc::new(AtomicBool::new(false));
    let resume = ready.clone();
    let mut admitted = pin!(old.call_async(move |_, ctx| Box::pin(async move {
        poll_fn(|_| {
            if resume.load(Ordering::Relaxed) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        ctx.with_dependency::<A, _>(|_, _| panic!("entered withdrawn provider"))
    })));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(admitted.as_mut().poll(&mut cx).is_pending());

    let snapshot = kernel.registry("app").unwrap();
    let report = kernel.begin_availability_observation(&snapshot).unwrap();
    kernel
        .report_availability(report, &["consumer", "healthy"])
        .unwrap();
    assert!(kernel.service::<Consumer>("app").is_none());
    assert_eq!(old.call(|_, _| ()), Err(CallError::Withdrawn("consumer")));
    assert_eq!(health.call(|b, _| *b), Ok(9));
    assert_eq!(cleanups.load(Ordering::Relaxed), 0);
    ready.store(true, Ordering::Relaxed);
    assert_eq!(
        admitted.as_mut().poll(&mut cx),
        Poll::Ready(Ok(Err(CallError::Withdrawn("primary"))))
    );

    let snapshot = kernel.registry("app").unwrap();
    let report = kernel.begin_availability_observation(&snapshot).unwrap();
    let recovered = ["fallback", "consumer", "healthy"];
    kernel.report_availability(report, &recovered).unwrap();
    assert!(kernel.service::<Consumer>("app").is_none());
    assemble(&kernel, "app", &recovered);
    let current = kernel.service::<Consumer>("app").unwrap();
    assert_eq!(
        current.call(|_, ctx| ctx.with_dependency::<A, _>(|a, _| *a)),
        Ok(Ok(2))
    );
    assert_eq!(health.call(|b, _| *b), Ok(9));
    assert_eq!(
        kernel
            .collect_scope_retired("app", Duration::ZERO)
            .unwrap()
            .pending,
        0
    );
    assert_eq!(cleanups.load(Ordering::Relaxed), 1);
    assert!(old.call(|_, _| ()).is_err());
}

#[test]
fn single_key_isolation() {
    let mut builder = KernelBuilder::new();
    register_a(&mut builder, "base-a", 1);
    register_a(&mut builder, "isolated-a", 2);
    register_b(&mut builder, "base-b", 9);
    let kernel = builder.build();
    assemble(&kernel, "base", &["base-a", "base-b"]);
    assemble(&kernel, "other", &["isolated-a"]);
    let base_a = kernel.service::<A>("base").unwrap();
    let base_b = kernel.service::<B>("base").unwrap();
    assert_eq!(base_a.call(|a, _| *a), Ok(1));
    assert_eq!(base_b.call(|b, _| *b), Ok(9));
    assert_eq!(kernel.service::<A>("other").unwrap().call(|a, _| *a), Ok(2));
    // Unlike Cordis isolate(A), an AIOS scope does not inherit B.
    assert!(kernel.service::<B>("other").is_none());
    assemble(&kernel, "other", &["isolated-a", "base-b"]);
    assert_eq!(kernel.service::<B>("other").unwrap().call(|b, _| *b), Ok(9));
    assert_eq!(base_a.call(|a, _| *a), Ok(1));
    assert_eq!(base_b.call(|b, _| *b), Ok(9));
}
