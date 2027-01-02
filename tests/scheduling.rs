#![cfg(feature = "scheduling")]
//! No sleeps for ordering: poll admission explicitly or use handshake channels.
use kernel::{
    BlockingLimits, CallError, CallOptions, ComponentSelection, Concurrency, EmitError, Kernel,
    KernelBuilder, Manifest, QueueLimits, Replication, ScheduleError, Service, ServiceHandle,
    ServiceId, ServiceSchedule, Target, Topic, TopicId,
};
use std::future::{Future, pending};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    mpsc,
};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
fn n(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}

struct Port;
impl Service for Port {
    const ID: ServiceId = ServiceId {
        name: "test.port",
        major: 1,
    };
    type Api = usize;
}
struct Client;
impl Service for Client {
    const ID: ServiceId = ServiceId {
        name: "test.client",
        major: 1,
    };
    type Api = ();
}
struct Signal;
impl Topic for Signal {
    const ID: TopicId = TopicId {
        name: "test.signal",
        major: 1,
    };
    type Payload = ();
}

fn policy(count: usize, bytes: usize) -> ServiceSchedule {
    ServiceSchedule::new(
        Concurrency::Single,
        Replication::Singleton,
        n(1),
        n(4),
        QueueLimits::new(count, bytes).unwrap(),
    )
    .unwrap()
}

fn provider(b: &mut KernelBuilder, id: &'static str, policy: ServiceSchedule, value: usize) {
    b.register(
        Manifest::new(id).provides::<Port>(0).scheduled(policy),
        move |ctx| ctx.publish::<Port>(Box::new(value)),
    )
    .unwrap();
}

fn setup(policy: ServiceSchedule) -> (Kernel, ServiceHandle<Port>) {
    let mut b = KernelBuilder::new();
    provider(&mut b, "p", policy, 42);
    let k = b.build();
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let port = k.service::<Port>("app").unwrap();
    (k, port)
}

#[test]
fn admission_ceiling_is_independent_of_initial_width_and_respects_both_limits() {
    use kernel::{ChannelLimits, Scheduling};
    let cpu = std::thread::available_parallelism().unwrap_or(n(1)).get();
    let channel = |limit| ChannelLimits::new(n(limit), QueueLimits::NONE);
    let adaptive = |limit| channel(limit).with_adaptive_admission().unwrap();
    let singleton = |concurrency| Scheduling {
        concurrency,
        execution: kernel::Execution::Async,
        ..Scheduling::default()
    };
    let unlimited = singleton(Concurrency::Unlimited);
    let limited = singleton(Concurrency::Limited(n(cpu + 2)));
    for (provider, limits, initial, ceiling, dynamic) in [
        (unlimited, Some(adaptive(cpu + 4)), cpu, cpu + 4, true),
        (limited, Some(adaptive(cpu + 4)), cpu, cpu + 2, true),
        (limited, Some(adaptive(cpu + 1)), cpu, cpu + 1, true),
        (limited, Some(adaptive(1)), 1, 1, false),
        (limited, Some(channel(cpu + 4)), cpu + 2, cpu + 2, false),
        (limited, Some(channel(cpu + 1)), cpu + 1, cpu + 1, false),
        (limited, None, cpu, cpu + 2, true),
        (unlimited, None, cpu, usize::MAX, true),
    ] {
        let policy = provider.resolve(limits).unwrap();
        assert_eq!(policy.initial_concurrency().get(), initial);
        assert_eq!(policy.concurrency_ceiling(), ceiling, "{policy:?}");
        assert_eq!(policy.adaptive_admission(), dynamic);
        assert_eq!(
            policy.unbounded_admission(),
            limits.is_none() && provider == unlimited
        );
    }
    let explicit = unlimited.resolve(Some(adaptive(usize::MAX))).unwrap();
    assert_eq!(explicit.concurrency_ceiling(), usize::MAX);
    assert!(!explicit.unbounded_admission());

    let factory = Scheduling {
        concurrency: Concurrency::Limited(n(3)),
        replication: Replication::Stateless,
        execution: kernel::Execution::Async,
    };
    for (budget, ceiling) in [(8, 8), (20, 12)] {
        let policy = factory
            .resolve(Some(channel(budget).with_replicas(n(2), n(4)).unwrap()))
            .unwrap();
        assert_eq!(policy.initial_concurrency().get(), 6);
        assert_eq!(policy.concurrency_ceiling(), ceiling);
        assert!(!policy.adaptive_admission());
    }
}

#[test]
fn scope_observation_keeps_one_revision_without_pinning_an_old_provider() {
    let mut builder = KernelBuilder::new();
    provider(&mut builder, "p", policy(1, 64), 42);
    let k = builder.build();
    assert!(k.scope_snapshot("app").is_none());
    let target = k
        .set_target("app", Target::from_ids(&["p", "later"]))
        .unwrap();
    let port = k.service::<Port>("app").unwrap();
    let running = hold(&port);
    let mut queued = request(&port, 1, 48);
    assert!(step(&mut queued).is_pending());
    let overview = k.scope_readiness("app").unwrap();
    assert!(overview.providers.is_empty());
    let snapshot = k.scope_snapshot("app").unwrap();
    assert_eq!(overview.target, snapshot.target);
    assert_eq!(overview.usage, snapshot.usage);
    assert_eq!(snapshot.target.as_ref(), Some(&target));
    assert_eq!(snapshot.usage.revision, target.revision);
    assert_eq!(snapshot.registry.revision(), target.revision);
    assert_eq!(target.unregistered, ["later"]);
    let provider = &snapshot.providers["p"];
    assert_eq!(provider.schedule.queue_limits(), (1, 64));
    assert_eq!(provider.schedule.concurrency_ceiling(), 1);
    assert_eq!(provider.load, port.load().unwrap().unwrap());
    assert_eq!(
        (
            provider.load.running,
            provider.load.queued,
            provider.load.queued_bytes
        ),
        (1, 1, 48)
    );
    drop(queued);
    drop(running);
    let withdrawn = k.set_target("app", Target::default()).unwrap();
    k.unregister_components(&["p"]).unwrap();
    let empty = k.scope_snapshot("app").unwrap();
    assert_eq!(empty.registry.revision(), withdrawn.revision);
    assert!(empty.providers.is_empty());
    assert_eq!(snapshot.registry.components[0].component, "p");
    assert_eq!(snapshot.providers["p"].load.running, 1);
}

fn step<F: Future + ?Sized>(f: &mut Pin<Box<F>>) -> Poll<F::Output> {
    f.as_mut().poll(&mut Context::from_waker(Waker::noop()))
}

fn hold(port: &ServiceHandle<Port>) -> Pin<Box<impl Future<Output = Result<(), CallError>> + '_>> {
    let mut f = Box::pin(port.call_async(|_, _| Box::pin(pending())));
    assert!(step(&mut f).is_pending());
    f
}

fn request(
    port: &ServiceHandle<Port>,
    flow: u64,
    bytes: usize,
) -> Pin<Box<impl Future<Output = Result<usize, CallError>> + '_>> {
    let options = CallOptions::default()
        .with_flow(flow)
        .with_payload_bytes(bytes);
    Box::pin(port.call_async_with(options, |value, _| Box::pin(async { *value })))
}

fn eventually(mut condition: impl FnMut() -> bool) {
    let until = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < until, "condition timed out");
        std::thread::yield_now();
    }
}

struct Notify(mpsc::Sender<()>);
impl Wake for Notify {
    fn wake(self: Arc<Self>) {
        let _ = self.0.send(());
    }
}

#[cfg(feature = "queue-metrics")]
#[test]
fn queue_wait_is_measured_at_handoff_and_requires_a_live_handle() {
    let (k, port) = setup(policy(2, 7));
    let snapshot = || port.load_with_queue_wait().unwrap().unwrap();
    let held = hold(&port);
    let mut withdrawn = request(&port, 0, 2);
    let mut granted = request(&port, 1, 2);
    assert!(step(&mut withdrawn).is_pending());
    assert!(step(&mut granted).is_pending());
    assert_eq!(snapshot().0.queued, 2);
    drop(withdrawn);
    let (load, before) = snapshot();
    assert_eq!(load.queued, 1);
    assert_eq!(before, kernel::QueueWait::default());

    // The caller need never poll or execute its callback to receive a slot.
    drop(held);
    let (load, handoff) = snapshot();
    assert_eq!((load.running, load.queued), (1, 0));
    assert_eq!(handoff.handoffs, 1);
    assert_eq!(handoff.total, handoff.longest);
    drop(granted);
    assert_eq!(step(&mut request(&port, 0, 0)), Poll::Ready(Ok(42)));
    assert_eq!(snapshot().1, handoff);
    assert_eq!(snapshot().0, port.load().unwrap().unwrap());
    k.commit(k.prepare("app", &[]).unwrap()).unwrap();
    assert!(port.load_with_queue_wait().is_err());
}

#[test]
fn bounded_by_count_and_bytes_and_cancel_after_handoff_returns_the_slot() {
    let (k, port) = setup(policy(2, 7));
    let held = hold(&port);
    let mut a = request(&port, 0, 6);
    assert!(step(&mut a).is_pending());
    let full = Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)));
    assert_eq!(step(&mut request(&port, 1, 2)), full);
    let mut b = request(&port, 1, 1);
    assert!(step(&mut b).is_pending());
    assert_eq!(step(&mut request(&port, 2, 0)), full);
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 1);
    assert_eq!(port.load().unwrap().unwrap().queued_bytes, 7);
    drop(held);
    assert_eq!(
        port.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    drop(a);
    assert_eq!(step(&mut b), Poll::Ready(Ok(42)));
    let stats = port.load().unwrap().unwrap();
    assert_eq!(
        (
            stats.running,
            stats.queued,
            stats.queued_bytes,
            stats.cancelled
        ),
        (0, 0, 0, 1)
    );
    assert_eq!(stats.peak_running, 1);
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
}

#[test]
fn a_hot_flow_cannot_take_the_whole_next_round() {
    let (_k, port) = setup(policy(5, 50));
    let held = hold(&port);
    let mut items: Vec<_> = [1, 1, 1, 2, 2]
        .map(|group| request(&port, group, 10))
        .into();
    for f in &mut items {
        assert!(step(f).is_pending());
    }
    drop(held);
    for i in [0, 3, 1, 4, 2] {
        assert_eq!(step(&mut items[i]), Poll::Ready(Ok(42)));
    }
}

#[test]
fn drop_middle_and_timeout_do_not_leak_queue_or_call_permits() {
    let (_k, port) = setup(policy(3, 8));
    let held = hold(&port);
    let mut a = request(&port, 0, 1);
    let mut b = request(&port, 0, 6);
    assert!(step(&mut a).is_pending());
    assert!(step(&mut b).is_pending());
    drop(b);
    let (tx, rx) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(tx)));
    let deadline = Instant::now() + Duration::from_millis(100);
    let opts = CallOptions::default()
        .with_payload_bytes(7)
        .with_deadline(deadline);
    let mut c = Box::pin(port.call_async_with::<()>(opts, |_, _| panic!("expired call entered")));
    assert!(
        c.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(
        step(&mut c),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::DeadlineExceeded)))
    );
    let load = port.load().unwrap().unwrap();
    assert_eq!(
        (load.queued, load.queued_bytes, load.expired, load.cancelled),
        (1, 1, 1, 1)
    );
    drop(held);
    assert_eq!(step(&mut a), Poll::Ready(Ok(42)));
}

#[test]
fn deadline_stops_a_pending_future_before_releasing_the_next_caller() {
    let (_k, port) = setup(policy(1, 4));
    let (tx, rx) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(tx)));
    let until = Instant::now() + Duration::from_millis(100);
    let disposed = Arc::new(AtomicBool::new(false));
    struct Mark(Arc<AtomicBool>);
    impl Drop for Mark {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }
    let guard = Mark(disposed.clone());
    let mut a = Box::pin(port.call_async_with(
        CallOptions::default().with_deadline(until),
        move |_, ctx| {
            Box::pin(async move {
                assert_eq!(ctx.deadline(), Some(until));
                let _guard = guard;
                pending::<()>().await
            })
        },
    ));
    assert!(
        a.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    let mut b = request(&port, 0, 2);
    assert!(step(&mut b).is_pending());
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(
        step(&mut a),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::DeadlineExceeded)))
    );
    assert!(disposed.load(SeqCst));
    assert_eq!(step(&mut b), Poll::Ready(Ok(42)));
}

#[test]
fn a_planned_import_rechecks_the_caller_before_using_a_reserved_slot() {
    let mut b = KernelBuilder::new();
    provider(&mut b, "store", policy(2, 10), 7);
    b.register(
        Manifest::new("reader")
            .provide::<Client>(0)
            .inject::<Port>(0),
        |ctx| ctx.provide::<Client>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["reader", "store"]))
        .unwrap();
    let store = k.service::<Port>("app").unwrap();
    let reader = k.service::<Client>("app").unwrap();
    let held = hold(&store);
    let mut call = Box::pin(reader.call_async(|_, ctx| {
        Box::pin(async move {
            ctx.with_dependency_async::<Port, ()>(|_, _| {
                Box::pin(async { panic!("a withdrawn caller must not enter the provider") })
            })
            .await
        })
    }));
    assert!(step(&mut call).is_pending());
    assert_eq!(store.load().unwrap().unwrap().queued, 1);
    drop(held);
    // A reservation has been offered, but the woken caller has not run yet.
    assert_eq!(store.load().unwrap().unwrap().running, 1);
    let ticket = k
        .begin_availability_observation(&k.registry("app").unwrap())
        .unwrap();
    k.report_availability(ticket, &["store"]).unwrap();
    assert_eq!(
        step(&mut call),
        Poll::Ready(Ok(Err(CallError::Withdrawn("reader"))))
    );
    let load = store.load().unwrap().unwrap();
    assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
    assert_eq!(store.call(|v, _| *v), Ok(7));
}

#[test]
fn swapped_top_level_does_not_pin_old_code_but_an_admitted_child_keeps_its_view() {
    let mut b = KernelBuilder::new();
    provider(&mut b, "old", policy(4, 10), 1);
    provider(&mut b, "new", policy(4, 10), 2);
    b.register(
        Manifest::new("client")
            .provides::<Client>(0)
            .requires::<Port>(0),
        |ctx| ctx.publish::<Client>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["old", "client"]).unwrap())
        .unwrap();
    let old = k.service::<Port>("app").unwrap();
    let client = k.service::<Client>("app").unwrap();
    let held = hold(&old);
    let (tx, rx) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(tx)));
    let mut top = request(&old, 1, 0);
    assert!(
        top.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    let mut child = Box::pin(client.call_async(|_, ctx| {
        Box::pin(async move {
            ctx.with_dependency_async::<Port, _>(|p, _| Box::pin(async move { *p }))
                .await
        })
    }));
    assert!(step(&mut child).is_pending());
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 2);
    k.commit(k.prepare("app", &["new", "client"]).unwrap())
        .unwrap();
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(step(&mut top), Poll::Ready(Err(CallError::Retired)));
    assert!(step(&mut child).is_pending());
    assert_eq!(k.service::<Port>("app").unwrap().call(|x, _| *x), Ok(2));
    drop(held);
    assert_eq!(step(&mut child), Poll::Ready(Ok(Ok(1))));
    assert_eq!(k.collect_retired(WAIT).pending, 0);
}

#[test]
fn singletons_reject_replication_and_stateless_workers_share_one_registration() {
    assert!(
        ServiceSchedule::new(
            Concurrency::Single,
            Replication::Singleton,
            n(2),
            n(2),
            QueueLimits::NONE
        )
        .is_err()
    );
    assert!(QueueLimits::new(3, 0).is_err());
    let plan = ServiceSchedule::new(
        Concurrency::Limited(n(2)),
        Replication::Stateless,
        n(3),
        n(5),
        QueueLimits::NONE,
    )
    .unwrap();
    let mut b = KernelBuilder::new();
    let created = Arc::new(AtomicUsize::new(0));
    let built = created.clone();
    b.register(
        Manifest::new("p").provides::<Port>(0).scheduled(plan),
        move |ctx| {
            let built = built.clone();
            ctx.publish_replicas::<Port>(None, move |i| {
                built.fetch_add(1, SeqCst);
                Ok(Box::new(i))
            })
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["p"])).unwrap();
    let port = k.service::<Port>("app").unwrap();
    let mut held = Vec::new();
    for expected in [0, 1, 2, 0, 1] {
        let mut f = Box::pin(port.call_async(move |x, ctx| {
            assert_eq!((*x, ctx.replica()), (expected, expected));
            Box::pin(pending::<()>())
        }));
        assert!(step(&mut f).is_pending());
        held.push(f);
    }
    assert_eq!(
        port.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    k.set_target("app", Target::from_ids(&["p"])).unwrap();
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 1);
    assert_eq!(created.load(SeqCst), 3);
    drop(held);
    assert_eq!(port.load().unwrap().unwrap().running, 0);
}

fn wrapper_fixture() -> Kernel {
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("multi")
            .provides::<Port>(0)
            .provides_named::<Port>("tool", 0)
            .scheduled(policy(0, 0)),
        |ctx| {
            ctx.provide::<Port>(Box::new(1))?;
            ctx.provide_named::<Port>("tool", Box::new(2))
        },
    )
    .unwrap();
    b.register(
        Manifest::new("other")
            .provides_named::<Port>("other", 0)
            .scheduled(policy(0, 0)),
        |ctx| ctx.provide_named::<Port>("other", Box::new(3)),
    )
    .unwrap();
    b.register(
        Manifest::new("client")
            .provides::<Client>(0)
            .uses_group::<Port>("members", 0),
        |ctx| ctx.provide::<Client>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.set_target(
        "app",
        Target::new(&[
            ComponentSelection::new("multi"),
            ComponentSelection::new("other"),
            ComponentSelection::new("client")
                .bind_group::<Port>("members", &[None, Some("tool"), Some("other")]),
        ]),
    )
    .unwrap();
    k
}

#[test]
fn only_the_same_synchronous_continuation_can_borrow_a_wrapper_slot() {
    let k = wrapper_fixture();
    let port = k.service::<Port>("app").unwrap();
    let other = k.service_named::<Port>("app", "other").unwrap();
    let _held = hold(&other);
    let busy = || CallError::Scheduling(ScheduleError::Busy);
    k.service::<Client>("app")
        .unwrap()
        .call(|_, ctx| {
            let mut group = ctx.dependency_group::<Port>("members").unwrap();
            let wrapper = group.next().unwrap();
            let tool = group.next().unwrap();
            let peer = group.next().unwrap();
            wrapper
                .call_wrapped(None, |_, frame| {
                    assert_eq!(tool.call(|_, _| ()), Err(busy()));
                    assert_eq!(peer.call_continued(Some(frame), |_, _| ()), Err(busy()));
                    let shorter = ctx
                        .with_timeout(WAIT)
                        .dependency_group::<Port>("members")
                        .unwrap()
                        .nth(1)
                        .unwrap();
                    assert_eq!(shorter.call_continued(Some(frame), |_, _| ()), Err(busy()));
                    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
                    {
                        let next_message = ctx.with_envelope(&42u64);
                        let unrelated = next_message
                            .dependency_group::<Port>("members")
                            .unwrap()
                            .nth(1)
                            .unwrap();
                        assert_eq!(
                            unrelated.call_continued(Some(frame), |_, _| ()),
                            Err(busy())
                        );
                    }
                    let value = tool.call_continued(Some(frame), |value, _| {
                        assert_eq!(port.load().unwrap().unwrap().running, 1);
                        assert_eq!(
                            tool.call_continued(Some(frame), |_, _| ()),
                            Err(CallError::Scheduling(ScheduleError::WouldDeadlock))
                        );
                        *value
                    });
                    assert_eq!(value, Ok(2));
                    assert_eq!(port.call(|_, _| ()), Err(busy()));
                    assert_eq!(tool.call_continued(Some(frame), |v, _| *v), Ok(2));
                })
                .unwrap();
        })
        .unwrap();
    let load = port.load().unwrap().unwrap();
    assert_eq!((load.running, load.admitted, load.peak_running), (0, 1, 1));
    assert_eq!(port.call(|v, _| *v), Ok(1));
}

#[test]
fn async_wrapper_loans_require_the_original_dispatch_and_end_on_drop() {
    use kernel::{
        AsyncServiceContinuation, CallContext, ServiceFuture, ServiceOperation,
        WrappedServiceOperation,
    };
    struct Read(bool);
    impl ServiceOperation<Port, usize> for Read {
        fn invoke<'a>(self, value: &'a usize, _: CallContext<'a>) -> ServiceFuture<'a, usize>
        where
            Self: 'a,
        {
            Box::pin(async move {
                if self.0 {
                    pending::<()>().await;
                }
                *value
            })
        }
    }
    struct Wrapper<'a>(&'a CallContext<'a>);
    impl WrappedServiceOperation<Port, usize> for Wrapper<'_> {
        fn invoke<'a>(
            self,
            _: &'a usize,
            frame: &'a AsyncServiceContinuation<'a>,
        ) -> ServiceFuture<'a, usize>
        where
            Self: 'a,
        {
            Box::pin(async move {
                let mut members = self.0.dependency_group::<Port>("members").unwrap();
                let tool = members.nth(1).unwrap();
                let other = members.next().unwrap();
                let parent = Some(frame);
                let busy = Err(CallError::Scheduling(ScheduleError::Busy));
                assert_eq!(
                    other.call_continued_operation(parent, Read(false)).await,
                    busy
                );
                let changed = self.0.with_timeout(WAIT);
                let same_tool = changed
                    .dependency_group::<Port>("members")
                    .unwrap()
                    .nth(1)
                    .unwrap();
                assert_eq!(
                    same_tool
                        .call_continued_operation(parent, Read(false))
                        .await,
                    busy
                );
                #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
                {
                    let foreign = self.0.with_envelope(&77_u64);
                    let same_tool = foreign
                        .dependency_group::<Port>("members")
                        .unwrap()
                        .nth(1)
                        .unwrap();
                    assert_eq!(
                        same_tool
                            .call_continued_operation(parent, Read(false))
                            .await,
                        busy
                    );
                }
                let mut first = Box::pin(tool.call_continued_operation(parent, Read(true)));
                assert!(step(&mut first).is_pending());
                assert_eq!(
                    tool.call_continued_operation(parent, Read(false)).await,
                    Err(CallError::Scheduling(ScheduleError::WouldDeadlock))
                );
                drop(first);
                assert_eq!(
                    tool.call_continued_operation(parent, Read(false)).await,
                    Ok(2)
                );
                // Drop the wrapper with a second loan still active.
                tool.call_continued_operation(parent, Read(true))
                    .await
                    .unwrap()
            })
        }
    }
    let k = wrapper_fixture();
    let port = k.service::<Port>("app").unwrap();
    let other = k.service_named::<Port>("app", "other").unwrap();
    let _held = hold(&other);
    k.service::<Client>("app")
        .unwrap()
        .call(|_, ctx| {
            let wrapper = ctx
                .dependency_group::<Port>("members")
                .unwrap()
                .next()
                .unwrap();
            let mut task = Box::pin(wrapper.call_wrapped_operation(None, Wrapper(&ctx)));
            assert!(step(&mut task).is_pending());
            assert_eq!(port.load().unwrap().unwrap().running, 1);
            drop(task);
            assert_eq!(port.load().unwrap().unwrap().running, 0);
        })
        .unwrap();
    assert_eq!(port.call(|v, _| *v), Ok(1));
}

#[test]
fn groups_aliases_inherited_routes_and_once_listener_share_the_provider_budget() {
    let mut b = KernelBuilder::new();
    let seen = Arc::new(AtomicUsize::new(0));
    let listener = seen.clone();
    b.register(
        Manifest::new("p")
            .provides::<Port>(0)
            .provides_named::<Port>("other", 0)
            .scheduled(policy(2, 8))
            .observes::<Signal>(),
        move |ctx| {
            let listener = listener.clone();
            ctx.once::<Signal>(move |_| {
                listener.fetch_add(1, SeqCst);
                Ok(())
            })?;
            ctx.publish::<Port>(Box::new(1))?;
            ctx.publish_named::<Port>("other", Box::new(2))
        },
    )
    .unwrap();
    b.register(
        Manifest::new("client")
            .provides::<Client>(0)
            .emits::<Signal>()
            .uses_group::<Port>("tools", 0),
        |ctx| ctx.publish::<Client>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.set_target(
        "base",
        Target::new(&[
            ComponentSelection::new("p"),
            ComponentSelection::new("client").bind_group::<Port>("tools", &[Some("other")]),
        ]),
    )
    .unwrap();
    k.set_target(
        "sub",
        Target::from_ids(&[]).inherit(&k.registry("base").unwrap()),
    )
    .unwrap();
    let provider = k.service::<Port>("base").unwrap();
    let alias = k.service_named::<Port>("sub", "other").unwrap();
    let client = k.service::<Client>("base").unwrap();
    let held = hold(&provider);
    let busy = CallError::Scheduling(ScheduleError::Busy);
    assert_eq!(alias.call(|_, _| ()), Err(busy));
    client
        .call(|_, ctx| {
            let group = ctx
                .dependency_group::<Port>("tools")
                .unwrap()
                .next()
                .unwrap();
            assert_eq!(
                group.call(|_, _| ()),
                Err(CallError::Scheduling(ScheduleError::Busy))
            );
            assert!(matches!(
                ctx.emit::<Signal>(&()),
                Err(EmitError::Admission(CallError::Scheduling(
                    ScheduleError::Busy
                )))
            ));
        })
        .unwrap();
    drop(held);
    client
        .call(|_, ctx| {
            ctx.emit::<Signal>(&()).unwrap();
            ctx.emit::<Signal>(&()).unwrap();
        })
        .unwrap();
    assert_eq!(seen.load(SeqCst), 1);
    assert_eq!(alias.call(|v, _| *v), Ok(2));
    // A consumed one-shot listener cannot reject subsequent publications
    // just because the service that used to own it is busy.
    let _held = hold(&provider);
    client
        .call(|_, ctx| ctx.emit::<Signal>(&()))
        .unwrap()
        .unwrap();
}

fn jobs(worker_count: usize, scope: usize, total: usize, queue: QueueLimits) -> Kernel {
    let mut b = KernelBuilder::new();
    b.task_limit(n(scope))
        .kernel_task_limit(n(total))
        .blocking_pool(BlockingLimits::new(n(worker_count), queue));
    b.register(Manifest::new("client").provides::<Client>(0), |ctx| {
        ctx.publish::<Client>(Box::new(()))
    })
    .unwrap();
    let k = b.build();
    for scope in ["a", "b"] {
        k.commit(k.prepare(scope, &["client"]).unwrap()).unwrap();
    }
    k
}

fn occupy(client: &ServiceHandle<Client>) -> mpsc::Sender<()> {
    let (started, ready) = mpsc::channel();
    let (go, resume) = mpsc::channel();
    client
        .call(|_, ctx| {
            ctx.spawn_blocking("held", 1, move |task| {
                assert!(!task.is_cancelled());
                started.send(())?;
                resume.recv_timeout(WAIT)?;
                Ok(())
            })
        })
        .unwrap()
        .unwrap();
    ready.recv_timeout(WAIT).unwrap();
    go
}

#[test]
fn blocking_provider_limit_covers_all_callers_and_skips_capped_heads() {
    let mut b = KernelBuilder::new();
    b.kernel_task_limit(n(2));
    b.blocking_pool(
        BlockingLimits::new(n(2), QueueLimits::new(3, 12).unwrap())
            .with_workers_per_provider(n(1))
            .unwrap(),
    );
    b.register(Manifest::new("client").provides::<Client>(0), |c| {
        c.publish::<Client>(Box::new(()))
    })
    .unwrap();
    provider(&mut b, "peer", policy(1, 4), 1);
    let k = b.build();
    k.set_target("app", Target::from_ids(&["client", "peer"]))
        .unwrap();
    k.set_target(
        "child",
        Target::from_ids(&[]).inherit(&k.registry("app").unwrap()),
    )
    .unwrap();
    k.set_target("other", Target::from_ids(&["client"]))
        .unwrap();

    let resume = occupy(&k.service::<Client>("app").unwrap());
    let (done, order) = mpsc::channel();
    for (i, scope) in ["child", "app"].into_iter().enumerate() {
        let done = done.clone();
        k.service::<Client>(scope)
            .unwrap()
            .call_with(CallOptions::default().with_flow(i as u64 + 1), |_, ctx| {
                ctx.spawn_blocking("same provider", 4, move |_| {
                    done.send(i)?;
                    Ok(())
                })
            })
            .unwrap()
            .unwrap();
    }
    let load = k.execution_load().unwrap();
    assert_eq!((load.active_blocking, load.queued_blocking), (1, 2));

    // A second component in the same scope can take the idle worker.
    let (go, wait) = mpsc::channel();
    k.service::<Port>("app")
        .unwrap()
        .call(|_, ctx| {
            let done = done.clone();
            ctx.spawn_blocking("peer", 1, move |_| {
                done.send(2)?;
                wait.recv_timeout(WAIT)?;
                Ok(())
            })
        })
        .unwrap()
        .unwrap();
    assert_eq!(order.recv_timeout(WAIT).unwrap(), 2);
    // This independent instance must wait for global capacity, then run
    // past both capped heads without waiting for the first job to return.
    k.service::<Client>("other")
        .unwrap()
        .call(|_, ctx| {
            ctx.spawn_blocking("other", 4, move |_| {
                done.send(3)?;
                Ok(())
            })
        })
        .unwrap()
        .unwrap();
    let load = k.execution_load().unwrap();
    assert_eq!((load.active_blocking, load.total.queued_bytes), (2, 12));
    go.send(()).unwrap();
    assert_eq!(order.recv_timeout(WAIT).unwrap(), 3);
    eventually(|| k.blocking_load().unwrap().running == 1);

    // All remaining heads are capped. A new flow waiting only on task
    // quota must still wake on a non-pooled release, without a worker exit.
    let (release, gate) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    k.service::<Client>("other")
        .unwrap()
        .call(|_, c| {
            c.spawn_task("dedicated", move |_| {
                gate.recv_timeout(WAIT)?;
                Ok(())
            })
            .unwrap();
            c.spawn_blocking("quota", 4, move |_| {
                tx.send(())?;
                Ok(())
            })
            .unwrap();
        })
        .unwrap();
    assert_eq!(k.blocking_load().unwrap().queued, 3);
    release.send(()).unwrap();
    rx.recv_timeout(WAIT).unwrap();
    resume.send(()).unwrap();
    for i in 0..2 {
        assert_eq!(order.recv_timeout(WAIT).unwrap(), i);
    }
    eventually(|| k.blocking_load().unwrap().running == 0);
    let load = k.execution_load().unwrap();
    assert_eq!((load.peak_blocking, load.total.queued_bytes), (2, 0));
}

#[test]
fn blocking_provider_limit_lasts_until_exit_and_does_not_charge_futures() {
    let (dispatch, work) = mpsc::channel();
    let mut b = KernelBuilder::new();
    let limits = BlockingLimits::new(n(2), QueueLimits::new(2, 8).unwrap());
    assert!(matches!(
        limits.with_workers_per_provider(n(3)),
        Err(ScheduleError::InvalidConfiguration)
    ));
    b.blocking_pool(
        limits
            .with_workers_per_provider(n(1))
            .unwrap()
            .with_async_concurrency(n(1)),
    )
    .async_task_executor(move |job| {
        let _ = dispatch.send(job);
    });
    b.register(Manifest::new("client").provides::<Client>(0), |c| {
        c.publish::<Client>(Box::new(()))
    })
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["client"]).unwrap()).unwrap();
    let h = k.service::<Client>("app").unwrap();
    let (started, ready) = mpsc::channel();
    let (go, resume) = mpsc::channel();
    let held = h
        .call(|_, c| {
            c.spawn_blocking_tracked("held", 1, move |_| {
                started.send(())?;
                resume.recv_timeout(WAIT)?;
                panic!("after cancellation")
            })
        })
        .unwrap()
        .unwrap();
    ready.recv_timeout(WAIT).unwrap();
    held.cancel();
    let first = h
        .call(|_, c| c.spawn_blocking_tracked("withdraw", 3, |_| panic!("withdrawn")))
        .unwrap()
        .unwrap();
    let next = h
        .call(|_, c| c.spawn_async_tracked("next", 5, |_| Box::pin(async { Ok(()) })))
        .unwrap()
        .unwrap();
    assert!(work.try_recv().is_err());
    let r = k.execution_resources().unwrap();
    assert_eq!(r.blocking_workers_per_provider, Some(n(1)));
    assert_eq!((r.queued_blocking_bytes, r.queued_async_bytes), (3, 5));
    first.cancel();
    assert!(step(&mut work.recv_timeout(WAIT).unwrap()).is_ready());
    assert!(step(&mut Box::pin(next)).is_ready());
    // A new revision cannot get a second slot while the cancelled job
    // from the previous revision is still inside the callback.
    k.commit(k.prepare("app", &[]).unwrap()).unwrap();
    k.commit(k.prepare("app", &["client"]).unwrap()).unwrap();
    let h = k.service::<Client>("app").unwrap();
    let (tx, rx) = mpsc::channel();
    h.call(|_, c| {
        c.spawn_blocking("after panic", 8, move |_| {
            tx.send(())?;
            Ok(())
        })
    })
    .unwrap()
    .unwrap();
    let r = k.execution_resources().unwrap();
    assert_eq!((r.load.active_blocking, r.queued_blocking_bytes), (1, 8));
    go.send(()).unwrap();
    rx.recv_timeout(WAIT).unwrap();
    eventually(|| k.blocking_load().unwrap().running == 0);
    assert_eq!(k.collect_scope_retired("app", WAIT).unwrap().pending, 0);
    let load = k.execution_load().unwrap();
    assert_eq!(
        (
            load.peak_blocking,
            load.total.queued_bytes,
            load.total.cancelled
        ),
        (1, 0, 1)
    );
}

#[test]
fn shared_blocking_provider_rotates_by_caller_but_owns_every_task() {
    let mut b = KernelBuilder::new();
    b.blocking_pool(BlockingLimits::new(n(1), QueueLimits::new(3, 12).unwrap()));
    b.register(Manifest::new("client").provides::<Client>(0), |ctx| {
        ctx.publish::<Client>(Box::new(()))
    })
    .unwrap();
    let k = b.build();
    k.set_target("base", Target::from_ids(&["client"])).unwrap();
    for scope in ["left", "right"] {
        k.set_target(
            scope,
            Target::from_ids(&[]).inherit(&k.registry("base").unwrap()),
        )
        .unwrap();
    }
    let resume = occupy(&k.service::<Client>("base").unwrap());
    let (done, order) = mpsc::channel();
    for (id, scope) in ["left", "left", "right"].into_iter().enumerate() {
        let done = done.clone();
        k.service::<Client>(scope)
            .unwrap()
            .call(|_, ctx| {
                ctx.spawn_blocking("item", 4, move |task| {
                    task.with_services(|ctx| assert_eq!(ctx.scope(), Some("base")))?;
                    done.send(id)?;
                    Ok(())
                })
            })
            .unwrap()
            .unwrap();
    }
    assert_eq!(k.scope_usage("base").unwrap().queued_tasks, 3);
    for scope in ["left", "right"] {
        assert_eq!(k.scope_usage(scope).unwrap().queued_tasks, 0);
    }
    resume.send(()).unwrap();
    for expected in [0, 2, 1] {
        assert_eq!(order.recv_timeout(WAIT).unwrap(), expected);
    }
    eventually(|| k.blocking_load().unwrap().running == 0);
}

#[test]
fn blocking_jobs_rotate_across_scopes_and_never_exceed_the_kernel_task_budget() {
    let k = jobs(3, 2, 1, QueueLimits::new(5, 20).unwrap());
    let a = k.service::<Client>("a").unwrap();
    let b = k.service::<Client>("b").unwrap();
    let resume = occupy(&a);
    let (done, order) = mpsc::channel();
    for (id, client) in [&a, &a, &a, &b, &b].into_iter().enumerate() {
        let done = done.clone();
        client
            .call(|_, ctx| {
                ctx.spawn_blocking("item", 4, move |task| {
                    task.with_services(|ctx| assert_eq!(ctx.component(), "client"))?;
                    done.send(id)?;
                    Ok(())
                })
            })
            .unwrap()
            .unwrap();
    }
    assert_eq!(k.scope_usage("a").unwrap().managed_tasks, 1);
    assert_eq!(k.scope_usage("a").unwrap().queued_tasks, 3);
    assert_eq!(k.scope_usage("b").unwrap().managed_tasks, 0);
    assert_eq!(k.scope_usage("b").unwrap().queued_tasks, 2);
    assert_eq!(
        b.call(|_, ctx| ctx.spawn_blocking("overflow", 1, |_| Ok(())))
            .unwrap(),
        Err(CallError::Scheduling(ScheduleError::QueueFull))
    );
    assert_eq!(k.blocking_load().unwrap().queued_bytes, 20);
    resume.send(()).unwrap();
    for expected in [0, 3, 1, 4, 2] {
        assert_eq!(order.recv_timeout(WAIT).unwrap(), expected);
    }
    eventually(|| k.blocking_load().unwrap().running == 0);
    let load = k.blocking_load().unwrap();
    assert_eq!(
        (load.queued, load.queued_bytes, load.admitted, load.rejected),
        (0, 0, 6, 1)
    );
    for s in ["a", "b"] {
        assert_eq!(k.scope_usage(s).unwrap().managed_tasks, 0);
        assert_eq!(k.scope_usage(s).unwrap().queued_tasks, 0);
    }
}

#[test]
fn queue_skips_a_blocked_scope_and_resumes_on_dedicated_task_release() {
    let k = jobs(2, 1, 2, QueueLimits::new(3, 10).unwrap());
    let a = k.service::<Client>("a").unwrap();
    let b = k.service::<Client>("b").unwrap();
    let (release, gate) = mpsc::channel();
    a.call(|_, ctx| {
        ctx.spawn_task("dedicated", move |_| {
            gate.recv_timeout(WAIT)?;
            Ok(())
        })
    })
    .unwrap()
    .unwrap();
    let (done, observed) = mpsc::channel();
    let first = done.clone();
    a.call(|_, ctx| {
        ctx.spawn_blocking("a", 9, move |_| {
            first.send("a")?;
            Ok(())
        })
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        a.call(|_, ctx| ctx.spawn_blocking("overflow", 2, |_| Ok(())))
            .unwrap(),
        Err(CallError::Scheduling(ScheduleError::QueueFull))
    );
    b.call(|_, ctx| {
        ctx.spawn_blocking("b", 2, move |_| {
            done.send("b")?;
            Ok(())
        })
    })
    .unwrap()
    .unwrap();
    assert_eq!(observed.recv_timeout(WAIT).unwrap(), "b");
    release.send(()).unwrap();
    assert_eq!(observed.recv_timeout(WAIT).unwrap(), "a");
    eventually(|| k.blocking_load().unwrap().running == 0);
}

#[test]
fn withdraw_removes_queued_captures_without_waiting_for_an_unrelated_worker() {
    let k = jobs(1, 4, 4, QueueLimits::new(3, 10).unwrap());
    let a = k.service::<Client>("a").unwrap();
    let b = k.service::<Client>("b").unwrap();
    let resume = occupy(&a);
    let (tx, rx) = mpsc::channel();
    b.call(|_, ctx| {
        ctx.spawn_blocking("b", 1, move |_| {
            tx.send(())?;
            Ok(())
        })
    })
    .unwrap()
    .unwrap();
    k.close_scope("b");
    assert_eq!(
        rx.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert_eq!(k.collect_scope_retired("b", WAIT).unwrap().pending, 0);
    let load = k.blocking_load().unwrap();
    assert_eq!(
        (load.queued, load.queued_bytes, load.cancelled, load.running),
        (0, 0, 1, 1)
    );
    resume.send(()).unwrap();
    eventually(|| k.blocking_load().unwrap().running == 0);
}

#[test]
fn running_work_keeps_its_permit_until_real_exit_and_queued_work_can_expire() {
    let k = jobs(1, 4, 4, QueueLimits::new(3, 10).unwrap());
    let a = k.service::<Client>("a").unwrap();
    let b = k.service::<Client>("b").unwrap();
    let resume = occupy(&a);
    let (tx, rx) = mpsc::channel();
    b.call(|_, ctx| {
        ctx.with_timeout(Duration::from_millis(100))
            .spawn_blocking("expired", 2, move |_| {
                tx.send(())?;
                Ok(())
            })
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        rx.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert_eq!(k.blocking_load().unwrap().expired, 1);
    k.close_scope("a");
    assert_eq!(
        k.collect_scope_retired("a", Duration::ZERO)
            .unwrap()
            .pending,
        1
    );
    assert_eq!(k.blocking_load().unwrap().running, 1);
    resume.send(()).unwrap();
    assert_eq!(k.collect_scope_retired("a", WAIT).unwrap().pending, 0);
    eventually(|| k.blocking_load().unwrap().running == 0);
}

#[test]
fn worker_survives_a_panic_and_releases_the_task_quota() {
    let k = jobs(1, 1, 1, QueueLimits::new(2, 10).unwrap());
    let a = k.service::<Client>("a").unwrap();
    let (tx, rx) = mpsc::channel();
    a.call(|_, ctx| {
        ctx.spawn_blocking("broken", 1, |_| panic!("fault injected"))
            .unwrap();
        ctx.spawn_blocking("next", 1, move |_| {
            tx.send(())?;
            Ok(())
        })
        .unwrap();
    })
    .unwrap();
    rx.recv_timeout(WAIT).unwrap();
    k.close_scope("a");
    let report = k.collect_scope_retired("a", WAIT).unwrap();
    assert_eq!(report.pending, 0);
    assert_eq!(report.cleaned[0].task_failures.len(), 1);
}

#[test]
fn no_pool_means_unsupported_and_no_wait_means_busy() {
    let (_k, port) = setup(Default::default());
    assert_eq!(
        port.call(|_, ctx| ctx.spawn_blocking("x", 0, |_| Ok(())))
            .unwrap(),
        Err(CallError::Scheduling(ScheduleError::Unsupported))
    );
    let k = jobs(1, 2, 2, QueueLimits::NONE);
    let client = k.service::<Client>("a").unwrap();
    let resume = occupy(&client);
    assert_eq!(
        client
            .call(|_, ctx| ctx.spawn_blocking("x", 0, |_| Ok(())))
            .unwrap(),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    resume.send(()).unwrap();
    eventually(|| k.blocking_load().unwrap().running == 0);
}

#[test]
fn cancelling_a_queued_receipt_drops_the_work_and_wakes_its_waiter() {
    let k = jobs(1, 1, 1, QueueLimits::new(2, 8).unwrap());
    let a = k.service::<Client>("a").unwrap();
    let resume = occupy(&a);
    let (notify, wait) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(notify)));
    let (sender, receiver) = mpsc::channel();
    let mut receipt = Box::pin(
        a.call(|_, ctx| {
            ctx.spawn_blocking_tracked("cancel", 7, move |_| {
                sender.send(())?;
                Ok(())
            })
        })
        .unwrap()
        .unwrap(),
    );
    assert!(
        receipt
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    receipt.cancel();
    wait.recv_timeout(WAIT).unwrap();
    assert!(step(&mut receipt).is_ready());
    assert_eq!(
        receiver.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    let load = k.blocking_load().unwrap();
    assert_eq!(
        (load.queued_bytes, load.queued, load.running, load.cancelled),
        (0, 0, 1, 1)
    );
    resume.send(()).unwrap();
    eventually(|| k.blocking_load().unwrap().running == 0);
}

#[test]
fn running_cancellation_is_cooperative_and_one_waiter_does_not_pin_a_view() {
    let k = jobs(1, 1, 1, QueueLimits::NONE);
    let a = k.service::<Client>("a").unwrap();
    let (tx, rx) = mpsc::channel();
    let (go, resume) = mpsc::channel();
    let mut receipt = Box::pin(
        a.call(|_, ctx| {
            ctx.spawn_blocking_tracked("cancel", 1, move |task| {
                tx.send(0)?;
                assert!(task.wait(WAIT));
                assert_eq!(
                    task.with_services(|_| ()),
                    Err(CallError::Scheduling(ScheduleError::Cancelled))
                );
                tx.send(1)?;
                resume.recv_timeout(WAIT)?;
                Ok(())
            })
        })
        .unwrap()
        .unwrap(),
    );
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), 0);
    receipt.cancel();
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), 1);
    assert!(step(&mut receipt).is_pending());
    assert_eq!(k.scope_usage("a").unwrap().managed_tasks, 1);
    go.send(()).unwrap();
    eventually(|| step(&mut receipt).is_ready());
    assert_eq!(k.scope_usage("a").unwrap().managed_tasks, 0);
    assert_eq!(k.blocking_load().unwrap().running, 0);
    // A notification must not race the release of the only worker.
    let mut next = Box::pin(
        a.call(|_, ctx| ctx.spawn_blocking_tracked("next", 0, |_| Ok(())))
            .unwrap()
            .unwrap(),
    );
    eventually(|| step(&mut next).is_ready());
    k.close_scope("a");
    assert_eq!(k.collect_scope_retired("a", WAIT).unwrap().pending, 0);
}

#[test]
fn completion_survives_late_poll_panic_and_owner_unload() {
    let k = jobs(1, 1, 1, QueueLimits::new(2, 8).unwrap());
    let a = k.service::<Client>("a").unwrap();
    let mut broken = Box::pin(
        a.call(|_, ctx| ctx.spawn_blocking_tracked("panic", 1, |_| panic!("stress")))
            .unwrap()
            .unwrap(),
    );
    eventually(|| k.blocking_load().unwrap().running == 0);
    // The worker releases its slot before publishing completion outside
    // the queue lock. Seeing the next job start on this single worker
    // guarantees that the first poll below really is a late poll.
    let resume = occupy(&a);
    assert!(step(&mut broken).is_ready());
    let mut cancelled = Box::pin(
        a.call(|_, ctx| ctx.spawn_blocking_tracked("discard", 1, |_| panic!("should not run")))
            .unwrap()
            .unwrap(),
    );
    k.close_scope("a");
    assert!(step(&mut cancelled).is_ready());
    resume.send(()).unwrap();
    let report = k.collect_scope_retired("a", WAIT).unwrap();
    assert_eq!(report.pending, 0);
    assert_eq!(report.cleaned[0].task_failures.len(), 1);
}

fn elastic(b: &mut KernelBuilder, name: &'static str, fail: Arc<AtomicBool>) {
    let policy = ServiceSchedule::new(
        Concurrency::Single,
        Replication::Stateless,
        n(1),
        n(4),
        QueueLimits::new(8, 128).unwrap(),
    )
    .unwrap()
    .with_replica_range(n(1), n(4))
    .unwrap();
    b.register(
        Manifest::new(name)
            .provides::<Port>(0)
            .provides_named::<Port>("alias", 0)
            .scheduled(policy),
        move |ctx| {
            ctx.publish_replicas::<Port>(None, |slot| Ok(Box::new(slot)))?;
            let fail = fail.clone();
            ctx.publish_replicas::<Port>(Some("alias"), move |slot| {
                if slot == 2 && fail.load(SeqCst) {
                    return Err("factory failed".into());
                }
                Ok(Box::new(10 + slot))
            })
        },
    )
    .unwrap();
}

#[test]
fn resizes_all_exports_and_waits_for_a_granted_but_unpolled_call() {
    let mut b = KernelBuilder::new();
    let fail = Arc::new(AtomicBool::new(true));
    elastic(&mut b, "p", fail.clone());
    let k = b.build();
    k.commit(k.prepare("app", &["p"]).unwrap()).unwrap();
    let port = k.service::<Port>("app").unwrap();
    let other = k.service_named::<Port>("app", "alias").unwrap();
    let one = hold(&port);
    let mut second = request(&other, 3, 7);
    assert!(step(&mut second).is_pending());
    assert_eq!(
        step(&mut Box::pin(port.resize_replicas(n(3)))),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::FactoryFailed)))
    );
    assert_eq!(port.load().unwrap().unwrap().ready_replicas, 1);
    assert!(step(&mut second).is_pending());
    fail.store(false, SeqCst);
    assert_eq!(
        step(&mut Box::pin(port.resize_replicas(n(3)))),
        Poll::Ready(Ok(()))
    );
    assert_eq!(other.load().unwrap().unwrap().ready_replicas, 3);
    assert_eq!(other.call(|value, _| *value), Ok(12));
    let mut shrink = Box::pin(other.resize_replicas(n(1)));
    assert!(step(&mut shrink).is_pending());
    let load = port.load().unwrap().unwrap();
    assert_eq!(
        (load.running, load.ready_replicas, load.draining_replicas),
        (2, 1, 2)
    );
    assert_eq!(
        step(&mut Box::pin(port.resize_replicas(n(2)))),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::Busy)))
    );
    assert_eq!(step(&mut second), Poll::Ready(Ok(11)));
    assert_eq!(step(&mut shrink), Poll::Ready(Ok(())));
    assert_eq!(port.load().unwrap().unwrap().draining_replicas, 0);
    assert_eq!(
        port.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    drop(one);
    assert_eq!(port.call(|value, _| *value), Ok(0));
    assert_eq!(k.status("app").revision, 1);
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 1);
}

#[test]
fn cancelled_resize_restores_dispatch_and_a_stale_resize_cannot_target_a_successor() {
    let mut b = KernelBuilder::new();
    for name in ["p", "new"] {
        elastic(&mut b, name, Arc::new(AtomicBool::new(false)));
    }
    let k = b.build();
    k.set_target("app", Target::from_ids(&["p"])).unwrap();
    k.set_target(
        "child",
        Target::from_ids(&[]).inherit(&k.registry("app").unwrap()),
    )
    .unwrap();
    let p = k.service::<Port>("app").unwrap();
    let child = k.service::<Port>("child").unwrap();
    assert_eq!(
        step(&mut Box::pin(child.resize_replicas(n(2)))),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::PermissionDenied)))
    );
    assert_eq!(
        step(&mut Box::pin(p.resize_replicas(n(5)))),
        Poll::Ready(Err(CallError::Scheduling(
            ScheduleError::InvalidConfiguration
        )))
    );
    assert_eq!(
        step(&mut Box::pin(p.resize_replicas(n(3)))),
        Poll::Ready(Ok(()))
    );
    let first = hold(&p);
    let second = hold(&child);
    let mut shrink = Box::pin(p.resize_replicas(n(1)));
    assert!(step(&mut shrink).is_pending());
    let mut wait = request(&p, 4, 8);
    assert!(step(&mut wait).is_pending());
    drop(shrink);
    assert_eq!(step(&mut wait), Poll::Ready(Ok(2)));
    let mut shrink = Box::pin(p.resize_replicas(n(1)));
    assert!(step(&mut shrink).is_pending());
    k.set_target("app", Target::from_ids(&["new"])).unwrap();
    assert_eq!(step(&mut shrink), Poll::Ready(Err(CallError::Retired)));
    let successor = k.service::<Port>("app").unwrap();
    assert_eq!(successor.load().unwrap().unwrap().ready_replicas, 1);
    drop((first, second));
    assert_eq!(k.collect_retired(WAIT).pending, 0);
}

#[test]
fn inherited_queued_access_is_revoked_even_if_its_provider_stays_busy() {
    let mut b = KernelBuilder::new();
    provider(&mut b, "p", policy(2, 10), 7);
    let k = b.build();
    k.set_target("app", Target::from_ids(&["p"])).unwrap();
    k.set_target(
        "sub",
        Target::from_ids(&[]).inherit(&k.registry("app").unwrap()),
    )
    .unwrap();
    let p = k.service::<Port>("app").unwrap();
    let held = hold(&p);
    let client = k.service::<Port>("sub").unwrap();
    let mut queued = request(&client, 0, 2);
    let (tx, rx) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(tx)));
    assert!(
        queued
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    k.close_scope("sub");
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(step(&mut queued), Poll::Ready(Err(CallError::Retired)));
    assert_eq!(p.load().unwrap().unwrap().queued, 0);
    drop(held);
}

#[test]
fn flow_grants_only_work_at_the_original_entry_and_do_not_survive_replacement() {
    let mut b = KernelBuilder::new();
    provider(&mut b, "p", policy(4, 32), 0);
    for id in ["entry", "other"] {
        b.register(
            Manifest::new(id).provides::<Client>(0).requires::<Port>(0),
            |ctx| ctx.publish::<Client>(Box::new(())),
        )
        .unwrap();
    }
    let k = b.build();
    k.commit(k.prepare("app", &["entry", "p"]).unwrap())
        .unwrap();
    let c = k.service::<Client>("app").unwrap();
    let grant = c.grant_flow(1.try_into().unwrap()).unwrap();
    c.call(|_, ctx| {
        let classified = ctx.with_flow(&grant).unwrap();
        assert!(matches!(
            classified.with_flow(&grant),
            Err(CallError::Scheduling(ScheduleError::PermissionDenied))
        ));
        ctx.with_dependency::<Port, _>(|_, child| assert!(child.with_flow(&grant).is_err()))
            .unwrap();
    })
    .unwrap();
    c.call_with(CallOptions::default().with_flow(2), |_, ctx| {
        assert!(ctx.with_flow(&grant).is_err())
    })
    .unwrap();
    for id in ["other", "entry"] {
        k.commit(k.prepare("app", &[id, "p"]).unwrap()).unwrap();
        k.service::<Client>("app")
            .unwrap()
            .call(|_, ctx| assert!(ctx.with_flow(&grant).is_err()))
            .unwrap();
    }
}

#[test]
fn caller_deadline_also_applies_to_an_unscheduled_dependency() {
    let mut b = KernelBuilder::new();
    b.register(Manifest::new("plain").provides::<Port>(0), |ctx| {
        ctx.publish::<Port>(Box::new(3))
    })
    .unwrap();
    b.register(
        Manifest::new("entry")
            .provides::<Client>(0)
            .requires::<Port>(0),
        |ctx| ctx.publish::<Client>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["entry", "plain"]).unwrap())
        .unwrap();
    let entry = k.service::<Client>("app").unwrap();
    let mut f = Box::pin(entry.call_async(|_, ctx| {
        Box::pin(async move {
            ctx.with_timeout(Duration::from_millis(100))
                .with_dependency_async::<Port, ()>(|_, child| {
                    assert!(child.deadline().is_some());
                    Box::pin(pending())
                })
                .await
        })
    }));
    let (tx, rx) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(tx)));
    assert!(
        f.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(
        step(&mut f),
        Poll::Ready(Ok(Err(CallError::Scheduling(
            ScheduleError::DeadlineExceeded
        ))))
    );
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
}

// The existing service registers a value and issues ordinary calls. Neither side
// knows the product's queue size, whether a worker pool exists, or how to spawn a job.
#[test]
fn a_product_can_bound_unmodified_late_providers_without_an_executor() {
    let mut builder = KernelBuilder::new();
    builder.default_service_channel(kernel::ChannelLimits::new(
        n(16),
        QueueLimits::new(999, 65536).unwrap(),
    ));
    let kernel = builder.build();
    let mut late = kernel::ComponentBatch::new();
    late.register(Manifest::new("legacy").provides::<Port>(0), |ctx| {
        ctx.publish::<Port>(Box::new(41))
    })
    .unwrap();
    kernel.register_components(late).unwrap();
    kernel
        .commit(kernel.prepare("base", &["legacy"]).unwrap())
        .unwrap();
    let port = kernel.service::<Port>("base").unwrap();
    let held = hold(&port);
    let mut waiting: Vec<_> = (1usize..1000)
        .map(|id| Box::pin(port.call_async(move |value, _| Box::pin(async move { id + value }))))
        .collect();
    for item in &mut waiting {
        assert!(step(item).is_pending());
    }
    let load = port.load().unwrap().unwrap();
    assert_eq!(
        (load.running, load.queued, load.ready_replicas),
        (1, 999, 1)
    );
    assert_eq!(kernel.blocking_load(), None);
    assert_eq!(
        port.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    assert_eq!(
        step(&mut Box::pin(
            port.call_async::<()>(|_, _| panic!("overflow"))
        )),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)))
    );
    drop(held);
    for (i, item) in waiting.iter_mut().enumerate() {
        assert_eq!(step(item), Poll::Ready(Ok(i + 42)));
    }
    let load = port.load().unwrap().unwrap();
    assert_eq!(
        (load.running, load.queued, load.admitted, load.peak_running),
        (0, 0, 1000, 1)
    );
}

#[test]
fn host_limits_compose_with_provider_limits_and_user_closures_are_values() {
    let mut builder = KernelBuilder::new();
    let policy = ServiceSchedule::new(
        Concurrency::Limited(n(3)),
        Replication::Singleton,
        n(1),
        n(8),
        QueueLimits::new(1, 64).unwrap(),
    )
    .unwrap()
    .with_timeout(Duration::from_secs(20));
    builder.default_service_channel(kernel::ChannelLimits::new(n(5), QueueLimits::NONE));
    builder.service_channel(
        "p",
        kernel::ChannelLimits::new(n(2), QueueLimits::new(8, 7).unwrap())
            .with_timeout(Duration::from_secs(5)),
    );
    builder
        .register(
            Manifest::new("p").provide::<Port>(0).scheduled(policy),
            |ctx| ctx.provide::<Port>(Box::new(10)),
        )
        .unwrap();
    struct Compute;
    impl Service for Compute {
        const ID: ServiceId = ServiceId {
            name: "compute",
            major: 1,
        };
        type Api = fn(u32) -> u32;
    }
    builder
        .register(Manifest::new("calc").provide::<Compute>(0), |ctx| {
            ctx.provide::<Compute>(Box::new(|x| x + 1))
        })
        .unwrap();
    let k = builder.build();
    k.commit(k.prepare("app", &["p", "calc"]).unwrap()).unwrap();
    let calc = k.service::<Compute>("app").unwrap();
    assert_eq!(calc.call(|run, _| run(42)), Ok(43));
    let port = k.service::<Port>("app").unwrap();
    let first = hold(&port);
    assert!(
        port.call(|_, ctx| ctx.deadline().unwrap() <= Instant::now() + Duration::from_secs(5))
            .unwrap()
    );
    let second = hold(&port);
    let full = Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)));
    assert_eq!(step(&mut request(&port, 0, 8)), full);
    let mut item = request(&port, 0, 1);
    assert!(step(&mut item).is_pending());
    assert_eq!(step(&mut request(&port, 0, 1)), full);
    drop(first);
    assert_eq!(step(&mut item), Poll::Ready(Ok(10)));
    drop(second);
    assert_eq!(port.load().unwrap().unwrap().peak_running, 2);
}

#[test]
fn two_plugins_share_a_channel_fairly_without_request_metadata() {
    check_plugin_rotation(false);
    check_plugin_rotation(true);
}

fn check_plugin_rotation(limit_senders: bool) {
    let mut b = KernelBuilder::new();
    let capacity = if limit_senders { 1 } else { 3 };
    let mut limits = kernel::ChannelLimits::new(n(2), QueueLimits::new(capacity, 1024).unwrap());
    if limit_senders {
        b.service_backpressure(true);
        limits = limits.with_sender_limits(Some(2), Some(8));
    }
    b.service_channel("p", limits);
    b.register(Manifest::new("p").provide::<Port>(0), |ctx| {
        ctx.provide::<Port>(Box::new(55))
    })
    .unwrap();
    for id in ["a", "b"] {
        b.register(
            Manifest::new(id)
                .inject::<Port>(0)
                .provides_named::<Client>(id, 0),
            move |ctx| ctx.provide_named::<Client>(id, Box::new(())),
        )
        .unwrap();
    }
    let k = b.build();
    k.commit(k.prepare("app", &["p", "a", "b"]).unwrap())
        .unwrap();
    let p = k.service::<Port>("app").unwrap();
    let a = k.service_named::<Client>("app", "a").unwrap();
    let b = k.service_named::<Client>("app", "b").unwrap();
    let held = hold(&p);
    fn call(
        h: &ServiceHandle<Client>,
    ) -> Pin<Box<impl Future<Output = Result<usize, CallError>> + '_>> {
        Box::pin(h.call_async(|_, ctx| {
            Box::pin(async move {
                ctx.with_payload_bytes(4)
                    .with_dependency_async::<Port, _>(|v, _| Box::pin(async move { *v }))
                    .await
                    .unwrap()
            })
        }))
    }
    let mut a1 = call(&a);
    let mut a2 = call(&a);
    let mut b1 = call(&b);
    for item in [&mut a1, &mut a2, &mut b1] {
        assert!(step(item).is_pending());
    }
    if limit_senders {
        let s = k.scope_snapshot("app").unwrap().providers["p"];
        assert_eq!(
            (s.load.queued, s.load.backpressured, s.backpressured_bytes),
            (1, 2, 8)
        );
    }
    drop(held);
    assert_eq!(step(&mut a1), Poll::Ready(Ok(55)));
    assert!(step(&mut a2).is_pending());
    assert_eq!(step(&mut b1), Poll::Ready(Ok(55)));
    assert_eq!(step(&mut a2), Poll::Ready(Ok(55)));
    let s = k.scope_snapshot("app").unwrap().providers["p"];
    assert_eq!(
        (s.load.pending(), s.load.queued_bytes, s.backpressured_bytes),
        (0, 0, 0)
    );
}

type FiniteFuture = kernel::ServiceFuture<'static, ()>;
fn managed_jobs(
    capacity: usize,
    limit: usize,
) -> (Kernel, ServiceHandle<Client>, mpsc::Receiver<FiniteFuture>) {
    let (dispatch, work) = mpsc::channel();
    let mut b = KernelBuilder::new();
    b.task_limit(n(limit))
        .kernel_task_limit(n(limit))
        .blocking_pool(
            BlockingLimits::new(n(1), QueueLimits::new(capacity, capacity * 4).unwrap())
                .with_async_concurrency(n(1)),
        )
        .async_task_executor(move |job| {
            let _ = dispatch.send(job);
        });
    b.register(Manifest::new("client").provides::<Client>(0), |c| {
        c.publish::<Client>(Box::new(()))
    })
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("app", &["client"]).unwrap()).unwrap();
    let h = k.service::<Client>("app").unwrap();
    (k, h, work)
}

#[test]
fn finite_future_and_blocking_job_share_quota_queue_and_cancellation() {
    let (k, h, work) = managed_jobs(1, 1);
    let resume = occupy(&h);
    let mut wait = Box::pin(
        h.call(|_, ctx| {
            assert!(ctx.has_async_queue());
            ctx.spawn_async_tracked("io", 4, |_| Box::pin(pending()))
        })
        .unwrap()
        .unwrap(),
    );
    assert_eq!(k.blocking_load().unwrap().queued_bytes, 4);
    assert_eq!(
        h.call(|_, ctx| ctx.spawn_blocking("over", 1, |_| Ok(())))
            .unwrap(),
        Err(CallError::Scheduling(ScheduleError::QueueFull))
    );
    assert!(work.try_recv().is_err());
    wait.cancel();
    assert!(step(&mut wait).is_ready());
    assert_eq!(k.blocking_load().unwrap().queued_bytes, 0);
    let mut done = Box::pin(
        h.call(|_, ctx| ctx.spawn_async_tracked("again", 4, |_| Box::pin(async { Ok(()) })))
            .unwrap()
            .unwrap(),
    );
    resume.send(()).unwrap();
    let mut job = work.recv_timeout(WAIT).unwrap();
    assert!(
        job.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    );
    assert!(step(&mut done).is_ready());
    assert_eq!(k.blocking_load().unwrap().running, 0);
    assert_eq!(k.scope_usage("app").unwrap().managed_tasks, 0);
}

#[test]
fn mixed_turns_keep_class_limits_and_charge_the_same_byte_budget() {
    let (k, h, work) = managed_jobs(3, 2);
    let resume = occupy(&h);
    let running = h
        .call(|_, ctx| ctx.spawn_async_tracked("first", 1, |_| Box::pin(pending())))
        .unwrap()
        .unwrap();
    let mut active = work.recv_timeout(WAIT).unwrap();
    assert!(step(&mut active).is_pending());
    let queued_async = h
        .call(|_, ctx| ctx.spawn_async_tracked("io", 7, |_| Box::pin(async { Ok(()) })))
        .unwrap()
        .unwrap();
    let (sent, delivered) = mpsc::channel();
    let queued_sync = h
        .call_with(CallOptions::default().with_flow(2), |_, ctx| {
            ctx.spawn_blocking_tracked("other", 5, move |_| {
                sent.send(())?;
                Ok(())
            })
        })
        .unwrap()
        .unwrap();
    let counts = k.execution_load().unwrap();
    assert_eq!((counts.active_async, counts.active_blocking), (1, 1));
    assert_eq!((counts.queued_async, counts.queued_blocking), (1, 1));
    assert_eq!((counts.total.queued, counts.total.queued_bytes), (2, 12));
    assert!(
        h.call(
            |_, ctx| ctx.spawn_async_tracked("over", 1, |_| { panic!("over-budget call started") })
        )
        .unwrap()
        .is_err()
    );
    // A different flow may use its own free class. It cannot borrow the
    // sleeping future's permit or force async jobs onto blocking workers.
    resume.send(()).unwrap();
    delivered.recv_timeout(WAIT).unwrap();
    let mut queued_sync = Box::pin(queued_sync);
    eventually(|| step(&mut queued_sync).is_ready());
    let counts = k.execution_load().unwrap();
    assert_eq!((counts.queued_async, counts.queued_blocking), (1, 0));
    assert_eq!(counts.total.queued_bytes, 7);
    assert!(work.try_recv().is_err());
    running.cancel();
    assert!(step(&mut active).is_ready());
    assert!(step(&mut work.recv_timeout(WAIT).unwrap()).is_ready());
    assert!(step(&mut Box::pin(queued_async)).is_ready());
    let final_load = k.execution_load().unwrap();
    assert_eq!((final_load.peak_async, final_load.peak_blocking), (1, 1));
    assert_eq!(
        (final_load.total.running, final_load.total.queued_bytes),
        (0, 0)
    );
}

#[test]
fn cancel_pending_future_wakes_only_its_owner_and_disposes_before_handoff() {
    let (k, h, work) = managed_jobs(2, 2);
    let (pin, released) = mpsc::channel::<()>();
    let mut receipt = Box::pin(
        h.call(|_, ctx| {
            ctx.spawn_async_tracked("held", 1, move |_| {
                Box::pin(async move {
                    let _guard = pin;
                    pending().await
                })
            })
        })
        .unwrap()
        .unwrap(),
    );
    let next = h
        .call(|_, ctx| ctx.spawn_async_tracked("next", 1, |_| Box::pin(pending())))
        .unwrap()
        .unwrap();
    let mut job = work.recv_timeout(WAIT).unwrap();
    let (notify, wait) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(notify)));
    let mut cx = Context::from_waker(&waker);
    assert!(job.as_mut().poll(&mut cx).is_pending());
    receipt.cancel();
    wait.recv_timeout(WAIT).unwrap();
    assert!(step(&mut receipt).is_pending());
    assert!(work.try_recv().is_err());
    assert!(job.as_mut().poll(&mut cx).is_ready());
    assert!(step(&mut receipt).is_ready());
    assert_eq!(released.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    let mut granted = work.recv_timeout(WAIT).unwrap();
    receipt.cancel();
    assert!(granted.as_mut().poll(&mut cx).is_pending());
    assert_eq!(k.blocking_load().unwrap().running, 1);
    next.cancel();
    assert!(granted.as_mut().poll(&mut cx).is_ready());
    assert_eq!(k.blocking_load().unwrap().running, 0);
}

#[test]
fn retiring_turn_disposes_running_future_before_cleanup_and_never_runs_queued_job() {
    let (k, h, work) = managed_jobs(1, 1);
    let mut receipt = Box::pin(
        h.call(|_, ctx| ctx.spawn_async_tracked("held", 1, |_| Box::pin(pending())))
            .unwrap()
            .unwrap(),
    );
    let mut queued = Box::pin(
        h.call(|_, ctx| ctx.spawn_async_tracked("waiting", 1, |_| panic!("retired work started")))
            .unwrap()
            .unwrap(),
    );
    let mut job = work.recv_timeout(WAIT).unwrap();
    let (notify, wait) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(notify)));
    let mut cx = Context::from_waker(&waker);
    assert!(job.as_mut().poll(&mut cx).is_pending());
    k.close_scope("app");
    wait.recv_timeout(WAIT).unwrap();
    assert!(step(&mut queued).is_ready());
    assert!(step(&mut receipt).is_pending());
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 1);
    assert!(job.as_mut().poll(&mut cx).is_ready());
    assert!(step(&mut receipt).is_ready());
    assert_eq!(k.collect_retired(WAIT).pending, 0);
    assert!(work.try_recv().is_err());
}

#[test]
fn finite_future_deadline_and_executor_rejection_return_capacity() {
    let (k, h, work) = managed_jobs(1, 1);
    let mut receipt = Box::pin(
        h.call(|_, ctx| {
            ctx.with_timeout(Duration::from_millis(100))
                .spawn_async_tracked("waiting", 1, |_| Box::pin(pending()))
        })
        .unwrap()
        .unwrap(),
    );
    let mut job = work.recv_timeout(WAIT).unwrap();
    let (notify, wait) = mpsc::channel();
    let waker = Waker::from(Arc::new(Notify(notify)));
    let mut cx = Context::from_waker(&waker);
    if job.as_mut().poll(&mut cx).is_pending() {
        wait.recv_timeout(WAIT).unwrap();
        assert!(job.as_mut().poll(&mut cx).is_ready());
    }
    assert!(step(&mut receipt).is_ready());
    assert_eq!(k.blocking_load().unwrap().expired, 1);
    drop(work);
    let mut abandoned = Box::pin(
        h.call(|_, ctx| {
            ctx.spawn_async_tracked("declined", 1, |_| panic!("declined task started"))
        })
        .unwrap()
        .unwrap(),
    );
    assert!(step(&mut abandoned).is_ready());
    assert_eq!(k.blocking_load().unwrap().running, 0);
    assert_eq!(k.scope_usage("app").unwrap().managed_tasks, 0);
}

#[test]
fn every_reserved_slot_goes_to_the_selected_waiter_only_once() {
    for width in [1, 4, 16] {
        let mut b = KernelBuilder::with_service_channels();
        let schedule = ServiceSchedule::new(
            Concurrency::Single,
            Replication::Stateless,
            n(width),
            n(width),
            QueueLimits::new(16, 160).unwrap(),
        )
        .unwrap();
        b.register(
            Manifest::new("p").provides::<Port>(0).scheduled(schedule),
            |ctx| ctx.provide_factory::<Port>(None, |i| Ok(Box::new(i))),
        )
        .unwrap();
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p"])).unwrap();
        let h = k.service::<Port>("app").unwrap();
        let mut busy: Vec<_> = (0..width).map(|_| hold(&h)).collect();
        let mut first = request(&h, 1, 8);
        let mut second = request(&h, 1, 6);
        let mut other = request(&h, 2, 7);
        for q in [&mut first, &mut second, &mut other] {
            assert!(step(q).is_pending());
        }
        drop(busy.pop());
        assert!(step(&mut other).is_pending());
        let l = h.load().unwrap().unwrap();
        assert_eq!(
            (l.running, l.queued, l.queued_bytes, l.admitted),
            (width, 2, 13, width as u64 + 1)
        );
        drop(first); // cancel a reservation before its first re-poll
        assert!(step(&mut second).is_pending());
        assert_eq!(step(&mut other), Poll::Ready(Ok(width - 1)));
        assert_eq!(step(&mut second), Poll::Ready(Ok(width - 1)));
        drop(busy);
        let l = h.load().unwrap().unwrap();
        assert_eq!(
            (l.running, l.queued, l.queued_bytes, l.admitted),
            (0, 0, 0, width as u64 + 3)
        );
        assert_eq!(l.peak_running, width);
    }
}

#[test]
fn synchronous_wake_cannot_steal_a_reserved_fixed_credit() {
    struct Reenter {
        handle: ServiceHandle<Port>,
        calls: AtomicUsize,
    }
    impl Wake for Reenter {
        fn wake(self: Arc<Self>) {
            // Calling the kernel synchronously requires an unlocked queue.
            // Both the first grant and its replacement are already charged.
            let load = self.handle.load().unwrap().unwrap();
            assert_eq!(load.running, 1);
            assert_eq!(
                self.handle.call(|_, _| ()),
                Err(CallError::Scheduling(ScheduleError::Busy))
            );
            self.calls.fetch_add(1, SeqCst);
        }
    }

    let mut b = KernelBuilder::with_service_channels();
    provider(&mut b, "p", policy(1, 3), 42);
    let k = b.build();
    k.set_target("app", Target::from_ids(&["p"])).unwrap();
    let port = k.service::<Port>("app").unwrap();
    let watcher = Arc::new(Reenter {
        handle: k.service::<Port>("app").unwrap(),
        calls: AtomicUsize::new(0),
    });
    let waker = Waker::from(watcher.clone());
    let mut cx = Context::from_waker(&waker);
    let held = hold(&port);
    let mut first = request(&port, 0, 3);
    let mut sender = request(&port, 0, 3);
    assert!(first.as_mut().poll(&mut cx).is_pending());
    assert!(sender.as_mut().poll(&mut cx).is_pending());
    assert_eq!(watcher.calls.load(SeqCst), 0);
    drop(held);
    assert_eq!(watcher.calls.load(SeqCst), 1);
    drop(first);
    assert_eq!(watcher.calls.load(SeqCst), 2);
    assert_eq!(step(&mut sender), Poll::Ready(Ok(42)));
    let load = port.load().unwrap().unwrap();
    assert_eq!((load.admitted, load.rejected, load.cancelled), (3, 2, 1));
    assert_eq!((load.running, load.pending(), load.queued_bytes), (0, 0, 0));
}

#[test]
fn a_waiter_can_move_to_a_different_executor_without_losing_the_grant() {
    struct Counter(AtomicUsize);
    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, SeqCst);
        }
    }
    let (_k, h) = setup(policy(4, 64));
    let held = hold(&h);
    let mut q = request(&h, 1, 3);
    let [from, to] = [0, 0].map(|_| Arc::new(Counter(AtomicUsize::new(0))));
    for runner in [&from, &from, &to, &to] {
        let w = Waker::from(runner.clone());
        assert!(q.as_mut().poll(&mut Context::from_waker(&w)).is_pending());
    }
    drop(held);
    assert_eq!((from.0.load(SeqCst), to.0.load(SeqCst)), (0, 1));
    assert_eq!(step(&mut q), Poll::Ready(Ok(42)));
}

#[test]
fn striped_credits_reconcile_before_queueing_and_never_create_a_second_budget() {
    let schedule = ServiceSchedule::new(
        Concurrency::Limited(n(13)),
        Replication::Singleton,
        n(1),
        n(7),
        QueueLimits::new(2, 10).unwrap(),
    )
    .unwrap();
    let (_k, h) = setup(schedule);
    for round in 0..50 {
        let mut active: Vec<_> = (0..7).map(|_| hold(&h)).collect();
        let l = h.load().unwrap().unwrap();
        assert_eq!(
            (l.running, l.peak_running, l.admitted),
            (7, 7, 9 * round + 7)
        );
        let mut a = request(&h, 1, 6);
        let mut b = request(&h, 2, 4);
        assert!(step(&mut a).is_pending() && step(&mut b).is_pending());
        assert_eq!(
            step(&mut request(&h, 3, 1)),
            Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)))
        );
        drop(active.pop());
        let l = h.load().unwrap().unwrap();
        assert_eq!((l.running, l.queued, l.queued_bytes), (7, 1, 4));
        drop(a);
        assert_eq!(step(&mut b), Poll::Ready(Ok(42)));
        drop(active);
        let l = h.load().unwrap().unwrap();
        assert_eq!((l.running, l.queued, l.queued_bytes), (0, 0, 0));
        assert_eq!(
            (l.admitted, l.cancelled, l.rejected),
            ((round + 1) * 9, round + 1, round + 1)
        );
    }
}

#[test]
fn removing_a_mixed_head_keeps_the_other_class_charged_and_in_order() {
    let (k, h, work) = managed_jobs(8, 2);
    let resume = occupy(&h);
    let first = h
        .call(|_, c| c.spawn_blocking_tracked("head", 3, |_| panic!("cancelled")))
        .unwrap()
        .unwrap();
    let second = h
        .call(|_, c| c.spawn_async_tracked("next", 7, |_| Box::pin(async { Ok(()) })))
        .unwrap()
        .unwrap();
    assert!(work.try_recv().is_err());
    let r = k.execution_resources().unwrap();
    assert_eq!((r.queued_async_bytes, r.queued_blocking_bytes), (7, 3));
    assert_eq!(
        (
            r.async_limit,
            r.blocking_limit,
            r.queue_capacity,
            r.queue_bytes
        ),
        (1, 1, 8, 32)
    );
    let independent = h
        .call_with(CallOptions::default().with_flow(777), |_, c| {
            c.spawn_async_tracked("independent", 1, |_| Box::pin(async { Ok(()) }))
        })
        .unwrap()
        .unwrap();
    let mut io = work.recv_timeout(WAIT).unwrap();
    first.cancel();
    let r = k.execution_resources().unwrap();
    assert_eq!((r.queued_async_bytes, r.queued_blocking_bytes), (7, 0));
    assert_eq!(r.load.total.queued, 1);
    assert!(step(&mut io).is_ready());
    assert!(step(&mut Box::pin(independent)).is_ready());
    assert!(step(&mut work.recv_timeout(WAIT).unwrap()).is_ready());
    assert!(step(&mut Box::pin(second)).is_ready());
    resume.send(()).unwrap();
    eventually(|| k.execution_load().unwrap().total.running == 0);
    assert_eq!(k.execution_resources().unwrap().load.total.queued_bytes, 0);
}

#[test]
fn cancelling_a_running_receipt_does_not_remove_a_recycled_waiter() {
    let (k, h, work) = managed_jobs(8, 1);
    let enqueue = |name| {
        h.call(|_, c| c.spawn_async_tracked(name, 1, |_| Box::pin(pending())))
            .unwrap()
            .unwrap()
    };
    let first = enqueue("first");
    let mut active = work.recv_timeout(WAIT).unwrap();
    let second = enqueue("second");
    first.cancel();
    assert!(step(&mut active).is_ready());
    let mut active = work.recv_timeout(WAIT).unwrap();
    let third = enqueue("third");
    assert_eq!(k.execution_resources().unwrap().queued_async_bytes, 1);
    // The second receipt once pointed at the same storage now used by the third.
    second.cancel();
    assert_eq!(k.execution_resources().unwrap().queued_async_bytes, 1);
    assert!(step(&mut active).is_ready());
    let mut final_job = work.recv_timeout(WAIT).unwrap();
    assert!(step(&mut final_job).is_pending());
    third.cancel();
    assert!(step(&mut final_job).is_ready());
    assert_eq!(k.execution_load().unwrap().total.running, 0);
}

#[test]
fn fixed_replicas_restore_each_slot_once_after_out_of_order_returns() {
    for width in [2, 3, 8, 31, 32, 33] {
        let schedule = ServiceSchedule::new(
            Concurrency::Single,
            Replication::Stateless,
            n(width),
            n(width),
            QueueLimits::new(2, 8).unwrap(),
        )
        .unwrap();
        let mut b = KernelBuilder::with_service_channels();
        b.register(
            Manifest::new("p").provides::<Port>(0).scheduled(schedule),
            |c| c.provide_factory::<Port>(None, |i| Ok(Box::new(i))),
        )
        .unwrap();
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p"])).unwrap();
        let h = k.service::<Port>("app").unwrap();
        let mut held: Vec<_> = (0..width).map(|_| hold(&h)).collect();
        let active = h.load().unwrap().unwrap();
        assert_eq!(
            (active.running, active.peak_running, active.admitted),
            (width, width, width as u64)
        );
        let gone = width / 2;
        drop(held.remove(gone));
        assert_eq!(h.call(|v, _| *v), Ok(gone));
        // Refill that exact slot and hand it through two reservations.
        let temporary = hold(&h);
        let mut first = request(&h, 1, 4);
        let mut second = request(&h, 2, 4);
        assert!(step(&mut first).is_pending() && step(&mut second).is_pending());
        drop(temporary);
        drop(first);
        assert_eq!(step(&mut second), Poll::Ready(Ok(gone)));
        drop(held);
        let mut sequence = (0..width)
            .map(|_| h.call(|v, _| *v).unwrap())
            .collect::<Vec<_>>();
        sequence.sort_unstable();
        assert_eq!(sequence, (0..width).collect::<Vec<_>>());
        let end = h.load().unwrap().unwrap();
        assert_eq!(
            (end.running, end.queued, end.cancelled, end.admitted),
            (0, 0, 1, (2 * width + 4) as u64)
        );
    }
}

#[test]
fn returning_on_another_thread_during_the_first_enqueue_never_strands_work() {
    use std::sync::Barrier;
    for replication in [Replication::Singleton, Replication::Stateless] {
        let replicas = if replication == Replication::Stateless {
            7
        } else {
            1
        };
        let schedule = ServiceSchedule::new(
            Concurrency::Limited(n(7 / replicas)),
            replication,
            n(replicas),
            n(7),
            QueueLimits::new(4, 16).unwrap(),
        )
        .unwrap();
        let mut b = KernelBuilder::with_service_channels();
        b.register(
            Manifest::new("p").provides::<Port>(0).scheduled(schedule),
            |c| c.provide_factory::<Port>(None, |i| Ok(Box::new(i))),
        )
        .unwrap();
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p"])).unwrap();
        let h = k.service::<Port>("app").unwrap();
        for _ in 0..64 {
            let held: Vec<_> = (0..7).map(|_| hold(&h)).collect();
            let start = Barrier::new(2);
            let mut q = request(&h, 1, 4);
            let result = std::thread::scope(|group| {
                let other = &start;
                group.spawn(move || {
                    other.wait();
                    drop(held);
                });
                start.wait();
                step(&mut q)
            });
            if result.is_pending() {
                assert!(matches!(step(&mut q), Poll::Ready(Ok(_))));
            } else {
                assert!(matches!(result, Poll::Ready(Ok(_))));
            }
            let l = h.load().unwrap().unwrap();
            assert_eq!(
                (l.running, l.queued, l.peak_running, l.rejected),
                (0, 0, 7, 0)
            );
        }
        assert_eq!(h.load().unwrap().unwrap().admitted, 64 * 8);
    }
}

#[test]
fn sender_limits_preserve_queue_credit_and_release_charges_before_repoll() {
    let mut b = KernelBuilder::with_service_channels();
    let channel = kernel::ChannelLimits::new(n(1), QueueLimits::new(1, 4).unwrap())
        .with_sender_limits(Some(2), Some(9));
    b.service_channel("p", channel);
    provider(&mut b, "p", policy(1, 4), 42);
    let k = b.build();
    k.set_target("app", Target::from_ids(&["p"])).unwrap();
    let port = k.service::<Port>("app").unwrap();
    let snapshot = || k.scope_snapshot("app").unwrap().providers["p"];
    let full = Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)));
    let held = hold(&port);
    let mut buffered = request(&port, 1, 4);
    let mut first = request(&port, 1, 6);
    let mut peer = request(&port, 2, 3);
    assert!(step(&mut buffered).is_pending());
    assert!(step(&mut first).is_pending());
    assert_eq!(step(&mut request(&port, 1, 4)), full); // bytes
    assert!(step(&mut peer).is_pending());
    assert_eq!(step(&mut request(&port, 2, 0)), full); // count
    let s = snapshot();
    assert_eq!(s.schedule.sender_limits(), (Some(2), Some(9)));
    assert_eq!(
        (s.load.running, s.load.queued, s.load.queued_bytes),
        (1, 1, 4)
    );
    assert_eq!((s.load.backpressured, s.backpressured_bytes), (2, 9));
    assert_eq!((s.load.rejected, s.rejected_senders), (2, 2));
    drop(held);
    assert_eq!(snapshot().load.queued_bytes, 0);
    // An available buffer is independent of the exhausted sender budget.
    let mut late = request(&port, 1, 4);
    assert!(step(&mut late).is_pending());
    drop(buffered); // reserved cancellation passes the turn to flow 2
    assert_eq!(snapshot().backpressured_bytes, 6);
    assert_eq!(step(&mut peer), Poll::Ready(Ok(42)));
    assert_eq!(snapshot().backpressured_bytes, 0);
    drop(first);
    assert_eq!(step(&mut late), Poll::Ready(Ok(42)));
    let s = snapshot();
    assert_eq!(
        (s.load.running, s.load.pending(), s.load.queued_bytes),
        (0, 0, 0)
    );
    assert_eq!((s.backpressured_bytes, s.peak_backpressured_bytes), (0, 9));
    assert_eq!((s.load.cancelled, s.rejected_senders), (2, 2));
}

#[test]
fn a_host_can_only_tighten_a_resolved_sender_budget() {
    let limits = |count, bytes| {
        kernel::ChannelLimits::new(n(1), QueueLimits::NONE).with_sender_limits(count, bytes)
    };
    let declared = kernel::Scheduling::SINGLE
        .resolve(Some(limits(Some(3), Some(12))))
        .unwrap();
    for (host, expected) in [
        (limits(None, None), (Some(3), Some(12))),
        (limits(Some(4), Some(6)), (Some(3), Some(6))),
        (limits(Some(0), None), (Some(0), Some(12))),
    ] {
        let mut b = KernelBuilder::with_service_channels();
        b.service_channel("p", host);
        provider(&mut b, "p", declared, 42);
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p"])).unwrap();
        assert_eq!(
            k.scope_snapshot("app").unwrap().providers["p"]
                .schedule
                .sender_limits(),
            expected
        );
    }
}

#[test]
fn zero_sender_budgets_do_not_change_immediate_or_strict_admission() {
    for (wait, count, bytes, expected) in [
        (true, Some(0), None, ScheduleError::QueueFull),
        (true, None, Some(0), ScheduleError::QueueFull),
        (false, Some(1), Some(10), ScheduleError::Busy),
    ] {
        let mut b = KernelBuilder::with_service_channels();
        b.service_backpressure(wait);
        b.service_channel(
            "p",
            kernel::ChannelLimits::new(n(1), QueueLimits::NONE).with_sender_limits(count, bytes),
        );
        provider(&mut b, "p", policy(0, 0), 42);
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p"])).unwrap();
        let port = k.service::<Port>("app").unwrap();
        assert_eq!(
            step(&mut request(&port, 0, usize::MAX)),
            Poll::Ready(Ok(42))
        );
        let held = hold(&port);
        assert_eq!(
            step(&mut request(&port, 0, 1)),
            Poll::Ready(Err(CallError::Scheduling(expected)))
        );
        let s = k.scope_snapshot("app").unwrap().providers["p"];
        assert_eq!(
            (s.load.pending(), s.load.rejected, s.rejected_senders),
            (0, 1, u64::from(wait))
        );
        if bytes == Some(0) {
            let mut empty = request(&port, 0, 0);
            assert!(step(&mut empty).is_pending());
            drop(held);
            assert_eq!(step(&mut empty), Poll::Ready(Ok(42)));
        }
    }
}

#[test]
fn sender_charges_survive_overflow_and_return_on_withdrawal() {
    for limit in [None, Some(usize::MAX)] {
        let mut b = KernelBuilder::with_service_channels();
        b.default_service_channel(
            kernel::ChannelLimits::new(n(1), QueueLimits::NONE).with_sender_limits(None, limit),
        );
        provider(&mut b, "p", policy(0, 0), 42);
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p"])).unwrap();
        let port = k.service::<Port>("app").unwrap();
        let snapshot = || k.scope_snapshot("app").unwrap().providers["p"];
        let held = hold(&port);
        let mut huge = request(&port, 1, usize::MAX);
        let mut small = request(&port, 2, 27);
        assert!(step(&mut huge).is_pending());
        if limit.is_some() {
            assert_eq!(
                step(&mut small),
                Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)))
            );
        } else {
            assert!(step(&mut small).is_pending());
        }
        assert_eq!(snapshot().backpressured_bytes, usize::MAX);
        drop(huge);
        if limit.is_some() {
            small = request(&port, 2, 27);
            assert!(step(&mut small).is_pending());
        }
        assert_eq!(snapshot().backpressured_bytes, 27);
        drop(small);
        drop(held);
        let s = snapshot();
        assert_eq!(
            (s.backpressured_bytes, s.peak_backpressured_bytes),
            (0, usize::MAX)
        );
        assert_eq!(
            (s.load.pending(), s.load.running, s.load.cancelled),
            (0, 0, 2)
        );
        assert_eq!(s.rejected_senders, u64::from(limit.is_some()));
    }
}

#[test]
fn quota_subscriptions_share_sender_limits_without_holding_execution_credit() {
    for (capacity, bytes) in [(Some(1), None), (None, Some(7))] {
        let mut b = KernelBuilder::with_service_channels();
        b.kernel_call_limit(n(1)).service_channel(
            "p",
            kernel::ChannelLimits::new(n(1), QueueLimits::NONE).with_sender_limits(capacity, bytes),
        );
        provider(&mut b, "p", policy(0, 0), 42);
        let k = b.build();
        for name in ["a", "b"] {
            k.set_target(name, Target::from_ids(&["p"])).unwrap();
        }
        let a = k.service::<Port>("a").unwrap();
        let b = k.service::<Port>("b").unwrap();
        let snapshot = || k.scope_snapshot("b").unwrap().providers["p"];
        let full = Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)));
        let held = hold(&a);
        let mut parked = request(&b, 2, 7);
        assert!(step(&mut parked).is_pending());
        assert!(step(&mut parked).is_pending()); // same subscription, no second charge
        assert_eq!(step(&mut request(&b, 1, 1)), full);
        let s = snapshot();
        assert_eq!(
            (s.load.running, s.load.pending(), s.load.waiting_for_quota),
            (0, 0, 1)
        );
        assert_eq!((s.backpressured_bytes, s.waiting_for_quota_bytes), (0, 7));
        assert_eq!((s.load.rejected, s.rejected_senders), (1, 1));
        drop(held);
        // Notification alone does not remove the subscription. A new service
        // waiter competes for the same budget until the subscriber repolls.
        let held = hold(&b);
        assert_eq!(step(&mut request(&b, 3, 1)), full);
        assert!(step(&mut parked).is_pending());
        let s = snapshot();
        assert_eq!((s.backpressured_bytes, s.waiting_for_quota_bytes), (7, 0));
        drop(held);
        assert_eq!(step(&mut parked), Poll::Ready(Ok(42)));
        let s = snapshot();
        assert_eq!(
            (s.load.running, s.load.pending(), s.load.waiting_for_quota),
            (0, 0, 0)
        );
        assert_eq!((s.backpressured_bytes, s.waiting_for_quota_bytes), (0, 0));
        assert_eq!(
            (s.peak_waiting_for_quota_bytes, s.peak_backpressured_bytes),
            (7, 7)
        );
        assert_eq!((s.load.rejected, s.rejected_senders), (2, 2));
    }
}

#[test]
fn managed_senders_share_one_rotation_and_never_spend_a_second_queue_budget() {
    for (capacity, bytes) in [(0, 0), (1, 3), (2, 5)] {
        let mut b = KernelBuilder::with_service_channels();
        provider(&mut b, "p", policy(capacity, bytes), 42);
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p"])).unwrap();
        let port = k.service::<Port>("app").unwrap();
        let held = hold(&port);
        let mut calls = [(1, 3), (1, 2), (1, usize::MAX), (2, 5), (2, 1)]
            .map(|(flow, size)| request(&port, flow, size));
        for call in &mut calls {
            assert!(step(call).is_pending());
        }
        let load = port.load().unwrap().unwrap();
        assert_eq!(
            (load.queued, load.queued_bytes, load.backpressured),
            (capacity, bytes, 5 - capacity)
        );
        assert_eq!(load.rejected, 0);
        drop(held);
        // The reservation cannot be stolen by a late sender from the hot flow.
        let mut last = request(&port, 1, 1);
        assert!(step(&mut last).is_pending());
        for i in [0, 3, 1, 4, 2] {
            assert_eq!(step(&mut calls[i]), Poll::Ready(Ok(42)));
        }
        assert_eq!(step(&mut last), Poll::Ready(Ok(42)));
        let l = port.load().unwrap().unwrap();
        assert_eq!(
            (
                l.running,
                l.pending(),
                l.queued_bytes,
                l.rejected,
                l.admitted
            ),
            (0, 0, 0, 0, 7)
        );
        assert_eq!(
            (l.peak_running, l.peak_queued, l.peak_queued_bytes),
            (1, capacity, bytes)
        );
    }
}

#[test]
fn unbuffered_sender_drop_timeout_and_revocation_do_not_lose_a_handoff() {
    let mut b = KernelBuilder::with_service_channels();
    provider(&mut b, "p", policy(0, 0), 42);
    let k = b.build();
    k.set_target("app", Target::from_ids(&["p"])).unwrap();
    let port = k.service::<Port>("app").unwrap();
    let held = hold(&port);
    let (tx, rx) = mpsc::channel();
    let w = Waker::from(Arc::new(Notify(tx)));
    let mut cx = Context::from_waker(&w);
    let mut expired = Box::pin(
        port.call_async_with::<()>(
            CallOptions::default()
                .with_payload_bytes(17)
                .with_deadline(Instant::now() + Duration::from_millis(100)),
            |_, _| panic!("expired sender entered"),
        ),
    );
    assert!(expired.as_mut().poll(&mut cx).is_pending());
    let snapshot = || k.scope_snapshot("app").unwrap().providers["p"];
    assert_eq!(snapshot().backpressured_bytes, 17);
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(
        step(&mut expired),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::DeadlineExceeded)))
    );
    assert_eq!(snapshot().backpressured_bytes, 0);
    let mut first = request(&port, 1, 12);
    let mut second = request(&port, 1, 14);
    let mut last = request(&port, 1, 21);
    assert!(step(&mut first).is_pending());
    assert!(step(&mut second).is_pending());
    assert!(last.as_mut().poll(&mut cx).is_pending());
    drop(second);
    drop(held);
    drop(first); // cancel a selected sender before the next poll
    assert_eq!(snapshot().backpressured_bytes, 0);
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(step(&mut last), Poll::Ready(Ok(42)));
    let load = port.load().unwrap().unwrap();
    assert_eq!(
        (load.expired, load.cancelled, load.running, load.pending()),
        (1, 2, 0, 0)
    );
    let held = hold(&port);
    let mut stale = request(&port, 2, 1);
    assert!(stale.as_mut().poll(&mut cx).is_pending());
    k.close_scope("app");
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(step(&mut stale), Poll::Ready(Err(CallError::Retired)));
    drop(held);
}

#[test]
fn saturated_shared_quota_returns_the_service_to_the_caller_that_can_release_it() {
    for global in [false, true] {
        let mut b = KernelBuilder::with_service_channels();
        if global {
            b.kernel_call_limit(n(1));
        } else {
            b.scope_call_limit(n(1));
        }
        provider(&mut b, "p", policy(0, 0), 42);
        b.register(
            Manifest::new("outer")
                .provide::<Client>(0)
                .inject::<Port>(0),
            |ctx| ctx.provide::<Client>(Box::new(())),
        )
        .unwrap();
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p", "outer"]))
            .unwrap();
        let p = k.service::<Port>("app").unwrap();
        let outer = k.service::<Client>("app").unwrap();
        let mut run = false;
        let mut held = Box::pin(outer.call_async(|_, ctx| {
            Box::pin(async move {
                std::future::poll_fn(|_| {
                    if std::mem::replace(&mut run, true) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                ctx.with_dependency_async::<Port, usize>(|v, _| Box::pin(async { *v }))
                    .await
            })
        }));
        assert!(step(&mut held).is_pending());
        let (a, a_rx) = mpsc::channel();
        let (b, b_rx) = mpsc::channel();
        let w1 = Waker::from(Arc::new(Notify(a)));
        let w2 = Waker::from(Arc::new(Notify(b)));
        let mut abandoned = request(&p, 1, 2);
        let mut waiting = request(&p, 1, 2);
        assert!(
            abandoned
                .as_mut()
                .poll(&mut Context::from_waker(&w1))
                .is_pending()
        );
        assert!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(&w2))
                .is_pending()
        );
        let l = p.load().unwrap().unwrap();
        assert_eq!(
            (l.running, l.queued, l.waiting_for_quota, l.rejected),
            (0, 0, 2, 0)
        );
        assert_eq!(step(&mut held), Poll::Ready(Ok(Ok(42))));
        a_rx.recv_timeout(WAIT).unwrap();
        drop(abandoned); // pass a notification to the next sender
        assert_eq!(
            k.scope_snapshot("app").unwrap().providers["p"].waiting_for_quota_bytes,
            2
        );
        b_rx.recv_timeout(WAIT).unwrap();
        assert_eq!(step(&mut waiting), Poll::Ready(Ok(42)));
        let l = p.load().unwrap().unwrap();
        assert_eq!(
            (l.running, l.pending(), l.waiting_for_quota, l.rejected),
            (0, 0, 0, 0)
        );
        assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
    }
}

#[test]
fn retiring_one_scope_wakes_a_sender_waiting_for_another_scopes_budget() {
    let mut b = KernelBuilder::with_service_channels();
    b.kernel_call_limit(n(1));
    provider(&mut b, "p", policy(0, 0), 7);
    let k = b.build();
    for name in ["a", "b"] {
        k.set_target(name, Target::from_ids(&["p"])).unwrap();
    }
    let a = k.service::<Port>("a").unwrap();
    let b = k.service::<Port>("b").unwrap();
    let held = hold(&a);
    let (tx, rx) = mpsc::channel();
    let w = Waker::from(Arc::new(Notify(tx)));
    let mut wait = request(&b, 0, 0);
    assert!(
        wait.as_mut()
            .poll(&mut Context::from_waker(&w))
            .is_pending()
    );
    assert_eq!(b.load().unwrap().unwrap().waiting_for_quota, 1);
    k.close_scope("b");
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(step(&mut wait), Poll::Ready(Err(CallError::Retired)));
    assert_eq!(k.scope_usage("a").unwrap().in_flight_calls, 1);
    drop(held);
}

#[test]
fn automatic_admission_covers_mixed_handlers_and_respects_unknowns_and_limits() {
    use kernel::{ChannelLimits, Execution, Scheduling};
    struct Async;
    impl Service for Async {
        const ID: ServiceId = ServiceId {
            name: "test.async",
            major: 1,
        };
        const ASYNC_ONLY: bool = true;
        type Api = usize;
    }
    struct LocalSync;
    impl Service for LocalSync {
        const ID: ServiceId = ServiceId {
            name: "test.sync",
            major: 1,
        };
        const HAS_ASYNC_METHODS: Option<bool> = Some(false);
        type Api = usize;
    }
    struct Listener<const ASYNC: bool>;
    impl<const ASYNC: bool> Topic for Listener<ASYNC> {
        const ID: TopicId = TopicId {
            name: "test.listener",
            major: 1,
        };
        const ASYNC_LISTENER: Option<bool> = Some(ASYNC);
        type Payload = ();
    }
    let base = Manifest::new("provider").provide::<Async>(0);
    let inferred = base.scheduling_declaration().unwrap();
    assert_eq!(inferred.execution, Execution::Async);
    assert_eq!(inferred.concurrency, Concurrency::Unlimited);
    assert_eq!(inferred.replication, Replication::Singleton);
    for manifest in [
        Manifest::new("empty"),
        Manifest::new("sync").provide::<LocalSync>(0),
        Manifest::new("notify").observes::<Listener<false>>(),
        Manifest::new("outgoing").emits::<Listener<true>>(),
        Manifest::new("unknown").provide::<Port>(0),
        base.clone().provide_named::<Port>("sync", 0),
        Manifest::new("mixed")
            .provide::<Port>(0)
            .provide::<Async>(0),
        base.clone().observes::<Signal>(),
        base.clone().scheduled(ServiceSchedule::default()),
    ] {
        assert_eq!(manifest.scheduling_declaration(), None);
    }
    for m in [
        base.clone().emits::<Signal>(),
        base.clone().observes_lifecycle(),
        base.clone().observes::<Listener<false>>(),
        base.clone().provide::<LocalSync>(0),
        Manifest::new("mixed")
            .provide::<LocalSync>(0)
            .provide::<Async>(0),
        Manifest::new("listener").observes::<Listener<true>>(),
        Manifest::new("listener")
            .provide::<LocalSync>(0)
            .observes::<Listener<true>>(),
    ] {
        assert_eq!(m.scheduling_declaration(), Some(inferred));
        assert_eq!(
            m.scheduling(Scheduling::SINGLE).scheduling_declaration(),
            Some(Scheduling::SINGLE)
        );
    }
    let cpus = std::thread::available_parallelism().unwrap_or(n(1)).get();
    for (policy, budget, width) in [
        (None, None, cpus),
        (None, Some(3), 3),
        (Some(Scheduling::SINGLE), Some(3), 1),
        (
            Some(Scheduling {
                concurrency: Concurrency::Limited(n(2)),
                ..inferred
            }),
            Some(3),
            2,
        ),
    ] {
        let mut b = KernelBuilder::with_service_channels();
        let mut m = base.clone();
        if let Some(p) = policy {
            m = m.scheduling(p);
        }
        if let Some(k) = budget {
            b.service_channel("provider", ChannelLimits::new(n(k), QueueLimits::NONE));
        }
        b.register(m, |c| c.publish::<Async>(Box::new(1))).unwrap();
        let k = b.build();
        k.set_target("app", Target::from_ids(&["provider"]))
            .unwrap();
        assert_eq!(
            k.service::<Async>("app")
                .unwrap()
                .load()
                .unwrap()
                .unwrap()
                .concurrency_limit,
            width
        );
    }
}

#[test]
fn adaptive_admission_starts_at_cpu_width_and_keeps_the_product_budget() {
    use kernel::{ChannelLimits, Scheduling};
    let cpu = std::thread::available_parallelism().unwrap_or(n(1)).get();
    let timeout = Duration::from_secs(30);
    let budget =
        ChannelLimits::new(n(cpu + 3), QueueLimits::new(2, 16).unwrap()).with_timeout(timeout);
    let bounded = budget.with_adaptive_admission().unwrap();
    assert!(bounded.with_replicas(n(1), n(2)).is_err());
    assert!(
        budget
            .with_replicas(n(1), n(2))
            .unwrap()
            .with_adaptive_admission()
            .is_err()
    );
    let async_handler = Scheduling {
        concurrency: Concurrency::Unlimited,
        ..Scheduling::SINGLE
    };
    let fixed = async_handler.resolve(Some(budget)).unwrap();
    let adaptive = async_handler.resolve(Some(bounded)).unwrap();
    assert_eq!(fixed.initial_concurrency(), n(cpu + 3));
    assert_eq!(adaptive.initial_concurrency(), n(cpu));
    assert_eq!(adaptive.queue_limits(), (2, 16));
    assert_eq!(adaptive.timeout(), Some(timeout));
    for declaration in [Scheduling::SINGLE, Scheduling::default()] {
        assert_eq!(
            declaration
                .resolve(Some(bounded))
                .unwrap()
                .initial_concurrency(),
            n(1)
        );
    }
    let mut builder = KernelBuilder::with_service_channels();
    builder.service_channel("p", bounded);
    builder
        .register(
            Manifest::new("p")
                .provides::<Port>(0)
                .scheduling(async_handler),
            |ctx| ctx.publish::<Port>(Box::new(42)),
        )
        .unwrap();
    let k = builder.build();
    k.set_target("app", Target::from_ids(&["p"])).unwrap();
    let port = k.service::<Port>("app").unwrap();
    let held: Vec<_> = (0..cpu).map(|_| hold(&port)).collect();
    let mut senders: Vec<_> = (0..3).map(|_| request(&port, 0, 8)).collect();
    for f in &mut senders {
        assert!(step(f).is_pending());
    }
    let l = port.load().unwrap().unwrap();
    assert_eq!(
        (l.running, l.queued, l.queued_bytes, l.backpressured),
        (cpu, 2, 16, 1)
    );
    drop(senders.remove(0));
    drop(held);
    for mut f in senders {
        assert_eq!(step(&mut f), Poll::Ready(Ok(42)));
    }
    let l = port.load().unwrap().unwrap();
    assert_eq!(
        (l.concurrency_limit, l.running, l.pending(), l.queued_bytes),
        (cpu, 0, 0, 0)
    );
    assert_eq!((l.cancelled, l.rejected), (1, 0));
}

#[test]
fn default_reentrant_budget_observes_the_process_and_product_overrides_it() {
    use kernel::{ChannelLimits, Execution, Scheduling};
    let cpus = std::thread::available_parallelism().unwrap_or(n(1)).get();
    let async_policy = |concurrency| Scheduling {
        concurrency,
        execution: Execution::Async,
        ..Scheduling::default()
    };
    for (cap, expected) in [
        (Concurrency::Single, 1),
        (Concurrency::Limited(n(3)), 3.min(cpus)),
        (Concurrency::Unlimited, cpus),
    ] {
        let policy = async_policy(cap).resolve(None).unwrap();
        assert_eq!(policy.initial_concurrency().get(), expected);
        assert_eq!(policy.queue_limits(), (0, 0));
    }
    let budget = ChannelLimits::new(n(cpus + 1), QueueLimits::NONE);
    assert_eq!(
        async_policy(Concurrency::Unlimited)
            .resolve(Some(budget))
            .unwrap()
            .initial_concurrency()
            .get(),
        cpus + 1
    );
    assert_eq!(
        Scheduling::default()
            .resolve(Some(budget))
            .unwrap()
            .initial_concurrency()
            .get(),
        1
    );
}

mod deadlines {
    use super::*;

    #[test]
    fn a_timed_handoff_counts_a_cancelled_wait_only_before_claim() {
        let (_kernel, port) = setup(policy(1, 4).with_timeout(Duration::from_secs(30)));
        let load = || port.load().unwrap().unwrap();
        let held = hold(&port);
        let mut abandoned = request(&port, 0, 4);
        assert!(step(&mut abandoned).is_pending());
        assert_eq!(load().queued, 1);
        drop(held);
        assert_eq!(
            (load().running, load().queued, load().queued_bytes),
            (1, 0, 0)
        );
        drop(abandoned);
        assert_eq!(
            (load().running, load().cancelled, load().expired),
            (0, 1, 0)
        );

        let held = hold(&port);
        let mut resumed = request(&port, 0, 4);
        assert!(step(&mut resumed).is_pending());
        drop(held);
        assert_eq!(step(&mut resumed), Poll::Ready(Ok(42)));
        drop(resumed);
        let state = load();
        assert_eq!(
            (state.running, state.pending(), state.queued_bytes),
            (0, 0, 0)
        );
        assert_eq!((state.cancelled, state.expired), (1, 0));
    }

    #[test]
    fn queue_and_execution_share_one_absolute_deadline_and_charge_one_expiry() {
        let (k, port) = setup(policy(3, 12).with_timeout(Duration::from_secs(30)));
        let held = hold(&port);
        let (tx, rx) = mpsc::channel();
        let waker = Waker::from(Arc::new(Notify(tx)));
        let mut cx = Context::from_waker(&waker);
        let end = Instant::now() + Duration::from_millis(150);
        let options = CallOptions::default()
            .with_payload_bytes(4)
            .with_deadline(end);
        let mut head = Box::pin(port.call_async_with::<()>(options, |_, _| panic!("expired head")));
        let mut middle = request(&port, 0, 4);
        let mut tail = Box::pin(port.call_async_with::<()>(options, |_, _| panic!("expired tail")));
        assert!(head.as_mut().poll(&mut cx).is_pending());
        assert!(step(&mut middle).is_pending());
        assert!(tail.as_mut().poll(&mut cx).is_pending());
        let load = || port.load().unwrap().unwrap();
        assert_eq!((load().queued, load().queued_bytes), (3, 12));
        rx.recv_timeout(WAIT).unwrap();
        assert!(Instant::now() >= end);
        // The head receives a handoff before its executor processes the alarm.
        drop(held);
        let expired = || Poll::Ready(Err(CallError::Scheduling(ScheduleError::DeadlineExceeded)));
        assert_eq!(step(&mut tail), expired());
        assert_eq!(step(&mut head), expired());
        assert_eq!(step(&mut middle), Poll::Ready(Ok(42)));
        assert_eq!(
            (
                load().expired,
                load().cancelled,
                load().running,
                load().pending(),
                load().queued_bytes
            ),
            (2, 0, 0, 0, 0)
        );

        let held = hold(&port);
        let (tx, rx) = mpsc::channel();
        let waker = Waker::from(Arc::new(Notify(tx)));
        let mut cx = Context::from_waker(&waker);
        let end = Instant::now() + Duration::from_millis(150);
        let mut call = Box::pin(port.call_async_with(
            CallOptions::default().with_deadline(end),
            |_, ctx| {
                assert_eq!(ctx.deadline(), Some(end));
                Box::pin(pending::<()>())
            },
        ));
        assert!(call.as_mut().poll(&mut cx).is_pending());
        drop(held);
        rx.recv_timeout(WAIT).unwrap();
        assert!(call.as_mut().poll(&mut cx).is_pending());
        assert_eq!(load().running, 1);
        rx.recv_timeout(WAIT).unwrap();
        assert_eq!(step(&mut call), expired());
        assert_eq!(
            (
                load().expired,
                load().cancelled,
                load().running,
                load().pending()
            ),
            (3, 0, 0, 0)
        );
        assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
    }

    #[test]
    fn scope_capacity_wait_does_not_restart_or_lose_the_request_budget() {
        let mut builder = KernelBuilder::with_service_channels();
        builder.scope_call_limit(n(1));
        provider(&mut builder, "p", policy(0, 0), 7);
        builder
            .register(Manifest::new("client").provide::<Client>(0), |ctx| {
                ctx.provide::<Client>(Box::new(()))
            })
            .unwrap();
        let k = builder.build();
        k.set_target("app", Target::from_ids(&["client", "p"]))
            .unwrap();
        let client = k.service::<Client>("app").unwrap();
        let mut held = Box::pin(client.call_async(|_, _| Box::pin(pending::<()>())));
        assert!(step(&mut held).is_pending());
        let port = k.service::<Port>("app").unwrap();
        let load = || port.load().unwrap().unwrap();
        let end = Instant::now() + Duration::from_millis(150);
        let (tx, rx) = mpsc::channel();
        let waker = Waker::from(Arc::new(Notify(tx)));
        let mut wait = Box::pin(
            port.call_async_with::<()>(
                CallOptions::default()
                    .with_payload_bytes(9)
                    .with_deadline(end),
                |_, _| panic!("quota wait expired"),
            ),
        );
        assert!(
            wait.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert_eq!((load().running, load().waiting_for_quota), (0, 1));
        let snapshot = || k.scope_snapshot("app").unwrap().providers["p"];
        assert_eq!(snapshot().waiting_for_quota_bytes, 9);
        rx.recv_timeout(WAIT).unwrap();
        assert!(Instant::now() >= end);
        assert_eq!(
            step(&mut wait),
            Poll::Ready(Err(CallError::Scheduling(ScheduleError::DeadlineExceeded)))
        );
        assert_eq!(
            (load().running, load().waiting_for_quota, load().expired),
            (0, 0, 1)
        );
        assert_eq!(snapshot().waiting_for_quota_bytes, 0);
        assert_eq!(snapshot().peak_waiting_for_quota_bytes, 9);
        drop(held);
        assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
    }

    #[test]
    fn a_poll_returning_after_expiry_keeps_its_slot_until_exit_and_cannot_succeed() {
        let (kernel, port) = setup(policy(1, 8));
        let (entered, ready) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        std::thread::scope(|threads| {
            let service = &port;
            let running = threads.spawn(move || {
                let end = Instant::now() + Duration::from_millis(250);
                let mut call = Box::pin(service.call_async_with(
                    CallOptions::default().with_deadline(end),
                    move |_, ctx| {
                        Box::pin(async move {
                            entered.send(ctx.deadline().unwrap()).unwrap();
                            release.recv_timeout(WAIT).unwrap();
                            assert!(ctx.cancelled());
                            7
                        })
                    },
                ));
                step(&mut call)
            });
            let end = ready.recv_timeout(WAIT).unwrap();
            // A queued peer supplies an independent clock notification.
            // Neither cancellation nor a timer can interrupt an active poll.
            let (tx, rx) = mpsc::channel();
            let waker = Waker::from(Arc::new(Notify(tx)));
            let mut peer = Box::pin(
                port.call_async_with::<()>(CallOptions::default().with_deadline(end), |_, _| {
                    panic!("late peer")
                }),
            );
            assert!(
                peer.as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            rx.recv_timeout(WAIT).unwrap();
            assert!(Instant::now() >= end);
            let expired = CallError::Scheduling(ScheduleError::DeadlineExceeded);
            assert_eq!(step(&mut peer), Poll::Ready(Err(expired)));
            let load = port.load().unwrap().unwrap();
            assert_eq!((load.running, load.expired, load.pending()), (1, 1, 0));
            assert_eq!(kernel.scope_usage("app").unwrap().in_flight_calls, 1);
            resume.send(()).unwrap();
            assert_eq!(
                running.join().unwrap(),
                Poll::Ready(Err(CallError::Scheduling(ScheduleError::DeadlineExceeded)))
            );
        });
        let load = port.load().unwrap().unwrap();
        assert_eq!((load.running, load.expired, load.pending()), (0, 2, 0));
        assert_eq!(kernel.scope_usage("app").unwrap().in_flight_calls, 0);
    }

    #[test]
    fn nested_views_keep_the_earliest_instant_without_affecting_siblings() {
        let mut b = KernelBuilder::new();
        provider(&mut b, "p", policy(1, 8), 7);
        b.register(
            Manifest::new("client")
                .provides::<Client>(0)
                .requires::<Port>(0),
            |ctx| ctx.publish::<Client>(Box::new(())),
        )
        .unwrap();
        let k = b.build();
        k.set_target("app", Target::from_ids(&["p", "client"]))
            .unwrap();
        let entry = k.service::<Client>("app").unwrap();
        let short = Instant::now() + WAIT;
        let long = short + WAIT;
        for (parent, child, expected) in [
            (None, None, None),
            (None, Some(long), Some(long)),
            (Some(short), None, Some(short)),
            (Some(short), Some(long), Some(short)),
            (Some(long), Some(short), Some(short)),
            (Some(short), Some(short), Some(short)),
        ] {
            let options = parent.map_or_else(CallOptions::default, |at| {
                CallOptions::default().with_deadline(at)
            });
            let mut call = Box::pin(entry.call_async_with(options, move |_, ctx| {
                Box::pin(async move {
                    let derived = child.map(|at| ctx.with_deadline(at));
                    let view = derived.as_ref().unwrap_or(&ctx);
                    let at = view
                        .with_dependency_async::<Port, _>(|_, nested| {
                            Box::pin(async move { nested.deadline() })
                        })
                        .await
                        .unwrap();
                    assert_eq!(at, expected);
                    assert_eq!(ctx.deadline(), parent);
                })
            }));
            assert_eq!(step(&mut call), Poll::Ready(Ok(())));
        }
    }
}
