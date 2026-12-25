use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use kernel::{
    CallError, ComponentEvents, EmitError, Kernel, KernelBuilder, ListenerDisposer, Manifest,
    MessageError, Service, ServiceId, Topic, TopicId,
};

struct Signal;
impl Topic for Signal {
    const ID: TopicId = TopicId {
        name: "test.inline",
        major: 1,
    };
    type Payload = u8;
}

struct Sender;
impl Service for Sender {
    const ID: ServiceId = ServiceId {
        name: "test.inline-sender",
        major: 1,
    };
    type Api = ComponentEvents;
}

fn builder() -> KernelBuilder {
    let mut builder = KernelBuilder::new();
    builder
        .register(
            Manifest::new("sender")
                .emits::<Signal>()
                .provides::<Sender>(0),
            |ctx| ctx.publish::<Sender>(Box::new(ctx.events())),
        )
        .unwrap();
    builder
}

#[test]
fn cached_routes_distinguish_versions_and_keep_the_admitted_snapshot() {
    struct Next;
    impl Topic for Next {
        const ID: TopicId = TopicId {
            name: "test.inline",
            major: 2,
        };
        type Payload = u8;
    }
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("src")
            .provides::<Sender>(0)
            .emits::<Signal>()
            .emits::<Next>(),
        |ctx| ctx.publish::<Sender>(Box::new(ctx.events())),
    )
    .unwrap();
    let marks = Arc::new(Mutex::new(vec![]));
    for (name, label) in [("before", 10), ("after", 20)] {
        let marks = marks.clone();
        b.register(
            Manifest::new(name).observes::<Signal>().observes::<Next>(),
            move |ctx| {
                let a = marks.clone();
                let b = marks.clone();
                ctx.on::<Signal>(move |v| {
                    a.lock().unwrap().push(label + *v);
                    Ok(())
                })?;
                ctx.on::<Next>(move |v| {
                    b.lock().unwrap().push(label + 100 + *v);
                    Ok(())
                })?;
                Ok(())
            },
        )
        .unwrap();
    }
    let k = b.build();
    assemble(&k, "app", &["src", "before"]);
    let source = k.service::<Sender>("app").unwrap();
    source
        .call(|_, ctx| {
            ctx.emit::<Signal>(&1).unwrap();
            ctx.emit::<Next>(&2).unwrap();
            assemble(&k, "app", &["src", "after"]);
            source
                .call(|_, new| {
                    new.emit::<Signal>(&3).unwrap();
                    new.emit::<Next>(&4).unwrap();
                })
                .unwrap();
            ctx.emit::<Signal>(&5).unwrap();
        })
        .unwrap();
    assert_eq!(*marks.lock().unwrap(), [11, 112, 23, 124, 15]);
}

#[cfg(feature = "ctx")]
#[test]
fn cached_fiber_routes_change_only_for_new_calls_after_transactional_disposal() {
    let mut b = builder();
    let seen = Arc::new(Mutex::new(vec![]));
    let state = seen.clone();
    let branch = Arc::new(Mutex::new(None));
    let save = branch.clone();
    b.register(
        Manifest::new("receiver")
            .with_dynamic_lookups()
            .uses_optional::<Sender>(0)
            .observes::<Signal>(),
        move |ctx| {
            let state = state.clone();
            *save.lock().unwrap() = Some(ctx.inject::<Sender>(move |branch| {
                let state = state.clone();
                branch.on::<Signal>(move |v| {
                    state.lock().unwrap().push(*v);
                    Ok(())
                })?;
                Ok(())
            })?);
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", kernel::Target::from_ids(&["sender", "receiver"]))
        .unwrap();
    k.service::<Sender>("app")
        .unwrap()
        .call(|_, ctx| {
            ctx.emit::<Signal>(&1).unwrap();
            let fiber = branch.lock().unwrap().take().unwrap();
            let effects = fiber.get_effects();
            assert_eq!(effects.len(), 1);
            assert_eq!(effects[0].label, r#"ctx.on("test.inline")"#);
            assert!(fiber.dispose().unwrap());
            // The handle follows the current assembly even while this call
            // keeps the withdrawn mount alive and can still deliver to it.
            assert!(fiber.get_effects().is_empty());
            events(&k, "app").emit::<Signal>(&3).unwrap();
            ctx.emit::<Signal>(&2).unwrap();
            assert!(fiber.get_effects().is_empty());
        })
        .unwrap();
    events(&k, "app").emit::<Signal>(&4).unwrap();
    assert_eq!(*seen.lock().unwrap(), [1, 2]);
}

fn events(kernel: &Kernel, scope: &str) -> ComponentEvents {
    kernel
        .service::<Sender>(scope)
        .unwrap()
        .call(|events, _| events.clone())
        .unwrap()
}

fn assemble(kernel: &Kernel, scope: &str, components: &[&'static str]) {
    kernel
        .commit(kernel.prepare(scope, components).unwrap())
        .unwrap();
}

#[test]
fn registration_is_private_until_commit_and_bound_to_the_instance() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let saved = Arc::new(Mutex::new(None::<(ComponentEvents, ListenerDisposer)>));
    let mut builder = builder();
    let listener_trace = trace.clone();
    let prepared = saved.clone();
    builder
        .register(
            Manifest::new("listen")
                .observes::<Signal>()
                .emits::<Signal>(),
            move |ctx| {
                let trace = listener_trace.clone();
                let token = ctx.on::<Signal>(move |value| {
                    trace.lock().unwrap().push(*value);
                    Ok(())
                })?;
                *prepared.lock().unwrap() = Some((ctx.events(), token));
                Ok(())
            },
        )
        .unwrap();
    builder
        .register(Manifest::new("fail").observes::<Signal>(), |ctx| {
            ctx.on::<Signal>(|_| panic!("a failed candidate listener was visible"))?;
            Err("startup did not complete".into())
        })
        .unwrap();
    let kernel = builder.build();
    assemble(&kernel, "main", &["sender"]);
    assemble(&kernel, "other", &["sender"]);
    let sender = events(&kernel, "main");
    let other = events(&kernel, "other");

    assert!(kernel.prepare("main", &["sender", "fail"]).is_err());
    let pending = kernel.prepare("main", &["sender", "listen"]).unwrap();
    let (candidate, token) = saved.lock().unwrap().take().unwrap();
    assert_eq!(
        candidate.emit::<Signal>(&0),
        Err(EmitError::Access(MessageError::Inactive("listen")))
    );
    sender.emit::<Signal>(&1).unwrap();
    assert!(trace.lock().unwrap().is_empty());
    kernel.commit(pending).unwrap();
    assemble(&kernel, "main", &["sender", "listen"]);
    assert!(saved.lock().unwrap().is_none()); // The retained owner was not started twice.
    other.emit::<Signal>(&2).unwrap();
    sender.emit::<Signal>(&3).unwrap();
    assemble(&kernel, "main", &["sender"]);
    sender.emit::<Signal>(&4).unwrap();
    assert_eq!(*trace.lock().unwrap(), [3]);

    assert_eq!(
        kernel
            .collect_scope_retired("main", Duration::ZERO)
            .unwrap()
            .pending,
        0
    );
    assemble(&kernel, "main", &["sender", "listen"]);
    assert!(!token.dispose()); // Cannot unregister the new owner under the same id.
    sender.emit::<Signal>(&5).unwrap();
    assert_eq!(*trace.lock().unwrap(), [3, 5]);
}

#[test]
fn callbacks_are_ordered_disposable_and_fail_fast() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let later = Arc::new(Mutex::new(None::<ListenerDisposer>));
    let mut builder = builder();
    let log = trace.clone();
    builder
        .register(Manifest::new("listen").observes::<Signal>(), move |ctx| {
            let first = log.clone();
            let token = later.clone();
            ctx.on::<Signal>(move |value| {
                first.lock().unwrap().push(1);
                match value {
                    1 => return Err("rejected".into()),
                    2 => panic!("listener panic"),
                    3 => {
                        token.lock().unwrap().as_ref().unwrap().dispose();
                    }
                    _ => {}
                }
                Ok(())
            })?;
            let second = log.clone();
            *later.lock().unwrap() = Some(ctx.on::<Signal>(move |_| {
                second.lock().unwrap().push(2);
                Ok(())
            })?);
            let third = log.clone();
            ctx.on::<Signal>(move |_| {
                third.lock().unwrap().push(3);
                Ok(())
            })?;
            Ok(())
        })
        .unwrap();
    let kernel = builder.build();
    assemble(&kernel, "main", &["sender", "listen"]);
    let sender = events(&kernel, "main");
    for (value, reason) in [(1, "rejected"), (2, "component panicked: listener panic")] {
        assert_eq!(
            sender.emit::<Signal>(&value),
            Err(EmitError::Listener {
                component: "listen",
                topic: Signal::ID,
                reason: reason.into()
            })
        );
    }
    sender.emit::<Signal>(&0).unwrap();
    sender.emit::<Signal>(&3).unwrap();
    assert_eq!(*trace.lock().unwrap(), [1, 1, 1, 2, 3, 1, 3]);
}

#[test]
fn callbacks_can_reenter_and_inherit_service_call_quota_only_from_call_context() {
    let log = Arc::new(Mutex::new(Vec::new()));
    for limited in [false, true] {
        let mut builder = builder();
        if limited {
            builder.scope_call_limit(NonZeroUsize::MIN);
        }
        let trace = log.clone();
        builder
            .register(
                Manifest::new("listen")
                    .observes::<Signal>()
                    .emits::<Signal>(),
                move |ctx| {
                    let bus = ctx.events();
                    let trace = trace.clone();
                    ctx.on::<Signal>(move |value| {
                        trace.lock().unwrap().push(*value);
                        if *value == 1 {
                            let nested = bus.emit::<Signal>(&2);
                            if limited {
                                assert_eq!(
                                    nested,
                                    Err(EmitError::Admission(CallError::ScopeCallLimit(1)))
                                );
                            } else {
                                nested?;
                            }
                            trace.lock().unwrap().push(3);
                        }
                        Ok(())
                    })?;
                    Ok(())
                },
            )
            .unwrap();
        let kernel = builder.build();
        assemble(&kernel, "main", &["sender", "listen"]);
        kernel
            .service::<Sender>("main")
            .unwrap()
            .call(|_, ctx| ctx.emit::<Signal>(&1))
            .unwrap()
            .unwrap();
    }
    assert_eq!(*log.lock().unwrap(), [1, 2, 3, 1, 3]);
}

#[test]
fn recursion_has_a_limit_and_does_not_poison_the_next_emit() {
    let halted = Arc::new(Mutex::new(None));
    let mut builder = builder();
    let result = halted.clone();
    builder
        .register(
            Manifest::new("loopback")
                .observes::<Signal>()
                .emits::<Signal>(),
            move |ctx| {
                let bus = ctx.events();
                let result = result.clone();
                ctx.on::<Signal>(move |value| {
                    if *value == 1
                        && let Err(error) = bus.emit::<Signal>(value)
                    {
                        *result.lock().unwrap() = Some(error);
                    }
                    Ok(())
                })?;
                Ok(())
            },
        )
        .unwrap();
    let kernel = builder.build();
    assemble(&kernel, "main", &["sender", "loopback"]);
    let bus = events(&kernel, "main");
    bus.emit::<Signal>(&1).unwrap();
    assert!(matches!(
        halted.lock().unwrap().take(),
        Some(EmitError::DepthLimit(_))
    ));
    bus.emit::<Signal>(&0).unwrap();
    assert_eq!(kernel.scope_usage("main").unwrap().in_flight_calls, 0);
}

#[test]
fn emission_keeps_the_access_error_after_withdrawal_and_replacement() {
    let kernel = builder().build();
    assemble(&kernel, "main", &["sender"]);
    let old = events(&kernel, "main");
    old.emit::<Signal>(&0).unwrap();
    let view = kernel.registry("main").unwrap();
    let ticket = kernel.begin_availability_observation(&view).unwrap();
    kernel.report_availability(ticket, &[]).unwrap();
    assert!(matches!(
        old.emit::<Signal>(&1),
        Err(EmitError::Access(MessageError::Withdrawn("sender")))
    ));
    let view = kernel.registry("main").unwrap();
    let restored = kernel.begin_availability_observation(&view).unwrap();
    kernel.report_availability(restored, &["sender"]).unwrap();
    assemble(&kernel, "main", &["sender"]);
    assert!(matches!(
        old.emit::<Signal>(&2),
        Err(EmitError::Access(MessageError::Inactive("sender")))
    ));
    events(&kernel, "main").emit::<Signal>(&3).unwrap();
}

#[test]
fn admitted_dispatch_drains_and_skips_a_later_withdrawn_listener() {
    let (entered, ready) = mpsc::channel();
    let (release, unblock) = mpsc::channel();
    let unblock = Arc::new(Mutex::new(unblock));
    let cleaned = Arc::new(Mutex::new(false));
    let mut builder = builder();
    let done = cleaned.clone();
    builder
        .register(Manifest::new("blocker").observes::<Signal>(), move |ctx| {
            let done = done.clone();
            ctx.defer(move |_| {
                *done.lock().unwrap() = true;
                Ok(())
            });
            let entered = entered.clone();
            let unblock = unblock.clone();
            ctx.on::<Signal>(move |_| {
                entered.send(())?;
                unblock
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))?;
                Ok(())
            })?;
            Ok(())
        })
        .unwrap();
    builder
        .register(Manifest::new("tail").observes::<Signal>(), |ctx| {
            ctx.on::<Signal>(|_| panic!("a later withdrawn listener must not be entered"))?;
            Ok(())
        })
        .unwrap();
    let kernel = builder.build();
    assemble(&kernel, "main", &["sender", "blocker", "tail"]);
    let bus = events(&kernel, "main");
    let dispatch = thread::spawn(move || bus.emit::<Signal>(&0));
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let snapshot = kernel.registry("main").unwrap();
    let ticket = kernel.begin_availability_observation(&snapshot).unwrap();
    kernel
        .report_availability(ticket, &["sender", "blocker"])
        .unwrap();
    assemble(&kernel, "main", &["sender"]);
    let retirement = kernel
        .collect_scope_retired("main", Duration::ZERO)
        .unwrap();
    assert_eq!(retirement.pending, 1);
    assert_eq!(retirement.pending_retirements[0].active_calls, 1);
    assert!(!*cleaned.lock().unwrap());
    release.send(()).unwrap();
    dispatch.join().unwrap().unwrap();
    assert_eq!(
        kernel
            .collect_scope_retired("main", Duration::ZERO)
            .unwrap()
            .pending,
        0
    );
    assert!(*cleaned.lock().unwrap());
}

#[test]
fn a_once_listener_is_removed_before_it_can_reenter() {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = hits.clone();
    let mut builder = builder();
    builder
        .register(
            Manifest::new("once").observes::<Signal>().emits::<Signal>(),
            move |ctx| {
                let events = ctx.events();
                let count = count.clone();
                ctx.once::<Signal>(move |_| {
                    count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    events.emit::<Signal>(&1)?;
                    Ok(())
                })?;
                Ok(())
            },
        )
        .unwrap();
    let kernel = builder.build();
    assemble(&kernel, "main", &["sender", "once"]);
    let sender = events(&kernel, "main");
    sender.emit::<Signal>(&0).unwrap();
    sender.emit::<Signal>(&2).unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[cfg(all(feature = "ctx", feature = "scheduling"))]
#[test]
fn listener_effects_use_the_event_name_and_disappear_on_disposal() {
    struct Escape;
    impl Topic for Escape {
        const ID: TopicId = TopicId {
            name: "日志/\"a\"\\b\n\0",
            major: 1,
        };
        type Payload = ();
    }
    let mut b = builder();
    b.register(Manifest::new("sink").observes::<Escape>(), |ctx| {
        let token = ctx.on::<Escape>(|_| Ok(()))?;
        let effects = ctx.get_effects();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].label, r#"ctx.on("日志/\"a\"\\b\n\u0000")"#);
        assert!(token.dispose());
        assert!(ctx.get_effects().is_empty());
        Ok(())
    })
    .unwrap();
    assemble(&b.build(), "app", &["sink"]);
}

#[cfg(all(feature = "ctx", feature = "scheduling"))]
#[test]
fn disposing_in_a_filter_releases_the_capture_even_with_a_saved_callback() {
    let mut b = builder();
    let (registered, handles) = mpsc::channel();
    b.register(Manifest::new("sink").observes::<Signal>(), move |ctx| {
        let capture = Arc::new(());
        let weak = Arc::downgrade(&capture);
        let token = ctx.on::<Signal>(move |_| {
            let _ = &capture;
            panic!("disposed listener ran")
        })?;
        registered.send((token, weak))?;
        Ok(())
    })
    .unwrap();
    let k = b.build();
    assemble(&k, "app", &["sender", "sink"]);
    let (token, capture) = handles.recv().unwrap();
    k.service::<Sender>("app")
        .unwrap()
        .call(|_, ctx| {
            let saved = ctx.dispatch::<Signal>().unwrap().next().unwrap();
            assert!(capture.upgrade().is_some());
            let filtered = ctx.filter(move |_| {
                assert!(token.dispose());
                true
            });
            assert_eq!(filtered.dispatch::<Signal>().unwrap().count(), 0);
            assert!(capture.upgrade().is_none());
            saved.invoke_notification(&0).unwrap();
        })
        .unwrap();
}

#[cfg(all(feature = "ctx", feature = "scheduling"))]
#[test]
fn a_claimed_once_is_missing_from_fresh_snapshots_even_while_running() {
    let mut b = builder();
    let (entered, started) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let wait = Arc::new(Mutex::new(wait));
    b.register(Manifest::new("once").observes::<Signal>(), move |ctx| {
        let (entered, wait) = (entered.clone(), wait.clone());
        ctx.once::<Signal>(move |_| {
            entered.send(())?;
            wait.lock().unwrap().recv_timeout(Duration::from_secs(5))?;
            Ok(())
        })?;
        Ok(())
    })
    .unwrap();
    let k = b.build();
    assemble(&k, "app", &["sender", "once"]);
    let bus = events(&k, "app");
    k.service::<Sender>("app")
        .unwrap()
        .call(|_, ctx| {
            let saved = ctx.dispatch::<Signal>().unwrap().next().unwrap();
            let running = thread::spawn(move || bus.emit::<Signal>(&1));
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            let count = ctx.dispatch::<Signal>().unwrap().count();
            let filtered = ctx
                .filter(|_| panic!("filtered a spent listener"))
                .emit::<Signal>(&2);
            let replay = saved.invoke_notification(&3);
            resume.send(()).unwrap();
            running.join().unwrap().unwrap();
            assert_eq!(count, 0);
            filtered.unwrap();
            replay.unwrap();
        })
        .unwrap();
}

#[test]
fn prepended_once_listener_runs_first_and_ordinary_listeners_keep_their_order() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let mut builder = builder();
    for (component, names) in [
        ("first", ["ordinary-1", "prepend-1"]),
        ("second", ["ordinary-2", "prepend-2"]),
    ] {
        let log = trace.clone();
        builder
            .register(Manifest::new(component).observes::<Signal>(), move |ctx| {
                let ordinary = log.clone();
                ctx.on::<Signal>(move |_| {
                    ordinary.lock().unwrap().push(names[0]);
                    Ok(())
                })?;
                let prepended = log.clone();
                ctx.on_with_options::<Signal>(
                    kernel::ListenerOptions {
                        once: true,
                        prepend: true,
                    },
                    move |_| {
                        prepended.lock().unwrap().push(names[1]);
                        Ok(())
                    },
                )?;
                Ok(())
            })
            .unwrap();
    }
    let kernel = builder.build();
    assemble(&kernel, "main", &["sender", "first"]);
    assemble(&kernel, "main", &["sender", "first", "second"]);
    let sender = events(&kernel, "main");
    sender.emit::<Signal>(&0).unwrap();
    sender.emit::<Signal>(&1).unwrap();
    assert_eq!(
        *trace.lock().unwrap(),
        [
            "prepend-2",
            "prepend-1",
            "ordinary-1",
            "ordinary-2",
            "ordinary-1",
            "ordinary-2"
        ]
    );
}
