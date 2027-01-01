use std::future::poll_fn;
use std::sync::{Arc, Mutex, mpsc};
use std::task::Poll;
use std::time::Duration;

use kernel::{
    ComponentSelection, Kernel, KernelBuilder, Manifest, PrepareError, Service, ServiceId, Setting,
    SettingError, Topic, TopicId,
};

struct Policy;
impl Setting for Policy {
    type Value = String;

    fn merge(values: &[&String]) -> String {
        values
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }
}

struct Entry;
impl Service for Entry {
    const ID: ServiceId = ServiceId {
        name: "test.entry",
        major: 1,
    };
    type Api = ();
}

struct Notice;
impl Topic for Notice {
    const ID: TopicId = TopicId {
        name: "test.dispatch",
        major: 1,
    };
    type Payload = Mutex<Vec<&'static str>>;
}

fn apply(kernel: &Kernel, ids: &[&str]) {
    kernel.commit(kernel.prepare("app", ids).unwrap()).unwrap();
}

fn policy(kernel: &Kernel, scope: &str) -> String {
    kernel
        .service::<Entry>(scope)
        .unwrap()
        .call(|_, ctx| ctx.setting::<Policy>())
        .unwrap()
        .unwrap()
}

fn register_settings(builder: &mut KernelBuilder) {
    builder
        .register(
            Manifest::new("reader")
                .provides::<Entry>(0)
                .reads::<Policy>()
                .emits::<Notice>(),
            |ctx| ctx.publish::<Entry>(Box::new(())),
        )
        .unwrap();
    for id in ["a", "b", "c"] {
        builder
            .register(
                Manifest::new(id)
                    .observes::<Notice>()
                    .contributes::<Policy>(),
                move |ctx| {
                    ctx.contribute::<Policy>(id.into())?;
                    ctx.on::<Notice>(move |log| {
                        log.lock().unwrap().push(id);
                        Ok(())
                    })?;
                    Ok(())
                },
            )
            .unwrap();
    }
}

#[test]
fn effects_are_private_until_commit_and_withdraw_only_their_own_contribution() {
    let mut builder = KernelBuilder::new();
    register_settings(&mut builder);
    builder
        .register(Manifest::new("broken").contributes::<Policy>(), |ctx| {
            ctx.contribute::<Policy>("never visible".into())?;
            Err("startup failed".into())
        })
        .unwrap();
    let kernel = builder.build();
    apply(&kernel, &["reader", "b"]);
    let candidate = kernel.prepare("app", &["reader", "b", "a"]).unwrap();
    assert_eq!(policy(&kernel, "app"), "b");
    kernel.commit(candidate).unwrap();
    assert_eq!(policy(&kernel, "app"), "a,b");
    assert!(kernel.prepare("app", &["reader", "broken"]).is_err());
    let reader = kernel.service::<Entry>("app").unwrap();
    reader
        .call(|_, ctx| {
            let trace = Mutex::new(Vec::new());
            let revision = ctx.revision();
            apply(&kernel, &["reader", "b", "c"]);
            assert_eq!(policy(&kernel, "app"), "b,c");
            assert_eq!(ctx.setting::<Policy>().unwrap(), "a,b");
            assert_eq!(ctx.revision(), revision);
            ctx.emit::<Notice>(&trace).unwrap();
            assert_eq!(trace.into_inner().unwrap(), ["a", "b"]);
        })
        .unwrap();
    apply(&kernel, &["reader", "c"]);
    apply(&kernel, &["reader", "b", "c"]);
    assert_eq!(kernel.collect_retired(Duration::ZERO).pending, 0);
    assert_eq!(policy(&kernel, "app"), "b,c");
    let trace = Mutex::new(Vec::new());
    reader
        .call(|_, ctx| ctx.emit::<Notice>(&trace))
        .unwrap()
        .unwrap();
    assert_eq!(trace.into_inner().unwrap(), ["b", "c"]);
    let observation = kernel
        .begin_availability_observation(&kernel.registry("app").unwrap())
        .unwrap();
    kernel
        .report_availability(observation, &["reader", "c"])
        .unwrap();
    assert_eq!(policy(&kernel, "app"), "c");
}

#[test]
fn settings_require_both_write_and_read_declarations() {
    let mut builder = KernelBuilder::new();
    builder
        .register(Manifest::new("reader").provides::<Entry>(0), |ctx| {
            assert!(ctx.contribute::<Policy>("forbidden".into()).is_err());
            ctx.publish::<Entry>(Box::new(()))
        })
        .unwrap();
    let kernel = builder.build();
    apply(&kernel, &["reader"]);
    let result = kernel
        .service::<Entry>("app")
        .unwrap()
        .call(|_, ctx| ctx.setting::<Policy>())
        .unwrap();
    assert_eq!(result, Err(SettingError::Forbidden("reader")));
}

#[test]
fn context_identity_spans_startup_call_task_and_cleanup_but_not_other_candidates() {
    let mut builder = KernelBuilder::new();
    let (send, recv) = mpsc::channel();
    builder
        .register(Manifest::new("p").provides::<Entry>(0), move |ctx| {
            let id = ctx.plugin().clone();
            assert!(ctx.events().plugin().same_instance(&id));
            assert_eq!(id.scope(), "app");
            assert_eq!(id.component(), "p");
            let cleanup = send.clone();
            ctx.defer(move |ctx| {
                cleanup.send(("cleanup", ctx.plugin().clone()))?;
                Ok(())
            });
            let task = send.clone();
            ctx.spawn_on_activation("identity", move |ctx| {
                task.send(("task", ctx.plugin().clone()))?;
                Ok(())
            })?;
            send.send(("start", id))?;
            ctx.publish::<Entry>(Box::new(()))
        })
        .unwrap();
    let kernel = builder.build();
    let first = kernel.prepare("app", &["p"]).unwrap();
    let second = kernel.prepare("app", &["p"]).unwrap();
    let first_id = recv.recv().unwrap().1;
    let second_id = recv.recv().unwrap().1;
    assert_eq!(
        first_id.activation_revision(),
        second_id.activation_revision()
    );
    assert!(!first_id.same_instance(&second_id));
    drop(second);
    assert!(recv.recv().unwrap().1.same_instance(&second_id));
    kernel.commit(first).unwrap();
    let (kind, task) = recv.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(kind, "task");
    assert!(task.same_instance(&first_id));
    kernel
        .service::<Entry>("app")
        .unwrap()
        .call(|_, ctx| assert!(ctx.plugin().same_instance(&first_id)))
        .unwrap();
    apply(&kernel, &[]);
    assert_eq!(kernel.collect_retired(Duration::from_secs(3)).pending, 0);
    let (kind, cleanup) = recv.recv().unwrap();
    assert_eq!(kind, "cleanup");
    assert!(cleanup.same_instance(&first_id));
}

#[test]
fn async_cleanup_waits_in_reverse_order_and_reports_every_error_even_on_rollback() {
    let mut builder = KernelBuilder::new();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let log = trace.clone();
    builder
        .register_configured(Manifest::new("p"), move |ctx, fail: &bool| {
            let first = log.clone();
            ctx.defer(move |_| {
                first.lock().unwrap().push(1);
                Err("first".into())
            });
            let second = log.clone();
            ctx.defer_async(move |ctx| {
                Box::pin(async move {
                    assert_eq!(ctx.plugin().component(), "p");
                    let mut initial = true;
                    poll_fn(move |cx| {
                        if std::mem::take(&mut initial) {
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        Poll::Ready(())
                    })
                    .await;
                    second.lock().unwrap().push(2);
                    Err("second".into())
                })
            });
            let third = log.clone();
            ctx.defer_async(move |_| {
                Box::pin(async move {
                    third.lock().unwrap().push(3);
                    Ok(())
                })
            });
            if *fail {
                return Err("abort".into());
            }
            Ok(())
        })
        .unwrap();
    let kernel = builder.build();
    let attempt =
        |fail| kernel.prepare_configured("app", &[ComponentSelection::configured("p", fail)]);
    let Err(PrepareError::Component { cleanup, .. }) = attempt(true) else {
        panic!("expected rollback")
    };
    assert_eq!(
        cleanup
            .iter()
            .map(|e| e.reason.as_str())
            .collect::<Vec<_>>(),
        ["second", "first"]
    );
    drop(attempt(false).unwrap());
    kernel.commit(attempt(false).unwrap()).unwrap();
    apply(&kernel, &[]);
    let report = kernel.collect_retired(Duration::ZERO);
    assert_eq!(report.cleaned[0].failures.len(), 2);
    assert_eq!(*trace.lock().unwrap(), [3, 2, 1].repeat(3));
}

use kernel::{
    AvailabilityError, CallError, ComponentBatch, ReconcileError, ServiceKey, SuspensionReason,
    Target,
};

struct Source;
impl Service for Source {
    const ID: ServiceId = ServiceId {
        name: "test.source",
        major: 1,
    };
    type Api = usize;
}

struct Parent;
impl Service for Parent {
    const ID: ServiceId = ServiceId {
        name: "test.parent",
        major: 1,
    };
    type Api = ();
}

fn hierarchy() -> Kernel {
    let mut builder = KernelBuilder::new();
    register_settings(&mut builder);
    for (id, n) in [("primary", 1), ("backup", 2), ("custom", 3)] {
        builder
            .register(Manifest::new(id).provides::<Source>(1), move |ctx| {
                ctx.publish::<Source>(Box::new(n))
            })
            .unwrap();
    }
    builder
        .register(
            Manifest::new("shared")
                .requires::<Source>(1)
                .provides::<Parent>(0),
            |ctx| ctx.publish::<Parent>(Box::new(())),
        )
        .unwrap();
    builder
        .register(
            Manifest::new("leaf")
                .requires::<Source>(1)
                .requires::<Parent>(0)
                .provides::<Entry>(0)
                .reads::<Policy>(),
            |ctx| ctx.publish::<Entry>(Box::new(())),
        )
        .unwrap();
    builder.build()
}

fn report(kernel: &Kernel, scope: &str, ids: &[&str]) {
    let registry = kernel.registry(scope).unwrap();
    let ticket = kernel.begin_availability_observation(&registry).unwrap();
    kernel.report_availability(ticket, ids).unwrap();
}

fn read_source(kernel: &Kernel, scope: &str) -> usize {
    kernel
        .service::<Source>(scope)
        .unwrap()
        .call(|value, _| *value)
        .unwrap()
}

fn read_leaf(ctx: &kernel::CallContext<'_>) -> (usize, usize) {
    let local = ctx.with_dependency::<Source, _>(|value, _| *value).unwrap();
    let parent = ctx
        .with_dependency::<Parent, _>(|_, ctx| {
            assert_eq!(ctx.plugin().scope(), "root");
            ctx.with_dependency::<Source, _>(|value, _| *value).unwrap()
        })
        .unwrap();
    (local, parent)
}

#[test]
fn managed_recovery_requires_only_an_availability_report() {
    let k = hierarchy();
    k.set_target("root", Target::from_ids(&["primary", "shared"]))
        .unwrap();
    let before = k.service::<Parent>("root").unwrap();
    report(&k, "root", &["shared"]);
    assert!(k.service::<Parent>("root").is_none());
    assert!(before.call(|_, _| ()).is_err());
    let suspended = k.target_report("root").unwrap().suspended;
    assert_eq!(suspended.len(), 2);
    assert_eq!(suspended[1].reason, SuspensionReason::WaitingFor("primary"));
    report(&k, "root", &["shared", "primary"]);
    assert!(k.target_report("root").unwrap().suspended.is_empty());
    let after = k.service::<Parent>("root").unwrap();
    assert_eq!(
        after.call(|_, ctx| ctx.with_dependency::<Source, _>(|s, _| *s)),
        Ok(Ok(1))
    );
    assert!(before.call(|_, _| ()).is_err());
    let rev = k.status("root").revision;
    report(&k, "root", &["primary", "shared"]);
    assert_eq!(k.status("root").revision, rev);
}

#[test]
fn a_late_factory_automatically_activates_its_waiting_consumers() {
    let k = hierarchy();
    let waiting = k
        .set_target("root", Target::from_ids(&["late", "shared"]))
        .unwrap();
    assert_eq!(waiting.unregistered, ["late"]);
    assert_eq!(
        waiting.suspended[0].reason,
        SuspensionReason::MissingService(ServiceKey::unnamed(Source::ID))
    );
    assert!(k.service::<Parent>("root").is_none());
    let mut batch = ComponentBatch::new();
    batch
        .register(Manifest::new("late").provides::<Source>(1), |ctx| {
            ctx.publish::<Source>(Box::new(42))
        })
        .unwrap();
    k.register_components(batch).unwrap();
    assert_eq!(read_source(&k, "root"), 42);
    assert!(k.service::<Parent>("root").is_some());
    assert!(k.target_report("root").unwrap().unregistered.is_empty());
    assert!(k.target_report("root").unwrap().suspended.is_empty());
}

fn redundant() -> Target {
    Target::from_ids(&["shared", "backup", "primary", "a"]).prefer(&["primary", "backup"])
}

#[test]
fn parent_switch_is_automatic_and_a_child_cannot_redirect_a_parents_imports() {
    let k = hierarchy();
    k.set_target("root", redundant()).unwrap();
    let root = k.registry("root").unwrap();
    let child = Target::from_ids(&["leaf", "custom", "b"])
        .inherit(&root)
        .isolate::<Source>(None);
    k.set_target("child", child.clone()).unwrap();
    let base = k.registry("child").unwrap();
    k.set_target("nested", Target::from_ids(&["reader", "c"]).inherit(&base))
        .unwrap();
    k.set_target(
        "isolated",
        Target::from_ids(&["reader", "c"])
            .inherit(&base)
            .isolate_setting::<Policy>(),
    )
    .unwrap();
    assert_eq!(policy(&k, "nested"), "a,b,c");
    assert_eq!(policy(&k, "isolated"), "c");
    let provider = base
        .services
        .iter()
        .find(|item| item.binding.key() == ServiceKey::unnamed(Parent::ID))
        .unwrap();
    assert_eq!(provider.origin.scope(), "root");
    assert!(
        provider.origin.same_instance(
            &root
                .services
                .iter()
                .find(|s| s.binding.provider == "shared")
                .unwrap()
                .origin
        )
    );
    assert_eq!(k.scope_usage("nested").unwrap().component_instances, 2);
    let old_leaf = k.service::<Entry>("child").unwrap();
    let old_local = k.service::<Source>("child").unwrap();
    let old_parent = k.service::<Parent>("nested").unwrap();
    assert_eq!(old_leaf.call(|_, ctx| read_leaf(&ctx)).unwrap(), (3, 1));
    k.set_target("root", Target::from_ids(&["backup", "shared", "a"]))
        .unwrap();
    assert!(old_parent.call(|_, _| ()).is_err());
    assert_eq!(old_local.call(|n, _| *n), Ok(3));
    assert_eq!(
        k.service::<Entry>("child")
            .unwrap()
            .call(|_, ctx| read_leaf(&ctx)),
        Ok((3, 2))
    );
    assert_eq!(read_source(&k, "nested"), 3);
    assert!(old_leaf.call(|_, _| ()).is_err());
    k.set_target("root", redundant()).unwrap();
    report(&k, "root", &["backup", "shared", "a"]);
    assert_eq!(read_source(&k, "root"), 2);
    assert_eq!(
        k.service::<Entry>("child")
            .unwrap()
            .call(|_, ctx| read_leaf(&ctx)),
        Ok((3, 2))
    );
    report(&k, "root", &["backup", "shared", "a", "primary"]);
    assert_eq!(read_source(&k, "root"), 1);
    assert_eq!(read_source(&k, "child"), 3);
    assert_eq!(
        k.service::<Entry>("child")
            .unwrap()
            .call(|_, ctx| read_leaf(&ctx)),
        Ok((3, 1))
    );
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
    k.set_target(
        "child",
        Target::from_ids(&["leaf"])
            .inherit(&root)
            .isolate::<Source>(None),
    )
    .unwrap();
    assert!(k.service::<Source>("child").is_none());
    assert!(k.service::<Source>("nested").is_none());
    assert!(k.service::<Entry>("child").is_none());
    assert!(k.service::<Parent>("child").is_some());
    assert_eq!(
        k.target_report("child").unwrap().suspended[0].reason,
        SuspensionReason::MissingService(ServiceKey::unnamed(Source::ID))
    );
    k.set_target("child", child).unwrap();
    assert_eq!(read_source(&k, "child"), 3);
}

#[test]
fn draining_child_holds_old_parent_dependencies_until_its_last_call_finishes() {
    let kernel = hierarchy();
    kernel
        .set_target("root", Target::from_ids(&["primary", "shared"]))
        .unwrap();
    let root = kernel.registry("root").unwrap();
    kernel
        .set_target("app", Target::from_ids(&["leaf"]).inherit(&root))
        .unwrap();
    let old = kernel.service::<Entry>("app").unwrap();
    old.call(|_, ctx| {
        kernel
            .set_target("root", Target::from_ids(&["backup", "shared"]))
            .unwrap();
        assert_eq!(read_leaf(&ctx), (1, 1));
        assert_eq!(
            kernel
                .service::<Entry>("app")
                .unwrap()
                .call(|_, ctx| read_leaf(&ctx)),
            Ok((2, 2))
        );
        assert_eq!(kernel.collect_retired(Duration::ZERO).pending, 2);
        report(&kernel, "root", &["shared", "backup"]);
        assert_eq!(
            ctx.with_dependency::<Source, _>(|_, _| ()),
            Err(CallError::Withdrawn("primary"))
        );
    })
    .unwrap();
    assert_eq!(kernel.collect_retired(Duration::ZERO).pending, 0);
}

#[test]
fn child_identity_does_not_survive_parent_closure_and_scope_cycles_are_rejected() {
    let k = hierarchy();
    k.set_target("root", redundant()).unwrap();
    let base = k.registry("root").unwrap();
    let target = Target::from_ids(&["leaf"]).inherit(&base);
    k.set_target("child", target.clone()).unwrap();
    let old_child = k.registry("child").unwrap();
    let stale = k.begin_availability_observation(&old_child).unwrap();
    assert!(matches!(
        k.set_target("root", redundant().inherit(&old_child)),
        Err(ReconcileError::Prepare(PrepareError::InvalidTarget(_)))
    ));
    assert_eq!(read_source(&k, "child"), 1);
    k.close_scope("root");
    assert!(k.service::<Source>("child").is_none());
    let collected = k.collect_retired(Duration::ZERO);
    assert_eq!(collected.closed_scopes.len(), 2);
    k.set_target("root", redundant()).unwrap();
    assert_eq!(
        k.set_target("child", target),
        Err(ReconcileError::Prepare(PrepareError::ParentChanged))
    );
    assert_eq!(
        k.report_availability(stale, &["leaf"]),
        Err(AvailabilityError::StaleScope)
    );
}

#[test]
fn reloaded_equal_configuration_reuses_healthy_instances() {
    let mut builder = KernelBuilder::new();
    let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let started = starts.clone();
    builder
        .register_configured(
            Manifest::new("source").provides::<Source>(0),
            move |ctx, value: &usize| {
                started.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ctx.publish::<Source>(Box::new(*value))
            },
        )
        .unwrap();
    let k = builder.build();
    let target =
        |value: usize| Target::new(&[ComponentSelection::configured_value("source", value)]);
    assert_eq!(k.set_target("app", target(7)).unwrap().revision, 1);
    let original = k.service::<Source>("app").unwrap();
    assert_eq!(k.set_target("app", target(7)).unwrap().revision, 1);
    assert_eq!(original.call(|v, _| *v), Ok(7));
    assert_eq!(k.set_target("app", target(8)).unwrap().revision, 2);
    assert!(original.call(|_, _| ()).is_err());
    assert_eq!(starts.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[test]
fn an_explicit_collector_waits_for_another_cleanup_owner_only_within_budget() {
    use std::task::{Context, Wake, Waker};
    struct Released(mpsc::Sender<()>);
    impl Wake for Released {
        fn wake(self: Arc<Self>) {
            self.0.send(()).unwrap();
        }
    }
    let timeout = Duration::from_secs(5);
    let mut b = KernelBuilder::new();
    let (started, entered) = mpsc::channel();
    let (release, done) = mpsc::channel();
    let done = Arc::new(Mutex::new(done));
    b.register(Manifest::new("job"), move |ctx| {
        let (started, done) = (started.clone(), done.clone());
        ctx.defer(move |_| {
            started.send(())?;
            done.lock().unwrap().recv_timeout(timeout)?;
            Ok(())
        });
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.commit(k.prepare("test", &["job"]).unwrap()).unwrap();
    k.commit(k.prepare("test", &[]).unwrap()).unwrap();
    let (notify, result) = mpsc::channel();
    std::thread::scope(|threads| {
        let owner = threads.spawn(|| k.collect_retired(Duration::ZERO));
        entered.recv_timeout(timeout).unwrap();
        assert_eq!(k.collect_retired(Duration::ZERO).pending, 1);
        let snapshot = k.registry("test").unwrap();
        let (signal, received) = mpsc::channel();
        let waker = Waker::from(Arc::new(Released(signal)));
        let mut cx = Context::from_waker(&waker);
        // Calls and tasks have drained, but another thread still owns cleanup.
        let mut work = Box::pin(k.wait_retired_work(&snapshot));
        assert_eq!(work.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        let mut earlier = Box::pin(k.wait_reclaimed_at(&snapshot, 0));
        assert_eq!(earlier.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        let mut cancelled = Box::pin(k.wait_reclaimed_at(&snapshot, 1));
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
        assert_eq!(k.scope_usage("test").unwrap().async_event_waits, 0);
        let mut wait = Box::pin(k.wait_reclaimed_at(&snapshot, 1));
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        // No scheduling assumptions: the owner cannot finish before release.
        let budget = Duration::from_millis(15);
        let start = std::time::Instant::now();
        assert_eq!(k.collect_retired(budget).pending, 1);
        assert!(start.elapsed() >= budget);
        let observer = threads.spawn(|| notify.send(k.collect_retired(timeout)).unwrap());
        assert!(matches!(
            result.recv_timeout(budget),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(received.try_recv(), Err(mpsc::TryRecvError::Empty));
        release.send(()).unwrap();
        received.recv_timeout(timeout).unwrap();
        assert_eq!(wait.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        assert_eq!(k.scope_usage("test").unwrap().async_event_waits, 0);
        let peer = result.recv_timeout(timeout).unwrap();
        assert_eq!(peer.pending, 0);
        assert!(peer.cleaned.is_empty());
        observer.join().unwrap();
        let own = owner.join().unwrap();
        assert_eq!(own.cleaned.len(), 1);
        assert!(own.cleaned[0].failures.is_empty());
    });
}

#[test]
fn cancelled_async_reaping_resumes_the_same_cleanup_with_resources_held() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Waker};
    let mut builder = KernelBuilder::new();
    let released = Arc::new(AtomicBool::new(false));
    let fires = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Vec::new()));
    let ready = released.clone();
    let calls = fires.clone();
    let trace = log.clone();
    builder
        .register(
            Manifest::new("worker").reserves_exclusively("lease"),
            move |ctx| {
                let done = trace.clone();
                ctx.defer(move |_| {
                    done.lock().unwrap().push("end");
                    Ok(())
                });
                let trace = trace.clone();
                let ready = ready.clone();
                let calls = calls.clone();
                ctx.defer_async(move |_| {
                    Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        trace.lock().unwrap().push("begin");
                        poll_fn(|_| {
                            if ready.load(Ordering::SeqCst) {
                                Poll::Ready(())
                            } else {
                                Poll::Pending
                            }
                        })
                        .await;
                        trace.lock().unwrap().push("resume");
                        Ok(())
                    })
                });
                Ok(())
            },
        )
        .unwrap();
    let kernel = builder.build();
    apply(&kernel, &["worker"]);
    apply(&kernel, &[]);
    let mut cx = Context::from_waker(Waker::noop());
    {
        let mut cleanup = Box::pin(kernel.collect_retired_async());
        assert!(cleanup.as_mut().poll(&mut cx).is_pending());
        assert_eq!(kernel.collect_retired(Duration::ZERO).pending, 1);
    }
    assert!(matches!(
        kernel.prepare("other", &["worker"]),
        Err(PrepareError::ExclusiveResourceBusy { .. })
    ));
    assert_eq!(*log.lock().unwrap(), ["begin"]);
    released.store(true, Ordering::SeqCst);
    let mut resume = Box::pin(kernel.collect_retired_async());
    let Poll::Ready(report) = resume.as_mut().poll(&mut cx) else {
        panic!("cleanup did not resume")
    };
    assert_eq!(report.pending, 0);
    assert_eq!(fires.load(Ordering::SeqCst), 1);
    assert_eq!(*log.lock().unwrap(), ["begin", "resume", "end"]);
    assert!(kernel.prepare("other", &["worker"]).is_ok());
}

#[test]
fn continuous_rebinding_does_not_fill_the_retirement_queue() {
    let mut builder = KernelBuilder::new();
    builder.retirement_limit(std::num::NonZeroUsize::MIN);
    for (id, n) in [("primary", 1), ("backup", 2)] {
        builder
            .register(Manifest::new(id).provides::<Source>(1), move |ctx| {
                ctx.publish::<Source>(Box::new(n))
            })
            .unwrap();
    }
    let k = builder.build();
    k.set_target(
        "root",
        Target::from_ids(&["primary", "backup"]).prefer(&["primary", "backup"]),
    )
    .unwrap();
    k.set_target(
        "child",
        Target::default().inherit(&k.registry("root").unwrap()),
    )
    .unwrap();
    for i in 0..120 {
        let (available, expected) = if i % 2 == 0 {
            ("backup", 2)
        } else {
            ("primary", 1)
        };
        report(&k, "root", &[available]);
        assert_eq!(read_source(&k, "child"), expected);
        assert_eq!(k.scope_usage("root").unwrap().component_instances, 1);
    }
}

#[derive(Default)]
struct WakeCount(std::sync::atomic::AtomicUsize);

impl std::task::Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn mid_start_registration_wakes_only_interested_assemblies_and_replans() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Waker};

    let k = hierarchy();
    let starts = Arc::new(AtomicUsize::new(0));
    let undos = Arc::new(AtomicUsize::new(0));
    let attempts = starts.clone();
    let withdrawals = undos.clone();
    let mut factories = ComponentBatch::new();
    factories
        .register_async(Manifest::new("wait"), move |ctx| {
            let disposed = withdrawals.clone();
            ctx.defer(move |_| {
                disposed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Box::pin(std::future::pending())
            } else {
                Box::pin(async { Ok(()) })
            }
        })
        .unwrap();
    k.register_components(factories).unwrap();
    let mut run =
        Box::pin(k.set_target_async("app", Target::from_ids(&["shared", "wait", "late"])));
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(run.as_mut().poll(&mut cx).is_pending());
    let mut unrelated = ComponentBatch::new();
    unrelated
        .register(Manifest::new("other"), |_| Ok(()))
        .unwrap();
    k.register_components(unrelated).unwrap();
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
    let mut added = ComponentBatch::new();
    added
        .register(Manifest::new("late").provides::<Source>(1), |ctx| {
            ctx.publish::<Source>(Box::new(77))
        })
        .unwrap();
    k.register_components(added).unwrap();
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    assert!(k.registry("app").is_none());
    let Poll::Ready(Ok(result)) = run.as_mut().poll(&mut cx) else {
        panic!("missed registration");
    };
    assert_eq!(result.revision, 1);
    assert!(result.unregistered.is_empty());
    assert!(result.suspended.is_empty());
    assert_eq!(read_source(&k, "app"), 77);
    assert!(k.service::<Parent>("app").is_some());
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(undos.load(Ordering::SeqCst), 1);
    assert_eq!(k.scope_usage("app").unwrap().preparations, 0);
}

#[test]
fn deregistering_a_standby_and_readding_it_refreshes_the_waiting_target() {
    use std::task::{Context, Waker};
    let k = hierarchy();
    let target = redundant();
    k.set_target("app", target).unwrap();
    let original = k.service::<Source>("app").unwrap();
    k.unregister_components(&["backup"]).unwrap();
    assert_eq!(k.target_report("app").unwrap().unregistered, ["backup"]);
    assert_eq!(original.call(|n, _| *n), Ok(1));
    let mut batch = ComponentBatch::new();
    batch
        .register_async(Manifest::new("backup").provides::<Source>(1), |ctx| {
            Box::pin(async move { ctx.publish::<Source>(Box::new(5)) })
        })
        .unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let mut install = Box::pin(k.register_components_async(batch));
    assert!(matches!(
        install.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert!(k.target_report("app").unwrap().unregistered.is_empty());
    let registry = k.registry("app").unwrap();
    let observation = k.begin_availability_observation(&registry).unwrap();
    let mut refresh =
        Box::pin(k.report_availability_async(observation, &["backup", "shared", "a"]));
    assert!(matches!(refresh.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    assert_eq!(read_source(&k, "app"), 5);
}

#[test]
fn changing_an_ancestor_wakes_a_private_async_child_and_rejects_its_stale_bindings() {
    use std::task::{Context, Waker};
    let k = hierarchy();
    let mut batch = ComponentBatch::new();
    batch
        .register_async(Manifest::new("pending").requires::<Parent>(0), |_| {
            Box::pin(std::future::pending())
        })
        .unwrap();
    k.register_components(batch).unwrap();
    k.set_target("root", redundant()).unwrap();
    let root = k.registry("root").unwrap();
    let request = Target::from_ids(&["pending"]).inherit(&root);
    let mut run = Box::pin(k.set_target_async("app", request));
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(run.as_mut().poll(&mut cx).is_pending());
    k.set_target("root", Target::from_ids(&["backup", "shared"]))
        .unwrap();
    assert_eq!(wakes.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        run.as_mut().poll(&mut cx),
        Poll::Ready(Err(ReconcileError::Prepare(PrepareError::ParentChanged)))
    );
    assert!(k.registry("app").is_none());
    assert_eq!(k.scope_usage("root").unwrap().retirements, 0);
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
}

#[test]
fn dropping_a_superseded_startup_releases_the_last_local_pins() {
    use std::task::{Context, Waker};
    let k = hierarchy();
    let mut batch = ComponentBatch::new();
    batch
        .register_async(
            Manifest::new("waiter"),
            |_| Box::pin(std::future::pending()),
        )
        .unwrap();
    k.register_components(batch).unwrap();
    k.set_target("app", Target::from_ids(&["primary", "shared"]))
        .unwrap();
    let mut start =
        Box::pin(k.set_target_async("app", Target::from_ids(&["primary", "shared", "waiter"])));
    assert!(
        start
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    k.set_target("app", Target::from_ids(&["backup"])).unwrap();
    assert_eq!(k.scope_usage("app").unwrap().retirements, 1);
    drop(start);
    let usage = k.scope_usage("app").unwrap();
    assert_eq!(usage.retirements, 0);
    assert_eq!(usage.component_instances, 1);
}

#[test]
fn a_held_call_cannot_reenter_a_local_consumer_after_an_inherited_fault() {
    let k = hierarchy();
    k.set_target("root", Target::from_ids(&["primary"]))
        .unwrap();
    k.set_target(
        "middle",
        Target::from_ids(&["shared"]).inherit(&k.registry("root").unwrap()),
    )
    .unwrap();
    k.set_target(
        "app",
        Target::from_ids(&["leaf"]).inherit(&k.registry("middle").unwrap()),
    )
    .unwrap();
    let entry = k.service::<Entry>("app").unwrap();
    entry
        .call(|_, ctx| {
            k.set_target("root", Target::from_ids(&["backup"])).unwrap();
            assert_eq!(ctx.with_dependency::<Parent, _>(|_, _| ()), Ok(()));
            report(&k, "root", &["backup"]);
            assert_eq!(
                ctx.with_dependency::<Parent, _>(|_, _| ()),
                Err(CallError::Withdrawn("shared"))
            );
            assert_eq!(read_source(&k, "app"), 2);
        })
        .unwrap();
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
}

#[test]
fn a_retained_worker_pins_only_its_imports_and_can_clean_up_after_host_drop() {
    let mut builder = KernelBuilder::new();
    builder.retirement_limit(std::num::NonZeroUsize::MIN);
    let (started_tx, started_rx) = mpsc::channel();
    let (released_tx, released_rx) = mpsc::channel();
    let (drained_tx, drained_rx) = mpsc::channel();
    let released_rx = Arc::new(Mutex::new(released_rx));
    builder
        .register(Manifest::new("source").provides::<Source>(1), |ctx| {
            ctx.publish::<Source>(Box::new(77))
        })
        .unwrap();
    builder
        .register(Manifest::new("extra"), |_| Ok(()))
        .unwrap();
    builder
        .register(
            Manifest::new("bridge")
                .requires::<Source>(1)
                .provides::<Parent>(0),
            |ctx| ctx.publish::<Parent>(Box::new(())),
        )
        .unwrap();
    builder
        .register(Manifest::new("task").requires::<Parent>(0), move |ctx| {
            let started = started_tx.clone();
            let release = released_rx.clone();
            let drained = drained_tx.clone();
            ctx.defer(move |ctx| {
                let value = ctx.with_dependency::<Parent, _>(|_, middle| {
                    middle.with_dependency::<Source, _>(|v, _| *v)
                })??;
                drained.send(value)?;
                Ok(())
            });
            ctx.spawn_on_activation("hold", move |_| {
                started.send(())?;
                release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))?;
                Ok(())
            })?;
            Ok(())
        })
        .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("root", Target::from_ids(&["source"]))
        .unwrap();
    kernel
        .set_target(
            "middle",
            Target::from_ids(&["bridge"]).inherit(&kernel.registry("root").unwrap()),
        )
        .unwrap();
    kernel
        .set_target(
            "leaf",
            Target::from_ids(&["task"]).inherit(&kernel.registry("middle").unwrap()),
        )
        .unwrap();
    started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    for _ in 0..15 {
        for target in [
            Target::from_ids(&["source", "extra"]),
            Target::from_ids(&["source"]),
        ] {
            kernel.set_target("root", target).unwrap();
            for name in ["root", "middle", "leaf"] {
                assert_eq!(kernel.scope_usage(name).unwrap().retirements, 0);
            }
            assert_eq!(kernel.scope_usage("leaf").unwrap().managed_tasks, 1);
        }
    }
    drop(kernel);
    assert!(drained_rx.try_recv().is_err());
    released_tx.send(()).unwrap();
    assert_eq!(drained_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 77);
    assert!(started_rx.try_recv().is_err());
}

#[test]
fn critical_failure_activates_the_standby_and_rejects_a_stale_health_check() {
    use std::task::{Context, Waker};
    let mut builder = KernelBuilder::new();
    builder.kernel_task_limit(std::num::NonZeroUsize::MIN);
    builder.preparation_limit(std::num::NonZeroUsize::MIN);
    builder.async_task_executor(|mut task| {
        assert!(
            task.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready()
        );
    });
    builder
        .register(Manifest::new("primary").provides::<Source>(1), |ctx| {
            ctx.publish::<Source>(Box::new(1))
        })
        .unwrap();
    builder
        .register_async(Manifest::new("backup").provides::<Source>(1), |ctx| {
            Box::pin(async move { ctx.publish::<Source>(Box::new(2)) })
        })
        .unwrap();
    let kernel = builder.build();
    let target = Target::from_ids(&["backup", "primary"]).prefer(&["primary", "backup"]);
    kernel.set_target("root", target).unwrap();
    let snapshot = kernel.registry("root").unwrap();
    kernel
        .set_target("child", Target::default().inherit(&snapshot))
        .unwrap();
    let stale = kernel.begin_availability_observation(&snapshot).unwrap();
    let original = kernel.service::<Source>("root").unwrap();
    original
        .call(|_, ctx| {
            ctx.spawn_critical_task_async("health", |_| {
                Box::pin(async { Err("task failed".into()) })
            })
            .unwrap();
            assert!(original.call(|_, _| ()).is_err());
            assert_eq!(read_source(&kernel, "child"), 2);
        })
        .unwrap();
    let state = kernel.target_report("root").unwrap();
    assert_eq!(state.failed, ["primary"]);
    assert_eq!(state.standby, ["primary"]);
    assert_eq!(
        kernel.report_availability(stale, &["backup", "primary"]),
        Err(AvailabilityError::StaleObservation)
    );
    assert_eq!(read_source(&kernel, "root"), 2);
    let collected = kernel.collect_retired(Duration::ZERO);
    assert_eq!(collected.pending, 0);
    assert_eq!(
        state.last_reclamation_failure.unwrap().task_failures.len(),
        1
    );
    report(&kernel, "root", &["backup", "primary"]);
    assert_eq!(read_source(&kernel, "child"), 1);
    assert!(kernel.target_report("root").unwrap().failed.is_empty());
    assert!(original.call(|_, _| ()).is_err());
}

#[test]
fn returning_calls_defer_only_their_own_cleanup_and_never_lose_the_last_wake() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::task::{Context, Waker};

    fn fixture() -> (Kernel, Arc<AtomicUsize>) {
        let mut builder = KernelBuilder::new();
        let finished = Arc::new(AtomicUsize::new(0));
        let count = finished.clone();
        builder
            .register(Manifest::new("entry").provides::<Entry>(0), move |ctx| {
                let count = count.clone();
                ctx.defer(move |_| {
                    count.fetch_add(1, SeqCst);
                    Ok(())
                });
                ctx.publish::<Entry>(Box::new(()))
            })
            .unwrap();
        (builder.build(), finished)
    }
    fn retire(k: &Kernel) -> u32 {
        k.set_target("app", Target::from_ids(&["entry"])).unwrap();
        k.service::<Entry>("app")
            .unwrap()
            .call(|_, _| {
                k.set_target("app", Target::default()).unwrap();
                42
            })
            .unwrap()
    }
    fn poll<T>(work: impl Future<Output = T>) -> Poll<T> {
        std::pin::pin!(work).poll(&mut Context::from_waker(Waker::noop()))
    }

    let (k, done) = fixture();
    let (other, foreign) = fixture();
    let request = k.defer_return_cleanup(async {
        // Nested polls have their own batches. Dropping an unused return
        // callback must drive cleanup, even inside another host poll.
        let Poll::Ready((42, inner)) = poll(k.defer_return_cleanup(async { retire(&k) })) else {
            panic!("nested request did not finish");
        };
        assert_eq!(done.load(SeqCst), 0);
        drop(inner);
        assert_eq!(done.load(SeqCst), 1);
        retire(&other);
        assert_eq!(foreign.load(SeqCst), 1);
        retire(&k)
    });
    let Poll::Ready((42, collect)) = poll(request) else {
        panic!("request did not finish");
    };
    assert_eq!(done.load(SeqCst), 1);
    assert_eq!(k.scope_usage("app").unwrap().in_flight_calls, 0);
    assert_eq!(k.scope_usage("app").unwrap().retirements, 1);
    std::thread::scope(|threads| threads.spawn(collect).join().unwrap());
    assert_eq!(done.load(SeqCst), 2);

    let mut waiting = Box::pin(k.defer_return_cleanup(async {
        retire(&k);
        std::future::pending::<()>().await
    }));
    assert!(poll(waiting.as_mut()).is_pending());
    assert_eq!(done.load(SeqCst), 3);
    drop(waiting);
    assert_eq!(done.load(SeqCst), 3);

    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = poll(k.defer_return_cleanup(async {
            retire(&k);
            panic!("stop this poll");
        }));
    }));
    assert!(interrupted.is_err());
    assert_eq!(done.load(SeqCst), 4);
    retire(&k);
    assert_eq!(done.load(SeqCst), 5);

    // A peer may already have reclaimed the revision when the host drains.
    let Poll::Ready((42, delayed)) = poll(k.defer_return_cleanup(async { retire(&k) })) else {
        panic!("request did not finish");
    };
    assert_eq!(k.collect_retired(Duration::ZERO).cleaned.len(), 1);
    assert_eq!(done.load(SeqCst), 6);
    delayed();
    assert_eq!(done.load(SeqCst), 6);
    assert_eq!(k.scope_usage("app").unwrap().retirements, 0);
}

#[test]
fn last_admission_drives_async_reclamation_and_keeps_failures_observable() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Waker;
    let mut builder = KernelBuilder::new();
    let wake = Arc::new(Mutex::new(None::<Waker>));
    let steps = Arc::new(AtomicUsize::new(0));
    let signal = wake.clone();
    let steps_seen = steps.clone();
    builder
        .register(Manifest::new("entry").provides::<Entry>(0), move |ctx| {
            let progress = steps_seen.clone();
            let resume = signal.clone();
            ctx.defer_async(move |_| {
                Box::pin(async move {
                    poll_fn(|cx| match progress.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        1 => {
                            *resume.lock().unwrap() = Some(cx.waker().clone());
                            Poll::Pending
                        }
                        _ => Poll::Ready(()),
                    })
                    .await;
                    Err("one failure".into())
                })
            });
            ctx.publish::<Entry>(Box::new(()))
        })
        .unwrap();
    let k = builder.build();
    k.set_target("app", Target::from_ids(&["entry"])).unwrap();
    k.service::<Entry>("app")
        .unwrap()
        .call(|_, _| {
            k.set_target("app", Target::default()).unwrap();
            assert_eq!(steps.load(Ordering::SeqCst), 0);
        })
        .unwrap();
    assert_eq!(steps.load(Ordering::SeqCst), 2);
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 1);
    let waker = wake.lock().unwrap().take().unwrap();
    waker.wake_by_ref();
    assert_eq!(k.scope_usage("app").unwrap().retirements, 0);
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 0);
    assert_eq!(
        k.target_report("app")
            .unwrap()
            .last_reclamation_failure
            .unwrap()
            .failures[0]
            .reason,
        "one failure"
    );
    waker.wake();
    assert_eq!(steps.load(Ordering::SeqCst), 3);
}

#[test]
fn background_task_completion_releases_a_managed_generation_without_another_edit() {
    let (release, wait) = mpsc::channel();
    let wait = Arc::new(Mutex::new(wait));
    let (started, ready) = mpsc::channel();
    let (finish, done) = mpsc::channel();
    let mut builder = KernelBuilder::new();
    builder
        .register(Manifest::new("owned"), move |ctx| {
            let wait = wait.clone();
            let started = started.clone();
            let finish = finish.clone();
            ctx.defer(move |_| {
                finish.send(())?;
                Ok(())
            });
            ctx.spawn_on_activation("finish later", move |_| {
                started.send(())?;
                wait.lock().unwrap().recv_timeout(Duration::from_secs(5))?;
                Ok(())
            })?;
            Ok(())
        })
        .unwrap();
    let k = builder.build();
    k.set_target("app", Target::from_ids(&["owned"])).unwrap();
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    k.set_target("app", Target::default()).unwrap();
    assert_eq!(k.scope_usage("app").unwrap().retirements, 1);
    assert!(done.try_recv().is_err());
    release.send(()).unwrap();
    done.recv_timeout(Duration::from_secs(2)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while k.scope_usage("app").unwrap().retirements != 0 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 0);
}

#[test]
fn dependent_priority_groups_switch_only_the_first_blocked_upstream() {
    struct Missing;
    impl Service for Missing {
        const ID: ServiceId = ServiceId {
            name: "test.extra",
            major: 1,
        };
        type Api = ();
    }

    let mut builder = KernelBuilder::new();
    builder
        .register(
            Manifest::new("a")
                .provides::<Source>(0)
                .requires::<Parent>(0),
            |ctx| ctx.publish::<Source>(Box::new(1)),
        )
        .unwrap();
    builder
        .register(Manifest::new("b").provides::<Source>(0), |ctx| {
            ctx.publish::<Source>(Box::new(2))
        })
        .unwrap();
    builder
        .register(
            Manifest::new("x")
                .provides::<Parent>(0)
                .requires::<Missing>(0),
            |ctx| ctx.publish::<Parent>(Box::new(())),
        )
        .unwrap();
    builder
        .register(Manifest::new("y").provides::<Parent>(0), |ctx| {
            ctx.publish::<Parent>(Box::new(()))
        })
        .unwrap();
    let k = builder.build();
    let selection = Target::from_ids(&["a", "b", "x", "y", "m"]);
    let current = k
        .set_target(
            "app",
            selection.clone().prefer(&["a", "b"]).prefer(&["x", "y"]),
        )
        .unwrap();
    assert_eq!(current.standby, ["b", "x"]);
    assert_eq!(read_source(&k, "app"), 1);
    assert_eq!(
        k.set_target("app", selection.prefer(&["x", "y"]).prefer(&["a", "b"]))
            .unwrap()
            .revision,
        current.revision
    );
    let mut batch = ComponentBatch::new();
    batch
        .register(Manifest::new("m").provides::<Missing>(0), |ctx| {
            ctx.publish::<Missing>(Box::new(()))
        })
        .unwrap();
    k.register_components(batch).unwrap();
    assert_eq!(k.target_report("app").unwrap().standby, ["b", "y"]);
    assert_eq!(read_source(&k, "app"), 1);
}

#[test]
fn private_rollback_yields_on_async_cleanup_and_cannot_drop_the_remaining_stack() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Waker};
    for abandon in [false, true] {
        let mut builder = KernelBuilder::new();
        let phase = Arc::new(AtomicUsize::new(0));
        let seen = phase.clone();
        builder
            .register(
                Manifest::new("broken").reserves_exclusively("disk"),
                move |ctx| {
                    let last = seen.clone();
                    ctx.defer(move |_| {
                        assert_eq!(last.fetch_add(1, Ordering::SeqCst), 2);
                        Ok(())
                    });
                    let mark = seen.clone();
                    ctx.defer_async(move |_| {
                        Box::pin(async move {
                            poll_fn(|cx| match mark.fetch_add(1, Ordering::SeqCst) {
                                0 => {
                                    cx.waker().wake_by_ref();
                                    Poll::Pending
                                }
                                1 => Poll::Ready(()),
                                _ => panic!("duplicate rollback"),
                            })
                            .await;
                            Ok(())
                        })
                    });
                    Err("rollback now".into())
                },
            )
            .unwrap();
        let k = builder.build();
        let mut future = Box::pin(k.set_target_async("app", Target::from_ids(&["broken"])));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert_eq!(phase.load(Ordering::SeqCst), 1);
        assert!(k.registry("app").is_none());
        assert!(matches!(
            k.prepare("other", &["broken"]),
            Err(PrepareError::ExclusiveResourceBusy { .. })
        ));
        if !abandon {
            assert!(
                matches!(future.as_mut().poll(&mut cx),Poll::Ready(Err(ReconcileError::Prepare(PrepareError::Component {cleanup,..}))) if cleanup.is_empty())
            );
        }
        drop(future);
        assert_eq!(phase.load(Ordering::SeqCst), 3);
        assert!(k.scope_usage("app").is_none());
        assert!(k.exclusive_resource_failure("disk").is_none());
    }
}

#[test]
fn a_cleanly_failed_preferred_factory_can_fall_back_but_cannot_discard_a_good_target() {
    let k = hierarchy();
    let mut batch = ComponentBatch::new();
    for id in ["fails", "also-fails", "unclean"] {
        batch
            .register(Manifest::new(id).provides::<Source>(1), move |ctx| {
                if id == "unclean" {
                    ctx.defer(|_| Err("cannot release".into()));
                }
                Err("not ready".into())
            })
            .unwrap();
    }
    k.register_components(batch).unwrap();
    let choose = |a: &str, b: &str| Target::from_ids(&[a, b, "shared"]).prefer(&[a, b]);
    let initial = k.set_target("app", choose("fails", "backup")).unwrap();
    assert_eq!(initial.startup_failures["fails"], "not ready");
    assert_eq!(read_source(&k, "app"), 2);
    let held = k.service::<Parent>("app").unwrap();
    let revision = k.status("app").revision;
    let Err(ReconcileError::Prepare(PrepareError::Component { .. })) =
        k.set_target("app", choose("fails", "also-fails"))
    else {
        panic!("all alternatives failed")
    };
    assert!(matches!(k.set_target("app",choose("unclean","primary")),
        Err(ReconcileError::Prepare(PrepareError::Component {cleanup,..})) if cleanup.len()==1));
    assert_eq!(k.status("app").revision, revision);
    assert_eq!(
        held.call(|_, ctx| ctx.with_dependency::<Source, _>(|n, _| *n)),
        Ok(Ok(2))
    );
}

#[test]
fn a_failed_child_restart_keeps_independent_local_and_descendant_services_working() {
    let k = hierarchy();
    let mut batch = ComponentBatch::new();
    batch
        .register(
            Manifest::new("sensitive")
                .requires::<Source>(1)
                .provides::<Parent>(0),
            |ctx| {
                if ctx.with_dependency::<Source, _>(|v, _| *v)? == 2 {
                    return Err("refusing this provider".into());
                }
                ctx.publish::<Parent>(Box::new(()))
            },
        )
        .unwrap();
    k.register_components(batch).unwrap();
    k.set_target("root", Target::from_ids(&["primary"]))
        .unwrap();
    k.set_target(
        "child",
        Target::from_ids(&["sensitive", "reader", "b"]).inherit(&k.registry("root").unwrap()),
    )
    .unwrap();
    k.set_target(
        "grandchild",
        Target::from_ids(&["leaf"]).inherit(&k.registry("child").unwrap()),
    )
    .unwrap();
    let old = k.service::<Entry>("child").unwrap();
    let result = k.set_target("root", Target::from_ids(&["backup"]));
    assert!(matches!(result,Err(ReconcileError::Descendant{scope,..}) if scope=="child"));
    assert_eq!(
        k.target_report("child").unwrap().startup_failures["sensitive"],
        "refusing this provider"
    );
    assert!(k.service::<Parent>("child").is_none());
    assert!(k.service::<Entry>("grandchild").is_none());
    assert_eq!(
        old.call(|_, ctx| ctx.setting::<Policy>()),
        Ok(Ok("b".to_owned()))
    );
    assert_eq!(read_source(&k, "grandchild"), 2);
    k.set_target("root", Target::from_ids(&["primary"]))
        .unwrap();
    assert!(
        k.target_report("child")
            .unwrap()
            .startup_failures
            .is_empty()
    );
    assert!(k.service::<Entry>("grandchild").is_some());
    assert!(old.call(|_, _| ()).is_ok());
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
}

fn failover_builder() -> KernelBuilder {
    let mut builder = KernelBuilder::new();
    for (id, value) in [("primary", 1), ("backup", 2), ("older", 3)] {
        builder
            .register(Manifest::new(id).provides::<Source>(0), move |ctx| {
                ctx.publish::<Source>(Box::new(value))
            })
            .unwrap();
    }
    builder
}

fn failover_target() -> Target {
    Target::from_ids(&["primary", "backup"]).prefer(&["primary", "backup"])
}

fn expect_capacity_wait(k: &Kernel, available: &[&str]) {
    let app = k.registry("app").unwrap();
    let probe = k.begin_availability_observation(&app).unwrap();
    assert!(matches!(
        k.report_availability(probe, available),
        Err(AvailabilityError::Reconcile(_))
    ));
    assert!(k.target_report("app").unwrap().waiting_for_capacity);
    assert!(k.service::<Source>("app").is_none());
}

#[test]
fn cancelling_an_unrelated_preparation_resumes_the_stored_target_only() {
    use std::task::{Context, Waker};
    for global in [false, true] {
        let mut builder = failover_builder();
        if global {
            builder.preparation_limit(std::num::NonZeroUsize::MIN);
        } else {
            builder.scope_preparation_limit(std::num::NonZeroUsize::MIN);
        }
        builder
            .register_async(Manifest::new("pending"), |_| {
                Box::pin(std::future::pending())
            })
            .unwrap();
        let k = builder.build();
        k.set_target("app", failover_target()).unwrap();
        let scope = if global { "elsewhere" } else { "app" };
        let mut pending = Box::pin(k.set_target_async(scope, Target::from_ids(&["pending"])));
        assert!(
            pending
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        expect_capacity_wait(&k, &["backup"]);
        drop(pending);
        assert_eq!(read_source(&k, "app"), 2);
        assert!(!k.target_report("app").unwrap().waiting_for_capacity);
    }
}

#[test]
fn recovery_uses_the_latest_health_report_after_a_retirement_slot_opens() {
    let mut builder = failover_builder();
    builder.retirement_limit(std::num::NonZeroUsize::MIN);
    let k = builder.build();
    k.set_target("app", Target::from_ids(&["older"])).unwrap();
    k.service::<Source>("app")
        .unwrap()
        .call(|_, _| {
            k.set_target("app", failover_target()).unwrap();
            expect_capacity_wait(&k, &["backup", "older"]);
            expect_capacity_wait(&k, &["primary", "backup", "older"]);
            // A rejected new command must never be activated just because
            // an old call returns later.
            assert!(matches!(
                k.set_target("app", Target::from_ids(&["older"])),
                Err(ReconcileError::Commit(_))
            ));
        })
        .unwrap();
    assert_eq!(read_source(&k, "app"), 1);
    assert!(!k.target_report("app").unwrap().waiting_for_capacity);
    assert_eq!(k.scope_usage("app").unwrap().retirements, 0);
}

#[test]
fn an_instance_freed_by_another_scope_resumes_pending_failover() {
    let mut builder = failover_builder();
    builder.kernel_instance_limit(std::num::NonZeroUsize::new(2).unwrap());
    let k = builder.build();
    k.set_target("app", failover_target()).unwrap();
    k.set_target("other", Target::from_ids(&["older"])).unwrap();
    expect_capacity_wait(&k, &["backup"]);
    assert_eq!(read_source(&k, "other"), 3);
    k.set_target("other", Target::default()).unwrap();
    assert_eq!(read_source(&k, "app"), 2);
    assert!(!k.target_report("app").unwrap().waiting_for_capacity);
}

#[test]
fn abandoning_a_published_switch_hands_cleanup_to_the_managed_reaper() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Waker};

    let ready = Arc::new(AtomicBool::new(false));
    let resume = Arc::new(Mutex::new(None::<Waker>));
    let starts = Arc::new(AtomicUsize::new(0));
    let ends = Arc::new(AtomicUsize::new(0));
    let mut builder = KernelBuilder::new();
    let (go, slot, begin, end) = (ready.clone(), resume.clone(), starts.clone(), ends.clone());
    builder
        .register(
            Manifest::new("worker").reserves_exclusively("port"),
            move |ctx| {
                let (go, slot, begin, end) = (go.clone(), slot.clone(), begin.clone(), end.clone());
                ctx.defer(move |_| {
                    end.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
                ctx.defer_async(move |_| {
                    Box::pin(async move {
                        begin.fetch_add(1, Ordering::SeqCst);
                        poll_fn(|cx| {
                            if go.load(Ordering::SeqCst) {
                                Poll::Ready(())
                            } else {
                                *slot.lock().unwrap() = Some(cx.waker().clone());
                                Poll::Pending
                            }
                        })
                        .await;
                        Ok(())
                    })
                });
                Ok(())
            },
        )
        .unwrap();
    let k = builder.build();
    k.set_target("app", Target::from_ids(&["worker"])).unwrap();
    let mut first = Box::pin(k.set_target_async("app", Target::default()));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(first.as_mut().poll(&mut cx).is_pending());
    assert_eq!(k.status("app").revision, 2);
    let original = resume.lock().unwrap().take().unwrap();
    drop(first);
    // Even a second collector taking ownership and cancelling must leave
    // exactly one working callback with a live wakeup.
    let mut second = Box::pin(k.collect_retired_async());
    assert!(second.as_mut().poll(&mut cx).is_pending());
    drop(second);
    let wake = resume.lock().unwrap().take().unwrap();
    assert_eq!(k.scope_usage("app").unwrap().retirements, 1);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(ends.load(Ordering::SeqCst), 0);
    ready.store(true, Ordering::SeqCst);
    original.wake();
    wake.wake_by_ref();
    wake.wake();
    assert_eq!(k.scope_usage("app").unwrap().retirements, 0);
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 0);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(ends.load(Ordering::SeqCst), 1);
    assert!(k.prepare("other", &["worker"]).is_ok());
}

#[test]
fn inherited_handles_cannot_revive_after_scope_reuse_or_interrupted_access() {
    for change in ["reopen", "isolate", "shadow", "detach", "reparent"] {
        let k = hierarchy();
        k.set_target("root", Target::from_ids(&["primary"]))
            .unwrap();
        let root = k.registry("root").unwrap();
        let inherit = Target::default().inherit(&root);
        k.set_target("child", inherit.clone()).unwrap();
        k.set_target("sibling", inherit.clone()).unwrap();
        let nested = Target::default().inherit(&k.registry("child").unwrap());
        k.set_target("nested", nested.clone()).unwrap();
        let issuer = k.registry("child").unwrap();
        let old = k.service_at::<Source>(&issuer).unwrap().unwrap();
        let nested_old = k.service::<Source>("nested").unwrap();
        let sibling = k.service::<Source>("sibling").unwrap();
        let parent = k.service::<Source>("root").unwrap();

        // Unrelated changes preserve the same uninterrupted grants.
        k.set_target("root", Target::from_ids(&["primary", "a"]))
            .unwrap();
        k.set_target("child", Target::from_ids(&["b"]).inherit(&root))
            .unwrap();
        assert_eq!(old.call(|v, _| *v), Ok(1));
        assert_eq!(nested_old.call(|v, _| *v), Ok(1));

        match change {
            "reopen" => {
                k.close_scope("child");
                assert_eq!(k.collect_retired(Duration::ZERO).closed_scopes.len(), 2);
                k.set_target("child", inherit.clone()).unwrap();
                k.set_target(
                    "nested",
                    Target::default().inherit(&k.registry("child").unwrap()),
                )
                .unwrap();
            }
            "isolate" => {
                k.set_target("child", inherit.clone().isolate::<Source>(None))
                    .unwrap();
            }
            "shadow" => {
                k.set_target("child", Target::from_ids(&["custom"]).inherit(&root))
                    .unwrap();
                assert_eq!(read_source(&k, "nested"), 3);
            }
            "detach" => {
                k.set_target("child", Target::default()).unwrap();
            }
            "reparent" => {
                k.set_target(
                    "child",
                    Target::default().inherit(&k.registry("sibling").unwrap()),
                )
                .unwrap();
                assert_eq!(read_source(&k, "nested"), 1);
            }
            _ => unreachable!(),
        }
        assert_eq!(old.call(|v, _| *v), Err(CallError::Retired), "{change}");
        assert_eq!(
            nested_old.call(|v, _| *v),
            Err(CallError::Retired),
            "{change}"
        );
        k.set_target("child", inherit).unwrap();
        assert_eq!(read_source(&k, "child"), 1);
        assert_eq!(read_source(&k, "nested"), 1);
        assert_eq!(parent.call(|v, _| *v), Ok(1));
        assert_eq!(sibling.call(|v, _| *v), Ok(1));
        assert_eq!(old.call(|v, _| *v), Err(CallError::Retired), "{change}");
        assert_eq!(
            nested_old.call(|v, _| *v),
            Err(CallError::Retired),
            "{change}"
        );
    }
}

// Public-API replay of the four-epoch ComposedLifecycle model. Each of three
// edits chooses no provider, p or q, and whether the child inherits the address.
// Keep a real admission across every edit. Inspect both old and current views.
#[test]
fn all_composed_histories_preserve_grants_views_and_cleanup_ownership() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let observe = |ctx: &kernel::CallContext<'_>, id: &'static str| {
        assert_eq!(ctx.setting::<Policy>().unwrap(), format!("c,{id}"));
        let log = Mutex::new(Vec::new());
        ctx.emit::<Notice>(&log).unwrap();
        assert_eq!(log.into_inner().unwrap(), ["c", id]);
    };
    for path in 0..216 {
        let mut builder = KernelBuilder::new();
        register_settings(&mut builder);
        let starts = Arc::new(AtomicUsize::new(0));
        let cleaned = Arc::new(Mutex::new(Vec::new()));
        for id in ["p", "q"] {
            let starts = starts.clone();
            let cleaned = cleaned.clone();
            builder
                .register(
                    Manifest::new(id)
                        .provides::<Source>(0)
                        .contributes::<Policy>()
                        .reads::<Policy>()
                        .emits::<Notice>()
                        .observes::<Notice>(),
                    move |ctx| {
                        let instance = starts.fetch_add(1, Ordering::SeqCst) + 1;
                        for slot in [1, 2] {
                            let log = cleaned.clone();
                            ctx.defer(move |_| {
                                log.lock().unwrap().push((instance, slot));
                                Ok(())
                            });
                        }
                        ctx.contribute::<Policy>(id.into())?;
                        ctx.on::<Notice>(move |log| {
                            log.lock().unwrap().push(id);
                            Ok(())
                        })?;
                        ctx.publish::<Source>(Box::new(instance))
                    },
                )
                .unwrap();
        }
        builder
            .register(
                Manifest::new("consumer")
                    .requires::<Source>(0)
                    .provides::<Entry>(0),
                |ctx| ctx.publish::<Entry>(Box::new(())),
            )
            .unwrap();
        let k = builder.build();
        k.set_target("root", Target::from_ids(&["p", "c"])).unwrap();
        let child = Target::from_ids(&["consumer"]).inherit(&k.registry("root").unwrap());
        k.set_target("child", child.clone()).unwrap();
        let issued = k.service::<Source>("child").unwrap();
        let held = k.service::<Entry>("child").unwrap();
        let mut current = "p";
        let mut serial = 1;
        let mut continuous = true;
        held.call(|_, old| {
            let mut digits = path;
            for _ in 0..3 {
                let next = ["", "p", "q"][digits % 3];
                let cut = digits % 6 >= 3;
                digits /= 6;
                if next != current && !next.is_empty() {
                    serial += 1;
                }
                current = next;
                continuous &= !cut && current == "p";
                let ids: &[_] = if next.is_empty() {
                    &["c"]
                } else {
                    &["c", next]
                };
                k.set_target("root", Target::from_ids(ids)).unwrap();
                let target = if cut {
                    child.clone().isolate::<Source>(None)
                } else {
                    child.clone()
                };
                k.set_target("child", target).unwrap();

                let expected = !cut && !current.is_empty();
                assert_eq!(
                    k.service::<Entry>("child").is_some(),
                    expected,
                    "path {path}"
                );
                assert_eq!(k.service::<Source>("child").is_some(), expected);
                assert_eq!(
                    issued.call(|v, _| *v),
                    if continuous {
                        Ok(1)
                    } else {
                        Err(CallError::Retired)
                    }
                );
                assert_eq!(starts.load(Ordering::SeqCst), serial);
                if expected {
                    let active = k.service::<Source>("child").unwrap();
                    active
                        .call(|v, ctx| {
                            assert_eq!(*v, serial);
                            observe(&ctx, current);
                        })
                        .unwrap();
                }
                old.with_dependency::<Source, _>(|v, ctx| {
                    assert_eq!(*v, 1);
                    observe(&ctx, "p");
                })
                .unwrap();
                assert!(cleaned.lock().unwrap().iter().all(|&(i, _)| i != 1));
            }
        })
        .unwrap();
        assert_eq!(
            k.scope_usage("child").unwrap().retirements,
            0,
            "child path {path}"
        );
        assert_eq!(
            k.scope_usage("root").unwrap().retirements,
            0,
            "root path {path}"
        );
        k.set_target("root", Target::from_ids(&["c"])).unwrap();
        let history = cleaned.lock().unwrap();
        assert_eq!(history.len(), serial * 2, "path {path}");
        for i in 1..=serial {
            let slots: Vec<_> = history.iter().filter(|e| e.0 == i).map(|e| e.1).collect();
            assert_eq!(slots, [2, 1]);
        }
        assert_eq!(k.status("root").components, ["c"]);
        assert_eq!(k.scope_usage("root").unwrap().component_instances, 1);
        assert_eq!(k.scope_usage("child").unwrap().component_instances, 0);
    }
}

#[test]
fn cancelling_the_waiter_preserves_only_work_due_to_an_already_published_change() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Waker};
    let queue = Arc::new(Mutex::new(Vec::new()));
    let dispatch = queue.clone();
    let mut builder = failover_builder();
    builder.async_task_executor(move |job| dispatch.lock().unwrap().push(job));
    let starts = Arc::new(AtomicUsize::new(0));
    let started = starts.clone();
    builder
        .register_async(
            Manifest::new("dependent")
                .requires::<Source>(0)
                .provides::<Entry>(0),
            move |ctx| {
                let serial = started.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if serial != 0 {
                        let mut pause = true;
                        poll_fn(|cx| {
                            if std::mem::take(&mut pause) {
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            } else {
                                Poll::Ready(())
                            }
                        })
                        .await;
                    }
                    ctx.publish::<Entry>(Box::new(()))
                })
            },
        )
        .unwrap();
    builder
        .register_async(Manifest::new("private"), |_| {
            Box::pin(std::future::pending())
        })
        .unwrap();
    let k = builder.build();
    k.set_target("root", Target::from_ids(&["primary"]))
        .unwrap();
    let base = k.registry("root").unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let mut child =
        Box::pin(k.set_target_async("child", Target::from_ids(&["dependent"]).inherit(&base)));
    assert!(matches!(child.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    k.set_target("sibling", Target::default().inherit(&base))
        .unwrap();
    let mut private = Box::pin(k.set_target_async("root", Target::from_ids(&["private"])));
    assert!(private.as_mut().poll(&mut cx).is_pending());
    drop(private);
    assert!(queue.lock().unwrap().is_empty());
    assert_eq!(read_source(&k, "child"), 1);
    let mut switch = Box::pin(k.set_target_async("root", Target::from_ids(&["backup"])));
    assert!(switch.as_mut().poll(&mut cx).is_pending());
    assert_eq!(read_source(&k, "root"), 2);
    assert!(k.service::<Entry>("child").is_none());
    assert!(k.target_report("child").unwrap().stale_parent);
    drop(switch);
    let mut job = queue
        .lock()
        .unwrap()
        .pop()
        .expect("committed tree continuation");
    assert!(job.as_mut().poll(&mut cx).is_ready());
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert!(queue.lock().unwrap().is_empty());
    assert_eq!(read_source(&k, "child"), 2);
    assert_eq!(read_source(&k, "sibling"), 2);
    assert!(k.service::<Entry>("child").is_some());
    assert!(!k.target_report("child").unwrap().stale_parent);
    for name in ["root", "child", "sibling"] {
        let usage = k.scope_usage(name).unwrap();
        assert_eq!(usage.retirements, 0);
        assert_eq!(usage.preparations, 0);
    }
}
