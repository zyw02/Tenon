//! Public runtime counterexamples for the SDK's ctx feature. No proc macro
//! or executor is required to exercise the kernel boundary.
#![cfg(feature = "ctx")]
use kernel::{FiberState, KernelBuilder, Manifest, Service, ServiceId, Target};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

struct Value;
impl Service for Value {
    type Api = u32;
    const ID: ServiceId = ServiceId {
        name: "store",
        major: 1,
    };
}
impl kernel::ClientService for Value {
    type Client<'a> = kernel::ServiceProxy<'a, Self>;
    fn client(proxy: kernel::ServiceProxy<'_, Self>) -> Self::Client<'_> {
        proxy
    }
}

#[test]
fn named_isolation_shadows_only_the_selected_contract_and_reactivates_local_injection() {
    use kernel::{Import, ScopeLabel, ServiceKey};
    let key = ServiceKey::named(Value::ID, "a");
    let scope = [(key, ScopeLabel::new())];
    let mut builder = KernelBuilder::new();
    builder
        .register(
            Manifest::new("outer")
                .provide_named::<Value>("a", 0)
                .provide_named::<Value>("b", 0),
            |ctx| {
                ctx.provide_named::<Value>("a", Box::new(1))?;
                ctx.provide_named::<Value>("b", Box::new(2))
            },
        )
        .unwrap();
    let starts = Arc::new(Mutex::new(0));
    let active = starts.clone();
    builder
        .register(
            Manifest::new("owner")
                .with_dynamic_lookups()
                .provide::<Value>(0)
                .uses_optional_named::<Value>("a", 0)
                .uses_optional_named::<Value>("b", 0),
            move |ctx| {
                ctx.provide::<Value>(Box::new(5))?;
                let mut child = ctx.isolate_keys(&scope);
                child.provide_named::<Value>("a", Box::new(9))?;
                let count = active.clone();
                child.inject_imports(
                    vec![
                        Import::named::<Value>("a", 0),
                        Import::named::<Value>("b", 0),
                    ],
                    move |child| {
                        assert_eq!(
                            child.get_named::<Value>("a")?.unwrap().invoke(|v, _| *v)?,
                            9
                        );
                        assert_eq!(
                            child.get_named::<Value>("b")?.unwrap().invoke(|v, _| *v)?,
                            2
                        );
                        *count.lock().unwrap() += 1;
                        Ok(())
                    },
                )?;
                Ok(())
            },
        )
        .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("s", Target::from_ids(&["owner"]))
        .unwrap();
    assert_eq!(*starts.lock().unwrap(), 0);
    let original = kernel.service::<Value>("s").unwrap();
    for n in 1..=2 {
        kernel
            .set_target("s", Target::from_ids(&["owner", "outer"]))
            .unwrap();
        assert_eq!(*starts.lock().unwrap(), n);
        original
            .call(|_, ctx| {
                let private = ctx.isolate_keys(&scope);
                let read = |c: &kernel::CallContext<'_>, name| {
                    c.get_named::<Value>(name)
                        .unwrap()
                        .unwrap()
                        .invoke(|v, _| *v)
                        .unwrap()
                };
                assert_eq!((read(&private, "a"), read(&private, "b")), (9, 2));
                assert_eq!(read(&ctx, "a"), 1);
                assert!(
                    private
                        .isolate_keys(&[(key, ScopeLabel::new())])
                        .get_named::<Value>("a")
                        .unwrap()
                        .is_none()
                );
            })
            .unwrap();
        kernel
            .set_target("s", Target::from_ids(&["owner"]))
            .unwrap();
    }
}

#[test]
fn scoped_discovery_excludes_other_scopes_self_and_group_members() {
    use kernel::{ComponentSelection, ScopeLabel, ServiceKey};
    let shadow = [(ServiceKey::named(Value::ID, "same"), ScopeLabel::new())];
    let mut builder = KernelBuilder::new();
    for name in ["same", "same#peer", "other", "member"] {
        builder
            .register(
                Manifest::new(name).provide_named::<Value>(name, 0),
                move |ctx| ctx.provide_named::<Value>(name, Box::new(1)),
            )
            .unwrap();
    }
    let reader = Manifest::new("reader")
        .with_dynamic_lookups()
        .allow_scoped_service_discovery::<Value>()
        .uses_group::<Value>("group", 0)
        .provide_named::<Value>("self", 0);
    builder
        .register(reader, move |ctx| {
            ctx.isolate_keys(&shadow)
                .provide_named::<Value>("same", Box::new(9))?;
            ctx.provide_named::<Value>("self", Box::new(0))
        })
        .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("remote", Target::from_ids(&["other"]))
        .unwrap();
    kernel
        .set_target(
            "local",
            Target::new(&[
                ComponentSelection::new("reader").bind_group::<Value>("group", &[Some("member")]),
                ComponentSelection::new("member"),
                ComponentSelection::new("same"),
                ComponentSelection::new("same#peer"),
            ]),
        )
        .unwrap();
    kernel
        .service_named::<Value>("local", "self")
        .unwrap()
        .call(|_, ctx| {
            // Only the incremental adapter encodes families with '#'.
            assert_eq!(
                ctx.discovered_names::<Value>().unwrap(),
                ["same", "same#peer"]
            );
            let local = ctx.isolate_keys(&shadow);
            assert_eq!(local.discovered_names::<Value>().unwrap(), ["same#peer"]);
            assert!(local.get_discovered::<Value>("same").unwrap().is_none());
            let private = local.get_named::<Value>("same").unwrap().unwrap();
            assert_eq!(private.invoke(|v, _| *v).unwrap(), 9);
            let public = ctx.get_discovered::<Value>("same").unwrap().unwrap();
            assert_eq!(public.invoke(|v, _| *v).unwrap(), 1);
            assert!(ctx.get_discovered::<Value>("same#peer").unwrap().is_some());
            let peer =
                ctx.isolate_keys(&[(ServiceKey::named(Value::ID, "same#peer"), ScopeLabel::new())]);
            assert_eq!(peer.discovered_names::<Value>().unwrap(), ["same"]);
            assert!(peer.get_discovered::<Value>("same").unwrap().is_some());
            assert!(peer.get_named::<Value>("same").unwrap().is_some());
            for hidden in ["self", "other", "member", "group"] {
                assert!(ctx.get_discovered::<Value>(hidden).unwrap().is_none());
            }
            let isolated =
                ctx.isolate_keys(&[(ServiceKey::named(Value::ID, "group"), ScopeLabel::new())]);
            assert!(isolated.get_group::<Value>("group").unwrap().is_empty());
            assert!(isolated.group_member::<Value>("group", 0).is_err());
            assert!(isolated.get_group::<Value>("unknown").is_err());
            assert!(
                isolated
                    .get_discovered::<Value>("member")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(local.get_group::<Value>("group").unwrap().len(), 1);
            assert_eq!(ctx.group_size::<Value>("group").unwrap(), 1);
        })
        .unwrap();
}

#[test]
fn scoped_discovery_inherits_only_visible_parent_bindings() {
    let mut builder = KernelBuilder::new();
    for (name, value) in [("inherited", 1), ("blocked", 2), ("local", 3), ("other", 4)] {
        builder
            .register(
                Manifest::new(name).provide_named::<Value>(name, 0),
                move |ctx| ctx.provide_named::<Value>(name, Box::new(value)),
            )
            .unwrap();
    }
    builder
        .register(
            Manifest::new("reader")
                .with_dynamic_lookups()
                .allow_scoped_service_discovery::<Value>()
                .provide_named::<Value>("self", 0),
            |ctx| ctx.provide_named::<Value>("self", Box::new(0)),
        )
        .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("root", Target::from_ids(&["inherited", "blocked"]))
        .unwrap();
    kernel
        .set_target("sibling", Target::from_ids(&["other"]))
        .unwrap();
    kernel
        .set_target(
            "child",
            Target::from_ids(&["reader", "local"])
                .inherit(&kernel.registry("root").unwrap())
                .isolate::<Value>(Some("blocked")),
        )
        .unwrap();
    let check = |visible: &[&str]| {
        kernel
            .service_named::<Value>("child", "self")
            .unwrap()
            .call(|_, ctx| {
                assert_eq!(ctx.discovered_names::<Value>().unwrap(), visible);
                for name in ["inherited", "blocked", "other", "local"] {
                    let expected = visible.contains(&name);
                    assert_eq!(
                        ctx.get_discovered::<Value>(name).unwrap().is_some(),
                        expected
                    );
                    if expected {
                        assert!(ctx.get_named::<Value>(name).unwrap().is_some());
                    } else {
                        assert!(ctx.get_named::<Value>(name).is_err());
                    }
                }
                if let Some(parent) = ctx.get_discovered::<Value>("inherited").unwrap() {
                    assert_eq!(parent.invoke(|v, _| *v), Ok(1));
                }
            })
            .unwrap();
    };
    check(&["inherited", "local"]);
    kernel
        .set_target("root", Target::from_ids(&["blocked"]))
        .unwrap();
    check(&["local"]);
    kernel
        .set_target("root", Target::from_ids(&["inherited", "blocked"]))
        .unwrap();
    check(&["inherited", "local"]);
}

#[test]
fn discovery_restrictions_never_grant_access_and_compose_across_grants() {
    let reader =
        Manifest::new("reader").restrict_service_discovery::<Value>(["reserved", "first"], &['/']);
    assert!(!reader.has_discovery::<Value>());
    assert!(!reader.discovery_granted::<Value>("visible"));
    let reader = reader
        .allow_scoped_service_discovery::<Value>()
        .restrict_service_discovery::<Value>(["second#slot", "second"], &[':']);
    for name in ["first", "second", "reserved", "second#slot", "a/b", "c:d"] {
        assert!(!reader.discovery_granted::<Value>(name));
    }
    assert!(reader.discovery_granted::<Value>("visible"));
    assert!(reader.discovery_granted::<Value>("visible#slot"));
}

#[test]
fn registered_discovery_keeps_the_same_rules_for_lookup_enumeration_and_call() {
    let mut builder = KernelBuilder::new();
    for name in ["visible", "hidden", "hidden/alias"] {
        builder
            .register(
                Manifest::new(name).provide_named::<Value>(name, 0),
                move |ctx| ctx.provide_named::<Value>(name, Box::new(7)),
            )
            .unwrap();
    }
    let mut excluded = ["hidden"];
    let mut separators = ['/'];
    let draft = Manifest::new("reader")
        .with_dynamic_lookups()
        .allow_scoped_service_discovery::<Value>()
        .restrict_service_discovery::<Value>(excluded.iter().copied(), &separators)
        .provide_named::<Value>("self", 0);
    builder
        .register(draft.clone(), |ctx| {
            ctx.provide_named::<Value>("self", Box::new(0))
        })
        .unwrap();
    let kernel = builder.build();
    kernel
        .set_target(
            "local",
            Target::from_ids(&["reader", "visible", "hidden", "hidden/alias"]),
        )
        .unwrap();
    kernel
        .service_named::<Value>("local", "self")
        .unwrap()
        .call(|_, ctx| {
            let visible = ctx.get_discovered::<Value>("visible").unwrap().unwrap();
            excluded[0] = "visible";
            separators[0] = 'i';
            let changed = draft.restrict_service_discovery::<Value>(excluded, &separators);
            assert!(!changed.discovery_granted::<Value>("visible"));
            for _ in 0..2 {
                assert_eq!(ctx.discovered_names::<Value>().unwrap(), ["visible"]);
                for key in ["hidden", "hidden/alias"] {
                    assert!(ctx.get_discovered::<Value>(key).unwrap().is_none());
                }
                assert!(ctx.get_discovered::<Value>("visible").unwrap().is_some());
                assert_eq!(visible.invoke(|value, _| *value), Ok(7));
            }
        })
        .unwrap();
}

#[test]
fn an_empty_list_clears_previous_discovery_grants() {
    let reader = Manifest::new("reader")
        .allow_service_discovery::<Value>(&["one".into()])
        .unwrap()
        .allow_service_discovery::<Value>(&["two".into()])
        .unwrap();
    assert!(reader.discovery_granted::<Value>("one"));
    assert!(reader.discovery_granted::<Value>("two"));
    let reader = reader
        .allow_service_discovery::<Value>(&[])
        .unwrap()
        .allow_scoped_service_discovery::<Value>();
    assert!(!reader.discovery_granted::<Value>("one"));
    assert!(!reader.discovery_granted::<Value>("two"));
}

#[test]
fn explicit_discovery_lists_narrow_scoped_grants_in_both_orders() {
    for scope_first in [true, false] {
        for grants in [vec!["site.*".into(), "one".into()], vec![]] {
            let mut builder = KernelBuilder::new();
            for name in ["site.first", "one", "sites.private"] {
                builder
                    .register(
                        Manifest::new(name).provide_named::<Value>(name, 0),
                        move |ctx| ctx.provide_named::<Value>(name, Box::new(1)),
                    )
                    .unwrap();
            }
            let reader = Manifest::new("reader")
                .with_dynamic_lookups()
                .provide_named::<Value>("self", 0);
            let reader = if scope_first {
                reader
                    .allow_scoped_service_discovery::<Value>()
                    .allow_service_discovery::<Value>(&grants)
                    .unwrap()
            } else {
                reader
                    .allow_service_discovery::<Value>(&grants)
                    .unwrap()
                    .allow_scoped_service_discovery::<Value>()
            };
            builder
                .register(reader, |ctx| {
                    ctx.provide_named::<Value>("self", Box::new(0))
                })
                .unwrap();
            let kernel = builder.build();
            kernel
                .set_target(
                    "local",
                    Target::from_ids(&["reader", "site.first", "one", "sites.private"]),
                )
                .unwrap();
            let expected: &[&str] = if grants.is_empty() {
                &[]
            } else {
                &["one", "site.first"]
            };
            kernel
                .service_named::<Value>("local", "self")
                .unwrap()
                .call(|_, ctx| {
                    assert_eq!(ctx.discovered_names::<Value>().unwrap(), expected);
                    for name in ["site.first", "one", "sites.private"] {
                        let allowed = expected.contains(&name);
                        assert_eq!(
                            ctx.get_discovered::<Value>(name).unwrap().is_some(),
                            allowed
                        );
                        if allowed {
                            assert!(ctx.get_named::<Value>(name).unwrap().is_some());
                        } else {
                            assert!(ctx.get_named::<Value>(name).is_err());
                        }
                    }
                })
                .unwrap();
        }
    }
}

#[test]
fn discovery_is_granted_per_caller_and_bound_to_one_invocation() {
    use kernel::ComponentSelection;
    let mut builder = KernelBuilder::new();
    for (name, value) in [
        ("site.first", 1),
        ("site.second", 2),
        ("sites.private", 3),
        ("site.implementation", 4),
        ("site.member", 5),
        ("one", 6),
        ("two", 7),
    ] {
        builder
            .register(
                Manifest::new(name).provide_named::<Value>(name, 0),
                move |ctx| ctx.provide_named::<Value>(name, Box::new(value)),
            )
            .unwrap();
    }
    for invalid in ["*", "site*", "", ".*", "a.*.*", "x y"] {
        assert!(
            Manifest::new("invalid")
                .allow_service_discovery::<Value>(&[invalid.into()])
                .is_err()
        );
    }
    let reader = Manifest::new("reader")
        .with_dynamic_lookups()
        .allow_service_discovery::<Value>(&["site.*".into(), "one".into()])
        .unwrap()
        .inject_named::<Value>("site.alias", 0)
        .uses_group::<Value>("site.members", 0)
        .provide_named::<Value>("site.self", 0);
    builder
        .register(reader, |ctx| {
            // The runtime grant cannot make a service a setup dependency.
            assert!(ctx.get_named::<Value>("site.first").is_err());
            ctx.provide_named::<Value>("site.self", Box::new(0))
        })
        .unwrap();
    let kernel = builder.build();
    let select = |service: &'static str| {
        kernel
            .set_target(
                "test",
                Target::new(&[
                    ComponentSelection::new("reader")
                        .bind_dependency::<Value>(Some("site.alias"), Some("site.implementation"))
                        .bind_group::<Value>("site.members", &[Some("site.member")]),
                    ComponentSelection::new("site.implementation"),
                    ComponentSelection::new("site.member"),
                    ComponentSelection::new("sites.private"),
                    ComponentSelection::new("one"),
                    ComponentSelection::new("two"),
                    ComponentSelection::new(service),
                ]),
            )
            .unwrap();
    };
    select("site.first");
    kernel
        .set_target("other", Target::from_ids(&["site.second"]))
        .unwrap();
    let handle = kernel.service_named::<Value>("test", "site.self").unwrap();
    handle
        .call(|_, ctx| {
            assert_eq!(
                ctx.discovered_names::<Value>().unwrap(),
                ["one", "site.first"]
            );
            for hidden in [
                "site.self",
                "sites.private",
                "site.alias",
                "site.implementation",
                "site.member",
                "site.members",
                "site.second",
                "two",
                "absent",
            ] {
                assert!(
                    ctx.get_discovered::<Value>(hidden).unwrap().is_none(),
                    "{hidden}"
                );
            }
            assert!(
                ctx.with_dependency_named::<Value, _>("sites.private", |_, _| ())
                    .is_err()
            );
            assert!(
                ctx.with_dependency_named::<Value, _>("site.member", |_, _| ())
                    .is_err()
            );
            assert_eq!(
                ctx.get_named::<Value>("site.alias")
                    .unwrap()
                    .unwrap()
                    .invoke(|v, _| *v),
                Ok(4)
            );
            let first = ctx.get_discovered::<Value>("site.first").unwrap().unwrap();
            select("site.second");
            assert_eq!(first.invoke(|v, _| *v), Ok(1));
            assert_eq!(
                ctx.discovered_names::<Value>().unwrap(),
                ["one", "site.first"]
            );
        })
        .unwrap();
    handle
        .call(|_, ctx| {
            assert_eq!(
                ctx.discovered_names::<Value>().unwrap(),
                ["one", "site.second"]
            );
            assert!(ctx.get_discovered::<Value>("site.first").unwrap().is_none());
            assert_eq!(
                ctx.get_discovered::<Value>("site.second")
                    .unwrap()
                    .unwrap()
                    .invoke(|v, _| *v),
                Ok(2)
            );
        })
        .unwrap();
    kernel
        .service_named::<Value>("test", "two")
        .unwrap()
        .call(|_, ctx| {
            assert!(ctx.discovered_names::<Value>().unwrap().is_empty());
            assert!(
                ctx.get_discovered::<Value>("site.second")
                    .unwrap()
                    .is_none()
            );
        })
        .unwrap();
    assert_eq!(kernel.collect_retired(Duration::from_secs(1)).pending, 0);
}

fn reader() -> Manifest {
    Manifest::new("reader")
        .with_dynamic_lookups()
        .uses_optional::<Value>(0)
}

#[test]
fn local_injection_tracks_the_current_binding_not_the_parent_lifetime() {
    let mut b = KernelBuilder::new();
    let saved = Arc::new(Mutex::new(None));
    let save = saved.clone();
    let log = Arc::new(Mutex::new(Vec::new()));
    let trace = log.clone();
    b.register(reader(), move |ctx| {
        trace.lock().unwrap().push(0);
        let tr = trace.clone();
        let h = ctx.inject::<Value>(move |ctx| {
            tr.lock()
                .unwrap()
                .push(ctx.with_dependency::<Value, _>(|v, _| *v)?);
            let tr = tr.clone();
            ctx.defer(move |_| {
                tr.lock().unwrap().push(3);
                Ok(())
            });
            Ok(())
        })?;
        *save.lock().unwrap() = Some(h);
        Ok(())
    })
    .unwrap();
    for (name, value) in [("a", 1), ("b", 2)] {
        b.register(Manifest::new(name).provide::<Value>(0), move |c| {
            c.provide::<Value>(Box::new(value))
        })
        .unwrap();
    }
    b.register(Manifest::new("extra"), |_| Ok(())).unwrap();
    let k = b.build();
    let select = |ids: &[&str]| {
        k.set_target("s", Target::from_ids(ids)).unwrap();
        assert_eq!(k.collect_retired(Duration::from_secs(1)).pending, 0);
    };
    select(&["reader"]);
    let f = saved.lock().unwrap().take().unwrap();
    assert_eq!(f.state(), FiberState::Pending);
    select(&["reader", "a"]);
    assert_eq!(f.state(), FiberState::Active);
    select(&["reader", "extra", "a"]);
    assert_eq!(*log.lock().unwrap(), [0, 1]);
    select(&["reader", "b"]);
    assert_eq!(*log.lock().unwrap(), [0, 1, 2, 3]);
    select(&["reader"]);
    assert_eq!(f.state(), FiberState::Pending);
    f.dispose().unwrap();
    select(&["reader", "a"]);
    assert_eq!(f.state(), FiberState::Disposed);
    assert_eq!(*log.lock().unwrap(), [0, 1, 2, 3, 3]);
}

#[test]
fn a_draining_call_cannot_replace_a_live_value_after_a_new_commit() {
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("v")
            .with_dynamic_lookups()
            .provide::<Value>(0),
        |ctx| ctx.provide::<Value>(Box::new(4)),
    )
    .unwrap();
    b.register(Manifest::new("extra"), |_| Ok(())).unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["v"])).unwrap();
    let h = k.service::<Value>("s").unwrap();
    h.call(|_, ctx| {
        ctx.set::<Value>(Box::new(5)).unwrap();
        k.set_target("s", Target::from_ids(&["v", "extra"]))
            .unwrap();
        assert!(ctx.set::<Value>(Box::new(6)).is_err());
    })
    .unwrap();
    assert_eq!(h.call(|v, _| *v).unwrap(), 5);
}

#[test]
fn required_imports_respect_the_caller_type_isolation_and_admitted_generation() {
    use kernel::{CallError, ComponentSelection};
    struct Lookalike;
    impl Service for Lookalike {
        type Api = u32;
        const ID: ServiceId = Value::ID;
    }
    let mut b = KernelBuilder::new();
    for (id, value) in [("blue", 1), ("green", 2)] {
        b.register(
            Manifest::new(id).provide_named::<Value>(id, 0),
            move |ctx| ctx.provide_named::<Value>(id, Box::new(value)),
        )
        .unwrap();
    }
    for id in ["a", "b", "untrusted"] {
        let mut m = Manifest::new(id).provide_named::<Value>(id, 0);
        if id != "untrusted" {
            m = m.inject::<Value>(0);
        }
        b.register(m, move |c| c.provide_named::<Value>(id, Box::new(0)))
            .unwrap();
    }
    let k = b.build();
    let select = |name| {
        k.set_target(
            "app",
            Target::new(&[
                ComponentSelection::new("blue"),
                ComponentSelection::new("green"),
                ComponentSelection::new("a").bind_dependency::<Value>(None, Some(name)),
                ComponentSelection::new("b").bind_dependency::<Value>(None, Some("blue")),
                ComponentSelection::new("untrusted"),
            ]),
        )
        .unwrap();
    };
    select("green");
    let read = |name| {
        k.service_named::<Value>("app", name)
            .unwrap()
            .call(|_, c| c.with_dependency::<Value, _>(|v, _| *v))
            .unwrap()
    };
    assert_eq!(read("b"), Ok(1));
    assert!(matches!(
        read("untrusted"),
        Err(CallError::UndeclaredDependency { .. })
    ));
    let old = k.service_named::<Value>("app", "a").unwrap();
    old.call(|_, c| {
        assert_eq!(c.with_dependency::<Value, _>(|v, _| *v), Ok(2));
        assert!(matches!(
            c.with_dependency::<Lookalike, _>(|v, _| *v),
            Err(CallError::UndeclaredDependency { .. })
        ));
        assert!(
            c.with_dependency_named::<Value, _>("green", |_, _| ())
                .is_err()
        );
        assert!(
            c.isolate::<Value>(None)
                .with_dependency::<Value, _>(|_, _| ())
                .is_err()
        );
        select("blue");
        assert_eq!(read("a"), Ok(1));
        assert_eq!(c.with_dependency::<Value, _>(|v, _| *v), Ok(2));
    })
    .unwrap();
    assert!(old.call(|_, _| ()).is_err());
    assert_eq!(k.collect_retired(Duration::from_secs(1)).pending, 0);
}

#[test]
fn an_isolated_missing_service_never_falls_back_to_the_public_provider() {
    let mut b = KernelBuilder::new();
    b.register(Manifest::new("v").provide::<Value>(0), |ctx| {
        ctx.provide::<Value>(Box::new(42))
    })
    .unwrap();
    b.register(
        Manifest::new("caller")
            .with_dynamic_lookups()
            .inject::<Value>(0),
        |ctx| {
            assert_eq!(ctx.with_dependency::<Value, _>(|v, _| *v)?, 42);
            let mut private = ctx.isolate::<Value>(None);
            assert!(private.with_dependency::<Value, _>(|v, _| *v).is_err());
            private.provide::<Value>(Box::new(17))?;
            assert_eq!(private.with_dependency::<Value, _>(|v, _| *v)?, 17);
            assert_eq!(ctx.with_dependency::<Value, _>(|v, _| *v)?, 42);
            Ok(())
        },
    )
    .unwrap();
    b.build()
        .set_target("s", Target::from_ids(&["v", "caller"]))
        .unwrap();
}

#[cfg(feature = "scheduling")]
#[test]
fn independent_serial_waits_are_cancelled_or_rejected_before_they_form_a_cycle() {
    use kernel::{CallError, ChannelLimits, QueueLimits, ScheduleError, ServiceFuture};
    use std::num::NonZeroUsize;
    use std::task::{Context, Poll, Waker};
    let mut b = KernelBuilder::with_service_channels();
    for (id, other) in [("a", "b"), ("b", "a")] {
        b.register(
            Manifest::new(id)
                .with_dynamic_lookups()
                .provide_named::<Value>(id, 0)
                .uses_optional_named::<Value>(other, 0),
            move |c| c.provide_named::<Value>(id, Box::new(1)),
        )
        .unwrap();
        b.service_channel(
            id,
            ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::new(4, 512).unwrap()),
        );
    }
    let k = b.build();
    k.set_target("s", Target::from_ids(&["a", "b"])).unwrap();
    let a = k.service_named::<Value>("s", "a").unwrap();
    let b = k.service_named::<Value>("s", "b").unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    for cancel in [true, false] {
        let mut go = false;
        let mut second = Box::pin(b.call_async(|_, ctx| -> ServiceFuture<'_, _> {
            Box::pin(async move {
                std::future::poll_fn(move |_| {
                    if go {
                        Poll::Ready(())
                    } else {
                        go = true;
                        Poll::Pending
                    }
                })
                .await;
                ctx.with_dependency_named_async::<Value, _>("a", |v, _| Box::pin(async move { *v }))
                    .await
            })
        }));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        let mut first = Box::pin(a.call_async(|_, ctx| {
            Box::pin(async move {
                ctx.with_dependency_named_async::<Value, _>("b", |v, _| Box::pin(async move { *v }))
                    .await
            })
        }));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        if cancel {
            drop(first);
            assert_eq!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(Ok(1))));
        } else {
            assert_eq!(
                second.as_mut().poll(&mut cx),
                Poll::Ready(Ok(Err(CallError::Scheduling(ScheduleError::WouldDeadlock))))
            );
            assert_eq!(first.as_mut().poll(&mut cx), Poll::Ready(Ok(Ok(1))));
        }
        for handle in [&a, &b] {
            let load = handle.load().unwrap().unwrap();
            assert_eq!((load.running, load.queued), (0, 0));
        }
    }
}

fn ready<T>(op: impl Future<Output = T>) -> T {
    let mut op = std::pin::pin!(op);
    match op
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => panic!("in-memory operation should have settled"),
    }
}

#[test]
fn live_config_retains_only_on_acceptance_and_restart_always_rebuilds() {
    use kernel::{PluginConfig, Update};
    let mut b = KernelBuilder::new();
    let saved = Arc::new(Mutex::new(None));
    let started = Arc::new(Mutex::new(Vec::new()));
    let (out, log) = (saved.clone(), started.clone());
    b.register(
        Manifest::new("controller").with_dynamic_lookups(),
        move |c| {
            let entries = log.clone();
            let spec = PluginConfig::new(1u32).on_update(|_, new| {
                Ok(if *new == 2 {
                    Update::Accept
                } else {
                    Update::Restart
                })
            });
            *out.lock().unwrap() = Some(c.inject_configured(vec![], spec, move |_, n| {
                entries.lock().unwrap().push(*n);
                Ok(())
            })?);
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["controller"]))
        .unwrap();
    let f = saved.lock().unwrap().take().unwrap();
    ready(f.update(2u32)).unwrap();
    assert_eq!(*started.lock().unwrap(), [1]);
    assert_eq!(*f.effective_config::<u32>().unwrap(), 2);
    ready(f.restart()).unwrap();
    ready(f.update(3u32)).unwrap();
    assert_eq!(*started.lock().unwrap(), [1, 2, 3]);
    f.dispose().unwrap();
    assert!(ready(f.restart()).is_err());
}

#[test]
fn replacement_only_borrows_its_own_optional_imports_and_rejects_stale_values() {
    let mut b = KernelBuilder::new();
    let slots = Arc::new(Mutex::new(Vec::new()));
    let saved = slots.clone();
    b.register(
        Manifest::new("provider")
            .provide::<Value>(0)
            .with_dynamic_lookups()
            .uses_optional_named::<Value>("extra", 0),
        move |ctx| {
            let slot = ctx.register_provision::<Value>(None, Some(Box::new(4)), None)?;
            saved.lock().unwrap().push((ctx.control(), slot));
            Ok(())
        },
    )
    .unwrap();
    b.register(
        Manifest::new("helper").provide_named::<Value>("extra", 0),
        |ctx| ctx.provide_named::<Value>("extra", Box::new(7)),
    )
    .unwrap();
    let k = b.build();
    for scope in ["s", "other"] {
        k.set_target(scope, Target::from_ids(&["provider", "helper"]))
            .unwrap();
    }
    let (other, other_slot) = slots.lock().unwrap().pop().unwrap();
    let (control, slot) = slots.lock().unwrap().pop().unwrap();
    assert!(slot.replacement_view(&other).is_err());
    let view = slot.replacement_view(&control).unwrap();
    assert_eq!(
        view.imports()
            .get_named::<Value>("extra")
            .unwrap()
            .unwrap()
            .invoke(|v, _| *v)
            .unwrap(),
        7
    );
    let wrong_slot = view.finish();
    assert!(ready(other_slot.set_prepared(Box::new(6), Some(wrong_slot))).is_err());
    let stale = slot.replacement_view(&control).unwrap().finish();
    k.set_target("s", Target::from_ids(&["provider"])).unwrap();
    assert!(ready(slot.set_prepared(Box::new(8), Some(stale))).is_err());
    let read = |scope: &str| k.service::<Value>(scope).unwrap().call(|v, _| *v).unwrap();
    assert_eq!((read("s"), read("other")), (4, 4));
    let fresh = slot.replacement_view(&control).unwrap();
    assert!(
        fresh
            .imports()
            .get_named::<Value>("extra")
            .unwrap()
            .is_none()
    );
    ready(slot.set_prepared(Box::new(9), Some(fresh.finish()))).unwrap();
    assert_eq!((read("s"), read("other")), (9, 4));
    k.set_target("s", Target::from_ids(&[])).unwrap();
    assert!(slot.replacement_view(&control).is_err());
}

#[test]
fn checked_provider_is_not_an_activation_edge_until_ready() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut b = KernelBuilder::new();
    let flag = Arc::new(AtomicBool::new(false));
    let slot = Arc::new(Mutex::new(None));
    let listener = Arc::new(Mutex::new(None));
    let (gate, saved, fiber) = (flag.clone(), slot.clone(), listener.clone());
    b.register(
        Manifest::new("provider")
            .provide::<Value>(0)
            .with_dynamic_lookups(),
        move |c| {
            let check = gate.clone();
            *saved.lock().unwrap() = Some(c.register_provision::<Value>(
                None,
                Some(Box::new(4)),
                Some(Box::new(move || check.load(Ordering::SeqCst))),
            )?);
            Ok(())
        },
    )
    .unwrap();
    b.register(reader(), move |c| {
        *fiber.lock().unwrap() = Some(c.inject::<Value>(|_| Ok(()))?);
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["provider", "reader"]))
        .unwrap();
    let handle = slot.lock().unwrap().take().unwrap();
    let f = listener.lock().unwrap().take().unwrap();
    assert_eq!(f.state(), FiberState::Pending);
    flag.store(true, Ordering::SeqCst);
    assert!(ready(handle.notify()).unwrap());
    assert_eq!(f.state(), FiberState::Active);
    flag.store(false, Ordering::SeqCst);
    assert!(ready(handle.notify()).unwrap());
    assert_eq!(f.state(), FiberState::Pending);
    assert!(ready(handle.dispose()).unwrap());
    flag.store(true, Ordering::SeqCst);
    assert!(ready(handle.notify()).is_err());
    assert_eq!(f.state(), FiberState::Pending);
}

#[cfg(feature = "scheduling")]
#[test]
fn replacing_one_registration_cancels_only_its_activation_tasks() {
    let mut b = KernelBuilder::with_service_channels();
    let launch = Arc::new(Mutex::new(None));
    let batch = Arc::new(Mutex::new(Vec::new()));
    let (saved, all) = (launch.clone(), batch.clone());
    b.register(Manifest::new("owner").with_dynamic_lookups(), move |ctx| {
        let groups = all.clone();
        let job = ctx.inject_imports(vec![], move |local| {
            groups.lock().unwrap().push(local.task_scope()?);
            Ok(())
        })?;
        *saved.lock().unwrap() = Some((job, ctx.task_scope()?));
        Ok(())
    })
    .unwrap();
    b.register(Manifest::new("extra"), |_| Ok(())).unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["owner"])).unwrap();
    let (fiber, shared) = launch.lock().unwrap().take().unwrap();
    let old = batch.lock().unwrap().pop().unwrap();
    let child = old.child().unwrap();
    k.set_target("s", Target::from_ids(&["owner", "extra"]))
        .unwrap();
    assert!(!child.status().cancelled);
    ready(fiber.restart()).unwrap();
    assert!(old.status().cancelled && child.status().cancelled);
    assert!(!shared.status().cancelled);
    let new = batch.lock().unwrap().pop().unwrap();
    assert_eq!(ready(new.run(|_| async { 42 })).unwrap(), 42);
    assert!(fiber.dispose().unwrap());
    assert!(new.status().cancelled);
    assert!(!shared.status().cancelled);
}

#[test]
fn inject_configuration_precedes_intercepts_and_never_crosses_consumers() {
    use kernel::{ServicePolicy, Setting};
    struct Policy;
    impl Setting for Policy {
        type Value = String;
        fn merge(values: &[&String]) -> String {
            values
                .iter()
                .map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join("/")
        }
    }
    impl ServicePolicy for Policy {
        type Service = Value;
    }
    struct View;
    impl Service for View {
        type Api = ();
        const ID: ServiceId = ServiceId {
            name: "view",
            major: 1,
        };
    }
    let mut b = KernelBuilder::new();
    let private = kernel::ScopeLabel::new();
    b.register(Manifest::new("store").provide::<Value>(0), move |c| {
        c.provide::<Value>(Box::new(7))?;
        c.isolate::<Value>(Some(private))
            .provide::<Value>(Box::new(11))
    })
    .unwrap();
    let nested = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
    for (name, value) in [("one", "left"), ("two", "right")] {
        let seen = nested.clone();
        b.register(
            Manifest::new(name)
                .inject_policy::<Policy>(0, value.into())
                .provide_named::<View>(name, 0),
            move |ctx| {
                let seen = seen.clone();
                ctx.intercept::<Policy>("branch".into())
                    .inject::<Value>(move |child| {
                        let seen = seen.clone();
                        // A plain grandchild inherits the closest declaration.
                        child.inject_imports(Vec::new(), move |nested| {
                            let merged = nested
                                .with_dependency::<Value, _>(|_, c| c.interception::<Policy>())??;
                            seen.lock().unwrap().insert(name, merged);
                            Ok(())
                        })?;
                        Ok(())
                    })?;
                ctx.provide_named::<View>(name, Box::new(()))
            },
        )
        .unwrap();
    }
    let k = b.build();
    let all = || Target::from_ids(&["one", "two", "store"]);
    k.set_target("s", all()).unwrap();
    let read = |name| {
        k.service_named::<View>("s", name)
            .unwrap()
            .call(|_, c| {
                let branch = c.intercept::<Policy>("branch".into());
                let read = |c: &kernel::CallContext<'_>| {
                    c.with_dependency::<Value, _>(|v, c| (*v, c.interception::<Policy>().unwrap()))
                        .unwrap()
                };
                let (public, policy) = read(&branch);
                assert_eq!(public, 7);
                // Only the selected implementation changes. The manifest
                // import is still the closest declaration for this caller.
                let (isolated, inherited) = read(&branch.isolate::<Value>(Some(private)));
                assert_eq!(isolated, 11);
                assert_eq!(inherited, policy);
                policy
            })
            .unwrap()
    };
    assert_eq!(read("one"), "left/branch");
    assert_eq!(read("two"), "right/branch");
    assert_eq!(nested.lock().unwrap()["one"], "branch");
    assert_eq!(nested.lock().unwrap()["two"], "branch");
    k.set_target(
        "s",
        all()
            .intercept::<Policy>(None, "scope".into())
            .intercept_for::<Policy>("one", None, "direct".into()),
    )
    .unwrap();
    assert_eq!(read("one"), "left/scope/direct/branch");
    assert_eq!(read("two"), "right/scope/branch");
    assert_eq!(nested.lock().unwrap()["one"], "scope/direct/branch");
    assert_eq!(nested.lock().unwrap()["two"], "scope/branch");
    assert_eq!(
        k.service::<Value>("s")
            .unwrap()
            .call(|_, ctx| ctx.interception::<Policy>().unwrap())
            .unwrap(),
        "scope"
    );
}

#[test]
fn local_injection_stays_shadowed_during_withdrawal_and_cleanup() {
    struct Policy;
    impl kernel::Setting for Policy {
        type Value = u32;
        fn merge(values: &[&u32]) -> u32 {
            values.iter().map(|&&n| n).sum()
        }
    }
    impl kernel::ServicePolicy for Policy {
        type Service = Value;
    }
    struct Trigger;
    impl kernel::Topic for Trigger {
        const ID: kernel::TopicId = kernel::TopicId {
            name: "withdraw",
            major: 1,
        };
        type Payload = ();
    }
    let mut b = KernelBuilder::new();
    let (emit, bus) = std::sync::mpsc::channel();
    let (record, observed) = std::sync::mpsc::channel();
    b.register(
        Manifest::new("store")
            .provide::<Value>(0)
            .emits::<Trigger>(),
        move |ctx| {
            emit.send(ctx.events())?;
            ctx.provide::<Value>(Box::new(7))
        },
    )
    .unwrap();
    b.register(
        Manifest::new("reader")
            .inject_policy::<Policy>(0, 100)
            .observes::<Trigger>(),
        move |ctx| {
            let record = record.clone();
            ctx.intercept::<Policy>(2).inject::<Value>(move |child| {
                let seen = record.clone();
                child.on_scoped::<Trigger>(Default::default(), move |call, _| {
                    let policy = ready(call.with_dependency_async::<Value, _>(|_, service| {
                        Box::pin(async move { service.interception::<Policy>() })
                    }))??;
                    seen.send(("async", policy))?;
                    call.with_dependency::<Value, _>(|_, service| -> kernel::StartResult {
                        seen.send(("before", service.interception::<Policy>()?))?;
                        assert!(call.fiber().unwrap().dispose()?);
                        seen.send(("after", service.interception::<Policy>()?))?;
                        Ok(())
                    })?
                })?;
                let seen = record.clone();
                child.defer(move |cleanup| {
                    let policy = cleanup
                        .with_dependency::<Value, _>(|_, c| c.interception::<Policy>())??;
                    seen.send(("cleanup", policy))?;
                    Ok(())
                });
                Ok(())
            })?;
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["store", "reader"]))
        .unwrap();
    let events = bus.try_recv().unwrap();
    events.emit::<Trigger>(&()).unwrap();
    assert_eq!(k.collect_retired(Duration::from_secs(1)).pending, 0);
    events.emit::<Trigger>(&()).unwrap();
    assert_eq!(
        observed.try_iter().collect::<Vec<_>>(),
        [("async", 2), ("before", 2), ("after", 2), ("cleanup", 2)]
    );
}

#[cfg(feature = "scheduling")]
mod task_effects {
    use super::*;
    use std::sync::mpsc::channel;
    use std::task::{Context, Poll, Waker};

    // The executor and a caller holding a temporary scope reference can
    // advance independently. The second poll completes the job.
    struct Paused {
        kernel: kernel::Kernel,
        job: kernel::ServiceFuture<'static, ()>,
        scope: Arc<kernel::TaskScope<'static>>,
        handle: Arc<kernel::TaskEffect>,
    }

    fn paused(fail: bool) -> Paused {
        let mut b = KernelBuilder::new();
        let (submit, jobs) = channel();
        let (started, handles) = channel();
        b.async_task_executor(move |job| submit.send(job).unwrap());
        b.register(Manifest::new("clock").provide::<Value>(0), move |ctx| {
            let started = started.clone();
            ctx.spawn_scoped_effect("timer", move |scope, handle| async move {
                started.send((scope, handle)).unwrap();
                let mut pause = true;
                std::future::poll_fn(|cx| {
                    if std::mem::take(&mut pause) {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
                .await;
                if fail {
                    Err("timer failed".into())
                } else {
                    Ok(())
                }
            })?;
            ctx.provide::<Value>(Box::new(1))
        })
        .unwrap();
        let kernel = b.build();
        kernel
            .set_target("s", Target::from_ids(&["clock"]))
            .unwrap();
        let mut job = jobs.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(
            job.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        let (scope, handle) = handles.try_recv().unwrap();
        assert_eq!(effects(&kernel)[0].label, "timer");
        assert!(!handle.is_disposed());
        Paused {
            kernel,
            job,
            scope,
            handle,
        }
    }

    fn effects(k: &kernel::Kernel) -> Vec<kernel::EffectInfo> {
        k.service::<Value>("s")
            .unwrap()
            .call(|_, ctx| ctx.get_effects())
            .unwrap()
    }

    fn assert_gone(k: &kernel::Kernel, handle: &kernel::TaskEffect) {
        assert!(handle.is_disposed());
        assert!(effects(k).is_empty());
        assert!(!handle.dispose());
        assert!(!handle.claim());
    }

    #[test]
    fn closing_a_scope_hides_its_effect_while_the_job_is_pending() {
        for cancel in [false, true] {
            let Paused {
                kernel,
                job,
                scope,
                handle,
            } = paused(false);
            if cancel {
                scope.cancel();
            } else {
                ready(scope.join());
            }
            assert!(scope.status().closed);
            assert_gone(&kernel, &handle);
            ready(job);
            kernel.set_target("s", Target::default()).unwrap();
        }
    }

    #[test]
    fn task_exit_hides_its_effect_even_while_a_disposer_keeps_the_scope_alive() {
        for (fail, abandon) in [(false, false), (true, false), (false, true)] {
            let Paused {
                kernel,
                job,
                scope,
                handle,
            } = paused(fail);
            if abandon {
                drop(job);
            } else {
                ready(job);
            }
            assert!(!scope.status().closed);
            assert_gone(&kernel, &handle);
            let retirement = kernel.set_target("s", Target::default());
            assert_eq!(retirement.is_err(), fail || abandon);
        }
    }

    #[test]
    fn losing_the_last_scope_reference_hides_the_effect_before_drop_can_close_it() {
        let Paused {
            kernel,
            job,
            scope,
            handle,
        } = paused(false);
        std::thread::scope(|threads| {
            let (released, wait) = channel();
            let (resume, paused) = channel();
            threads.spawn(move || {
                // Separate the last strong decrement from TaskScope::drop
                // deterministically, without a timing loop or a scheduler hook.
                let inner = Arc::into_inner(scope).expect("only one owner");
                released.send(inner.status()).unwrap();
                let _ = paused.recv();
                drop(inner);
            });
            assert!(!wait.recv_timeout(Duration::from_secs(3)).unwrap().closed);
            assert_gone(&kernel, &handle);
            resume.send(()).unwrap();
        });
        assert!(handle.is_disposed());
        ready(job);
        kernel.set_target("s", Target::default()).unwrap();
    }
}

#[cfg(feature = "scheduling")]
#[test]
fn claiming_a_task_hides_its_effect_before_the_body_finishes() {
    use std::task::{Context, Poll, Waker};
    let mut b = KernelBuilder::new();
    let (submit, jobs) = std::sync::mpsc::channel();
    b.async_task_executor(move |job| submit.send(job).unwrap());
    b.register(Manifest::new("clock").provide::<Value>(0), |ctx| {
        ctx.spawn_scoped_effect("once", |scope, handle| async move {
            assert!(handle.claim());
            let mut pause = true;
            std::future::poll_fn(|cx| {
                if std::mem::take(&mut pause) {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            assert!(!handle.dispose());
            assert!(!scope.status().closed);
            Ok(())
        })?;
        ctx.provide::<Value>(Box::new(1))
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["clock"])).unwrap();
    let service = k.service::<Value>("s").unwrap();
    let effects = || service.call(|_, ctx| ctx.get_effects()).unwrap();
    let mut job = jobs.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(effects()[0].label, "once");
    assert!(
        job.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(effects().is_empty());
    ready(job);
    assert!(effects().is_empty());
    k.set_target("s", Target::default()).unwrap();
}

#[test]
fn dropping_an_unfinished_installation_removes_only_its_own_entry() {
    let mut b = KernelBuilder::new();
    b.register(Manifest::new("db").provide::<Value>(0), |ctx| {
        ctx.provide::<Value>(Box::new(42))
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["db"])).unwrap();
    k.service::<Value>("s")
        .unwrap()
        .call(|_, ctx| {
            let base = ctx.get_effects();
            let mut attempt = Box::pin(ctx.effect_async_owned("attempt", || async {
                std::future::pending::<()>().await;
                Ok(|| async { Ok(()) })
            }));
            assert!(
                attempt
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                    .is_pending()
            );
            let saved = ctx.effect_group("attempt").unwrap();
            drop(attempt);
            assert_eq!(ctx.get_effects().len(), base.len() + 1);
            assert!(ready(saved.dispose()).unwrap());
            assert_eq!(ctx.get_effects(), base);
        })
        .unwrap();
    ready(k.set_target_async("s", Target::default())).unwrap();
}

#[cfg(feature = "scheduling")]
mod peer_waits {
    use super::*;
    use kernel::{
        CallError, Concurrency, Kernel, QueueLimits, Replication, ScheduleError, ServiceHandle,
        ServiceSchedule,
    };
    use std::future::{pending, poll_fn, ready};
    use std::num::NonZeroUsize;
    use std::task::{Context, Poll, Waker};

    fn peers(
        width: usize,
        replicas: usize,
    ) -> (Kernel, ServiceHandle<Value>, ServiceHandle<Value>) {
        let n = |v| NonZeroUsize::new(v).unwrap();
        let mut kernel = KernelBuilder::with_service_channels();
        let policy = ServiceSchedule::new(
            Concurrency::Limited(n(width / replicas)),
            if replicas == 1 {
                Replication::Singleton
            } else {
                Replication::Stateless
            },
            n(replicas),
            n(width),
            QueueLimits::new(32, 4096).unwrap(),
        )
        .unwrap();
        for (id, other) in [("a", "b"), ("b", "a")] {
            kernel
                .register(
                    Manifest::new(id)
                        .with_dynamic_lookups()
                        .provide_named::<Value>(id, 0)
                        .uses_optional_named::<Value>(other, 0)
                        .scheduled(policy),
                    move |c| c.provide_factory::<Value>(Some(id), |_| Ok(Box::new(1))),
                )
                .unwrap();
        }
        let k = kernel.build();
        k.set_target("s", Target::from_ids(&["a", "b"])).unwrap();
        let a = k.service_named::<Value>("s", "a").unwrap();
        let b = k.service_named::<Value>("s", "b").unwrap();
        (k, a, b)
    }

    async fn exchange(
        receiver: &ServiceHandle<Value>,
        other: &'static str,
        mut pause: bool,
    ) -> Result<u32, CallError> {
        receiver
            .call_async(|_, ctx| {
                Box::pin(async move {
                    poll_fn(move |_| {
                        if std::mem::take(&mut pause) {
                            Poll::Pending
                        } else {
                            Poll::Ready(())
                        }
                    })
                    .await;
                    ctx.with_dependency_named_async::<Value, _>(other, |v, _| Box::pin(ready(*v)))
                        .await
                })
            })
            .await?
    }

    fn idle(handle: &ServiceHandle<Value>) {
        let load = handle.load().unwrap().unwrap();
        assert_eq!((load.queued, load.running, load.queued_bytes), (0, 0, 0));
    }

    #[test]
    fn capacity_cycle_is_broken_only_when_both_pools_are_exhausted() {
        let mut cx = Context::from_waker(Waker::noop());
        for (width, replicas) in [(2, 1), (2, 2), (8, 4)] {
            let (_k, a, b) = peers(width, replicas);
            for _ in 0..3 {
                let mut first = vec![];
                let mut second = vec![];
                for _ in 0..width {
                    let mut f = Box::pin(exchange(&b, "a", true));
                    assert!(f.as_mut().poll(&mut cx).is_pending());
                    second.push(f);
                }
                for _ in 0..width {
                    let mut f = Box::pin(exchange(&a, "b", false));
                    assert!(f.as_mut().poll(&mut cx).is_pending());
                    first.push(f);
                }
                let mut last = second.pop().unwrap();
                for f in &mut second {
                    assert!(
                        f.as_mut().poll(&mut cx).is_pending(),
                        "one B handler can still finish"
                    );
                }
                assert_eq!(
                    last.as_mut().poll(&mut cx),
                    Poll::Ready(Err(CallError::Scheduling(ScheduleError::WouldDeadlock))),
                    "full A ↔ B cycle at width {width}, replicas {replicas}",
                );
                let blocked = a.load().unwrap().unwrap();
                assert_eq!(
                    blocked.peak_queued,
                    width - 1,
                    "a rejected edge never consumes queue capacity"
                );
                for f in first.iter_mut().chain(&mut second) {
                    assert_eq!(f.as_mut().poll(&mut cx), Poll::Ready(Ok(1)));
                }
                idle(&a);
                idle(&b);
            }
        }
    }

    #[test]
    fn sibling_waits_from_one_permit_do_not_count_as_two_blocked_handlers() {
        let (_k, a, b) = peers(2, 1);
        let mut cx = Context::from_waker(Waker::noop());
        let mut bs = [0, 1].map(|_| Box::pin(exchange(&b, "a", true)));
        for f in &mut bs {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        let mut spare = Box::pin(a.call_async::<()>(|_, _| Box::pin(pending())));
        assert!(spare.as_mut().poll(&mut cx).is_pending());
        let mut parent = Box::pin(a.call_async(|_, ctx| {
            Box::pin(async move {
                let make =
                    || ctx.with_dependency_named_async::<Value, _>("b", |v, _| Box::pin(ready(*v)));
                let mut one = std::pin::pin!(make());
                let mut two = std::pin::pin!(make());
                poll_fn(|cx| {
                    assert!(one.as_mut().poll(cx).is_pending());
                    assert!(two.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                (one.await, two.await)
            })
        }));
        assert!(parent.as_mut().poll(&mut cx).is_pending());
        for f in &mut bs {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        drop(spare);
        for f in &mut bs {
            assert_eq!(f.as_mut().poll(&mut cx), Poll::Ready(Ok(1)));
        }
        assert_eq!(
            parent.as_mut().poll(&mut cx),
            Poll::Ready(Ok((Ok(1), Ok(1))))
        );
        idle(&a);
        idle(&b);
    }

    #[test]
    fn a_nested_wait_preserves_the_outer_permit_across_a_nonqueueing_hop() {
        for queue_middle in [true, false] {
            let mut kernel = KernelBuilder::with_service_channels();
            for (id, other) in [("a", "b"), ("b", "c"), ("c", "a")] {
                let queue = if id == "b" && !queue_middle {
                    QueueLimits::NONE
                } else {
                    QueueLimits::new(4, 1024).unwrap()
                };
                let policy = ServiceSchedule::new(
                    Concurrency::Single,
                    Replication::Singleton,
                    NonZeroUsize::MIN,
                    NonZeroUsize::MIN,
                    queue,
                )
                .unwrap();
                kernel
                    .register(
                        Manifest::new(id)
                            .with_dynamic_lookups()
                            .provide_named::<Value>(id, 0)
                            .uses_optional_named::<Value>(other, 0)
                            .scheduled(policy),
                        move |ctx| ctx.provide_named::<Value>(id, Box::new(1)),
                    )
                    .unwrap();
            }
            let k = kernel.build();
            k.set_target("s", Target::from_ids(&["a", "b", "c"]))
                .unwrap();
            let [a, b, c] =
                ["a", "b", "c"].map(|name| k.service_named::<Value>("s", name).unwrap());
            let mut cx = Context::from_waker(Waker::noop());
            for cancel in [true, false, true, false] {
                let mut reverse = Box::pin(exchange(&c, "a", true));
                assert!(reverse.as_mut().poll(&mut cx).is_pending());
                let mut chain = Box::pin(a.call_async(|_, start| {
                    Box::pin(async move {
                        start
                            .with_dependency_named_async::<Value, _>("b", |_, middle| {
                                Box::pin(async move {
                                    middle
                                        .with_dependency_named_async::<Value, _>("c", |v, _| {
                                            Box::pin(ready(*v))
                                        })
                                        .await
                                })
                            })
                            .await
                    })
                }));
                assert!(chain.as_mut().poll(&mut cx).is_pending());
                assert_eq!(c.load().unwrap().unwrap().queued, 1);
                if cancel {
                    drop(chain);
                    assert_eq!(reverse.as_mut().poll(&mut cx), Poll::Ready(Ok(1)));
                } else {
                    assert_eq!(
                        reverse.as_mut().poll(&mut cx),
                        Poll::Ready(Err(CallError::Scheduling(ScheduleError::WouldDeadlock)))
                    );
                    assert_eq!(chain.as_mut().poll(&mut cx), Poll::Ready(Ok(Ok(Ok(1)))));
                }
                for h in [&a, &b, &c] {
                    idle(h);
                }
            }
        }
    }
}

#[test]
fn paired_clients_require_the_same_named_provider_and_do_not_retarget_siblings() {
    use kernel::{ClientService, ComponentSelection, ServiceProxy};

    struct Companion;
    impl Service for Companion {
        type Api = ();
        const ID: ServiceId = ServiceId {
            name: "companion",
            major: 1,
        };
    }
    impl ClientService for Companion {
        type Client<'a> = ServiceProxy<'a, Self>;
        fn client(proxy: ServiceProxy<'_, Self>) -> Self::Client<'_> {
            proxy
        }
    }
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("pair")
            .provide_named::<Companion>("pair", 0)
            .provide_named::<Companion>("split", 0)
            .provide_named::<Companion>("other", 0)
            .provide_named::<Value>("pair", 0),
        |ctx| {
            ctx.provide_named::<Companion>("pair", Box::new(()))?;
            ctx.provide_named::<Companion>("split", Box::new(()))?;
            ctx.provide_named::<Companion>("other", Box::new(()))?;
            ctx.provide_named::<Value>("pair", Box::new(7))
        },
    )
    .unwrap();
    b.register(
        Manifest::new("unrelated").provide_named::<Value>("split", 0),
        |ctx| ctx.provide_named::<Value>("split", Box::new(8)),
    )
    .unwrap();
    b.register(
        Manifest::new("caller")
            .provide::<Value>(0)
            .inject_named::<Companion>("pair", 0)
            .inject_named::<Companion>("split", 0)
            .inject_named::<Companion>("other", 0)
            .inject_named::<Value>("pair", 0)
            .inject_named::<Value>("split", 0)
            .inject_named::<Value>("other", 0),
        |ctx| ctx.provide::<Value>(Box::new(0)),
    )
    .unwrap();
    let k = b.build();
    k.set_target(
        "s",
        Target::new(&[
            ComponentSelection::new("pair"),
            ComponentSelection::new("unrelated"),
            ComponentSelection::new("caller").bind_dependency::<Value>(Some("other"), Some("pair")),
        ]),
    )
    .unwrap();
    k.service::<Value>("s")
        .unwrap()
        .call(|_, ctx| {
            let a = ctx.paired_client::<Value, Companion>("pair", 1_u8).unwrap();
            let b = ctx.paired_client::<Value, Companion>("pair", 2_u8).unwrap();
            let plain = ctx.get_named::<Value>("pair").unwrap().unwrap();
            let read = |proxy: &ServiceProxy<'_, Value>| {
                proxy
                    .invoke(|v, call| {
                        assert_eq!(*v, 7);
                        call.call_attachment::<u8>().copied()
                    })
                    .unwrap()
            };
            assert_eq!((read(&a), read(&plain), read(&b)), (Some(1), None, Some(2)));
            for name in ["split", "other", "undeclared"] {
                assert!(ctx.paired_client::<Value, Companion>(name, 3_u8).is_err());
            }
        })
        .unwrap();
}

#[cfg(feature = "scheduling")]
#[test]
fn checking_a_binding_does_not_pin_it_or_follow_a_reused_name() {
    let mut builder = KernelBuilder::new();
    for id in ["first", "second"] {
        builder
            .register(
                Manifest::new(id).provide_named::<Value>("input", 0),
                |ctx| ctx.provide_named::<Value>("input", Box::new(1)),
            )
            .unwrap();
    }
    builder
        .register(Manifest::new("other"), |_| Ok(()))
        .unwrap();
    let kernel = builder.build();
    let choose = |names| kernel.set_target("s", Target::from_ids(names)).unwrap();
    choose(&["first"]);
    let old = kernel.service_named::<Value>("s", "input").unwrap();
    assert!(old.is_current());
    choose(&["first", "other"]);
    assert!(old.is_current());
    choose(&["second"]);
    assert!(!old.is_current());
    choose(&[]);
    choose(&["first"]);
    assert!(!old.is_current());
    assert!(
        kernel
            .service_named::<Value>("s", "input")
            .unwrap()
            .is_current()
    );
}
