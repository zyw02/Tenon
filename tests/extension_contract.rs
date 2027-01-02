//! Public contract for plugin-owned assembly, access, interception and activation.
use kernel::{
    CallError, ComponentBatch, ComponentSelection, Kernel, KernelBuilder, Manifest, PrepareError,
    ReconcileError, Service, ServiceId, Target,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Port;
impl Service for Port {
    const ID: ServiceId = ServiceId {
        name: "extension.port",
        major: 1,
    };
    type Api = kernel::PluginControl;
}

fn revision(k: &Kernel, id: &str) -> Option<u64> {
    k.registry("app")
        .unwrap()
        .components
        .iter()
        .find(|c| c.component == id)
        .map(|c| c.activation_revision)
}

fn health(k: &Kernel, available: &[&str]) {
    let obs = k
        .begin_availability_observation(&k.registry("app").unwrap())
        .unwrap();
    k.report_availability(obs, available).unwrap();
}

fn set(k: &Kernel, parent: &'static str, child: &str, active: bool) -> Result<u64, ReconcileError> {
    k.service_named::<Port>("app", parent)
        .unwrap()
        .call(|control, ctx| ctx.set_child(control, child, active))
        .unwrap()
        .map(|r| r.revision)
}

#[test]
fn only_the_current_parent_can_edit_a_child_and_replacement_clears_its_requests() {
    let mut b = KernelBuilder::new();
    b.register_configured::<u8>(
        Manifest::new("root").provides_named::<Port>("root", 0),
        |ctx, _| ctx.publish_named::<Port>("root", Box::new(ctx.control())),
    )
    .unwrap();
    for id in ["peer", "child", "leaf"] {
        b.register(
            Manifest::new(id).provides_named::<Port>(id, 0),
            move |ctx| ctx.publish_named::<Port>(id, Box::new(ctx.control())),
        )
        .unwrap();
    }
    let target = |config: u8| {
        Target::new(&[
            ComponentSelection::configured_value("root", config),
            ComponentSelection::new("peer"),
        ])
        .allow_child("root", ComponentSelection::new("child"))
        .allow_child("child", ComponentSelection::new("leaf"))
    };
    let k = b.build();
    k.set_target("app", target(1)).unwrap();
    assert_eq!(revision(&k, "child"), None);
    assert!(set(&k, "peer", "child", true).is_err());
    assert!(set(&k, "root", "leaf", true).is_err());
    assert!(set(&k, "root", "peer", false).is_err());
    let root = k.service_named::<Port>("app", "root").unwrap();
    root.call(|control, old| {
        let revision = old.set_child(control, "child", true).unwrap().revision;
        assert!(matches!(
            old.set_child(control, "child", false),
            Err(ReconcileError::Prepare(PrepareError::StaleRegistry))
        ));
        assert_eq!(set(&k, "root", "child", true).unwrap(), revision);
    })
    .unwrap();
    let r = set(&k, "child", "leaf", true).unwrap();
    assert_eq!(revision(&k, "leaf"), Some(r));
    assert_eq!(k.set_target("app", target(1)).unwrap().revision, r);
    let registry = k.registry("app").unwrap();
    assert_eq!(
        registry
            .components
            .iter()
            .find(|c| c.component == "leaf")
            .unwrap()
            .owner,
        Some("child")
    );
    k.set_target("app", target(2)).unwrap();
    assert!(matches!(root.call(|_, _| ()), Err(CallError::Retired)));
    assert_eq!(revision(&k, "child"), None);
    assert_eq!(revision(&k, "leaf"), None);
    assert_eq!(revision(&k, "peer"), Some(1));
    set(&k, "root", "child", true).unwrap();
    assert_eq!(revision(&k, "leaf"), None);
    set(&k, "root", "child", false).unwrap();
    assert_eq!(revision(&k, "child"), None);
}

#[test]
fn a_local_feature_waits_restarts_and_drains_without_restarting_its_parent() {
    let mut b = KernelBuilder::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    for id in ["root", "feature", "leaf", "sibling"] {
        let m = Manifest::new(id).provides_named::<Port>(id, 0);
        let m = match id {
            "root" => m.mounts("feature").mounts("sibling"),
            "feature" => m.requires_named::<Port>("late", 0).mounts("leaf"),
            _ => m,
        };
        let log = log.clone();
        b.register(m, move |ctx| {
            if id == "feature" {
                ctx.with_dependency_named::<Port, _>("late", |_, _| ())?;
                assert!(
                    ctx.with_dependency_named::<Port, _>("root", |_, _| ())
                        .is_err()
                );
            }
            let closed = log.clone();
            ctx.defer(move |ctx| {
                if id == "feature" {
                    ctx.with_dependency_named::<Port, _>("late", |_, _| ())?;
                }
                closed.lock().unwrap().push(id);
                Ok(())
            });
            ctx.publish_named::<Port>(id, Box::new(ctx.control()))
        })
        .unwrap();
    }
    let k = b.build();
    let target = Target::from_ids(&["root", "late"])
        .allow_child("root", ComponentSelection::new("feature"))
        .allow_child("feature", ComponentSelection::new("leaf"))
        .allow_child("root", ComponentSelection::new("sibling"));
    let report = k.set_target("app", target.clone()).unwrap();
    assert_eq!(report.unregistered, ["late"]);
    assert_eq!(report.suspended.len(), 2);
    assert_eq!(revision(&k, "feature"), None);
    let mut batch = ComponentBatch::new();
    batch
        .register(
            Manifest::new("late").provides_named::<Port>("late", 0),
            |ctx| ctx.publish_named::<Port>("late", Box::new(ctx.control())),
        )
        .unwrap();
    k.register_components(batch).unwrap();
    let first = revision(&k, "leaf").unwrap();
    health(&k, &["root", "feature", "leaf", "sibling"]);
    assert_eq!(&*log.lock().unwrap(), &["leaf", "feature"]);
    assert_eq!(revision(&k, "feature"), None);
    health(&k, &["root", "feature", "leaf", "sibling", "late"]);
    assert!(revision(&k, "leaf").unwrap() > first);
    assert_eq!(revision(&k, "root"), Some(1));
    assert_eq!(revision(&k, "sibling"), Some(1));
    let leaf = k.service_named::<Port>("app", "leaf").unwrap();
    leaf.call(|_, _| {
        k.set_target("app", Target::default()).unwrap();
        assert_eq!(revision(&k, "root"), None);
        assert_eq!(revision(&k, "leaf"), None);
        assert_eq!(log.lock().unwrap().len(), 2);
    })
    .unwrap();
    let report = k.collect_retired(Duration::ZERO);
    assert_eq!(report.pending, 0);
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 6);
    let pos = |id: &str| log.iter().rposition(|s| *s == id).unwrap();
    assert!(pos("leaf") < pos("feature") && pos("feature") < pos("root"));
    assert!(pos("sibling") < pos("root"));
}

#[test]
fn malformed_or_cyclic_ownership_and_failed_mounts_never_replace_a_good_target() {
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("root")
            .provides_named::<Port>("root", 0)
            .uses_optional_named::<Port>("loop", 0),
        |ctx| ctx.publish_named::<Port>("root", Box::new(ctx.control())),
    )
    .unwrap();
    b.register(
        Manifest::new("loop").provides_named::<Port>("loop", 0),
        |ctx| ctx.publish_named::<Port>("loop", Box::new(ctx.control())),
    )
    .unwrap();
    b.register(Manifest::new("bad"), |_| Err("bad child".into()))
        .unwrap();
    b.register(Manifest::new("unapproved").mounts("bad"), |_| Ok(()))
        .unwrap();
    let k = b.build();
    let target = Target::from_ids(&["root"])
        .allow_child("root", ComponentSelection::new("loop"))
        .allow_child("root", ComponentSelection::new("bad"));
    k.set_target("app", target).unwrap();
    assert!(set(&k, "root", "bad", true).is_err());
    assert!(set(&k, "root", "loop", true).is_err());
    assert!(
        k.set_target("app", Target::from_ids(&["unapproved"]))
            .is_err()
    );
    assert!(
        k.set_target(
            "app",
            Target::default()
                .allow_child("bad", ComponentSelection::new("loop"))
                .allow_child("loop", ComponentSelection::new("bad"))
        )
        .is_err()
    );
    assert_eq!(k.registry("app").unwrap().revision(), 1);
    assert!(
        k.target_report("app")
            .unwrap()
            .requested_children
            .is_empty()
    );
}

#[test]
fn disabling_a_waiting_child_prevents_late_resurrection() {
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("root")
            .mounts("late")
            .provides_named::<Port>("root", 0),
        |ctx| ctx.publish_named::<Port>("root", Box::new(ctx.control())),
    )
    .unwrap();
    let k = b.build();
    let target = Target::from_ids(&["root"]).allow_child("root", ComponentSelection::new("late"));
    assert_eq!(
        k.set_target("app", target.clone()).unwrap().unregistered,
        ["late"]
    );
    let r = set(&k, "root", "late", false).unwrap();
    let mut batch = ComponentBatch::new();
    batch.register(Manifest::new("late"), |_| Ok(())).unwrap();
    k.register_components(batch).unwrap();
    assert_eq!(k.set_target("app", target).unwrap().revision, r);
    assert_eq!(revision(&k, "late"), None);
    set(&k, "root", "late", true).unwrap();
    assert!(revision(&k, "late").is_some());
}

struct Policy;
impl kernel::Setting for Policy {
    type Value = String;
    fn merge(values: &[&String]) -> String {
        values
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("/")
    }
}
impl kernel::ServicePolicy for Policy {
    type Service = Port;
}

fn intercepted(ctx: &kernel::CallContext<'_>, key: &'static str) -> String {
    ctx.with_dependency_named::<Port, _>(key, |_, called| {
        assert!(called.caller().unwrap().same_instance(ctx.plugin()));
        called.interception::<Policy>().unwrap()
    })
    .unwrap()
}

fn policy_target(a: &str) -> Target {
    Target::new(&[
        ComponentSelection::new("a")
            .bind_dependency::<Port>(Some("alias"), Some("source"))
            .bind_group::<Port>("group", &[Some("source")]),
        ComponentSelection::new("b"),
        ComponentSelection::new("source"),
    ])
    .intercept::<Policy>(Some("source"), "scope".to_owned())
    .intercept_for::<Policy>("a", Some("alias"), a.to_owned())
    .intercept_for::<Policy>("a", Some("group"), "group".to_owned())
    .intercept_for::<Policy>("b", Some("source"), "b".to_owned())
}

#[test]
fn policy_follows_the_declared_edge_across_routing_groups_and_live_updates() {
    let mut b = KernelBuilder::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    b.register(
        Manifest::new("source").provides_named::<Port>("source", 0),
        |ctx| ctx.publish_named::<Port>("source", Box::new(ctx.control())),
    )
    .unwrap();
    for id in ["a", "b"] {
        let seen = seen.clone();
        let mut manifest = Manifest::new(id)
            .provides_named::<Port>(id, 0)
            .requires_named::<Port>("source", 0);
        if id == "a" {
            manifest = manifest
                .requires_named::<Port>("alias", 0)
                .uses_group::<Port>("group", 0);
        }
        b.register(manifest, move |ctx| {
            let key = if id == "a" { "alias" } else { "source" };
            seen.lock()
                .unwrap()
                .push(ctx.with_dependency_named::<Port, _>(key, |_, called| {
                    assert_eq!(called.caller().unwrap().component(), id);
                    called.interception::<Policy>().unwrap()
                })?);
            let log = seen.clone();
            ctx.defer(move |ctx| {
                log.lock()
                    .unwrap()
                    .push(format!("close {}", intercepted(&ctx, key)));
                Ok(())
            });
            ctx.publish_named::<Port>(id, Box::new(ctx.control()))
        })
        .unwrap();
    }
    let k = b.build();
    let r = k
        .set_target("app", policy_target("first"))
        .unwrap()
        .revision;
    assert_eq!(
        r,
        k.set_target("app", policy_target("first"))
            .unwrap()
            .revision
    );
    assert_eq!(&*seen.lock().unwrap(), &["scope/first", "scope/b"]);
    let source = k.service_named::<Port>("app", "source").unwrap();
    let a = k.service_named::<Port>("app", "a").unwrap();
    let b = k.service_named::<Port>("app", "b").unwrap();
    a.call(|_, ctx| {
        assert_eq!(intercepted(&ctx, "source"), "scope");
        assert_eq!(intercepted(&ctx, "alias"), "scope/first");
        let member = ctx
            .dependency_group::<Port>("group")
            .unwrap()
            .next()
            .unwrap();
        k.set_target("app", policy_target("next")).unwrap();
        assert_eq!(
            member
                .call(|_, c| c.interception::<Policy>().unwrap())
                .unwrap(),
            "scope/group"
        );
        assert_eq!(intercepted(&ctx, "alias"), "scope/first");
        assert_eq!(b.call(|_, c| intercepted(&c, "source")).unwrap(), "scope/b");
        assert_eq!(
            k.service_named::<Port>("app", "a")
                .unwrap()
                .call(|_, c| intercepted(&c, "alias"))
                .unwrap(),
            "scope/next"
        );
    })
    .unwrap();
    assert_eq!(a.call(|_, _| ()), Err(CallError::Retired));
    assert_eq!(
        source
            .call(|_, c| {
                assert!(c.caller().is_none());
                c.interception::<Policy>().unwrap()
            })
            .unwrap(),
        "scope"
    );
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
    assert_eq!(
        &*seen.lock().unwrap(),
        &["scope/first", "scope/b", "scope/next", "close scope/first"]
    );
    assert!(
        k.set_target(
            "app",
            policy_target("next").intercept_for::<Policy>("a", Some("undeclared"), "denied".into())
        )
        .is_err()
    );
}

#[test]
fn inherited_calls_keep_caller_policy_without_leaking_it_to_nested_dependencies() {
    let mut b = KernelBuilder::new();
    for (id, dep) in [
        ("source", None),
        ("middle", Some("source")),
        ("end", Some("middle")),
    ] {
        let mut m = Manifest::new(id).provides_named::<Port>(id, 0);
        if let Some(dep) = dep {
            m = m.requires_named::<Port>(dep, 0);
        }
        b.register(m, move |ctx| {
            ctx.publish_named::<Port>(id, Box::new(ctx.control()))
        })
        .unwrap();
    }
    let k = b.build();
    let root = |layer: &str| {
        Target::from_ids(&["source", "middle"])
            .intercept::<Policy>(Some("middle"), layer.to_owned())
            .intercept::<Policy>(Some("source"), "inside".to_owned())
            .intercept_for::<Policy>("middle", Some("source"), "server".to_owned())
    };
    k.set_target("base", root("root")).unwrap();
    let child = Target::from_ids(&["end"])
        .inherit(&k.registry("base").unwrap())
        .intercept::<Policy>(Some("middle"), "app".to_owned())
        .intercept::<Policy>(Some("source"), "must-not-leak".to_owned())
        .intercept_for::<Policy>("end", Some("middle"), "client".to_owned());
    k.set_target("app", child.clone()).unwrap();
    let read = |c: &kernel::CallContext<'_>| {
        c.with_dependency_named::<Port, _>("middle", |_, mid| {
            assert_eq!(mid.caller().unwrap().component(), "end");
            assert_eq!(mid.plugin().scope(), "base");
            assert_eq!(intercepted(&mid, "source"), "inside/server");
            mid.interception::<Policy>().unwrap()
        })
        .unwrap()
    };
    let current = || {
        k.service_named::<Port>("app", "end")
            .unwrap()
            .call(|_, c| read(&c))
            .unwrap()
    };
    assert_eq!(current(), "root/app/client");
    k.set_target("base", root("new")).unwrap();
    assert_eq!(current(), "new/app/client");
    k.set_target("app", child.isolate_interception::<Policy>(Some("middle")))
        .unwrap();
    assert_eq!(current(), "app/client");
    assert_eq!(
        k.service_named::<Port>("base", "middle")
            .unwrap()
            .call(|_, c| c.interception::<Policy>().unwrap())
            .unwrap(),
        "new"
    );
}

#[test]
fn revoked_caller_loses_healthy_dependencies_including_previously_obtained_members() {
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("good").provides_named::<Port>("good", 0),
        |ctx| ctx.publish_named::<Port>("good", Box::new(ctx.control())),
    )
    .unwrap();
    b.register(
        Manifest::new("client")
            .provides_named::<Port>("client", 0)
            .requires_named::<Port>("good", 0)
            .uses_group::<Port>("grp", 0),
        |ctx| ctx.publish_named::<Port>("client", Box::new(ctx.control())),
    )
    .unwrap();
    let k = b.build();
    k.set_target(
        "app",
        Target::new(&[
            ComponentSelection::new("good"),
            ComponentSelection::new("client").bind_group::<Port>("grp", &[Some("good")]),
        ]),
    )
    .unwrap();
    k.service_named::<Port>("app", "client")
        .unwrap()
        .call(|_, ctx| {
            assert!(
                ctx.with_dependency_named::<Port, _>("grp", |_, _| ())
                    .is_err()
            );
            assert!(ctx.dependency_group::<Port>("good").is_err());
            let member = ctx.dependency_group::<Port>("grp").unwrap().next().unwrap();
            assert!(member.call(|_, _| ()).is_ok());
            health(&k, &["good"]);
            assert_eq!(member.call(|_, _| ()), Err(CallError::Withdrawn("client")));
            assert_eq!(
                ctx.with_dependency_named::<Port, _>("good", |_, _| ()),
                Err(CallError::Withdrawn("client"))
            );
        })
        .unwrap();
    assert!(k.service_named::<Port>("app", "good").is_some());
}

#[test]
fn early_effect_disposal_is_instance_local_and_races_only_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let runs = Arc::new(AtomicUsize::new(0));
    let mut b = KernelBuilder::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let count = runs.clone();
    b.register(Manifest::new("client").provides::<Port>(0), move |ctx| {
        let count = count.clone();
        tx.send(ctx.effect(|| {
            Ok(move || {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })?)?;
        ctx.publish::<Port>(Box::new(ctx.control()))
    })
    .unwrap();
    let k = b.build();
    let target = Target::from_ids(&["client"]);
    k.set_target("app", target.clone()).unwrap();
    let token = rx.recv().unwrap();
    k.set_target("peer", target).unwrap();
    let client = k.service::<Port>("app").unwrap();
    assert!(
        k.service::<Port>("peer")
            .unwrap()
            .call(|_, c| token.dispose(&c))
            .unwrap()
            .is_err()
    );
    let completed = std::thread::scope(|s| {
        let workers: Vec<_> = (0..12)
            .map(|_| s.spawn(|| client.call(|_, c| token.dispose(&c).unwrap()).unwrap()))
            .collect();
        workers
            .into_iter()
            .map(|t| usize::from(t.join().unwrap()))
            .sum::<usize>()
    });
    assert_eq!(completed, 1);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let count = runs.clone();
    client
        .call(|control, ctx| {
            ctx.effect(control, || {
                Ok(move || {
                    count.fetch_add(10, Ordering::SeqCst);
                    Ok(())
                })
            })
            .unwrap();
            k.set_target("app", Target::default()).unwrap();
            // A previously admitted call can finish but cannot install fresh work.
            assert!(ctx.effect(control, || Ok(|| Ok(()))).is_err());
            assert_eq!(runs.load(Ordering::SeqCst), 1);
        })
        .unwrap();
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
    assert_eq!(runs.load(Ordering::SeqCst), 11);
    k.set_target("peer", Target::default()).unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 12);
}

#[test]
fn an_effect_installation_finishing_after_a_swap_is_still_reclaimed() {
    let mut b = KernelBuilder::new();
    b.register(Manifest::new("client").provides::<Port>(0), |ctx| {
        ctx.publish::<Port>(Box::new(ctx.control()))
    })
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["client"])).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let trace = log.clone();
    let client = k.service::<Port>("app").unwrap();
    client
        .call(|control, ctx| {
            ctx.effect(control, || {
                k.set_target("app", Target::default()).unwrap();
                trace.lock().unwrap().push("registered");
                Ok(move || {
                    trace.lock().unwrap().push("cleaned");
                    Ok(())
                })
            })
            .unwrap();
            assert_eq!(&*log.lock().unwrap(), &["registered"]);
        })
        .unwrap();
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
    assert_eq!(&*log.lock().unwrap(), &["registered", "cleaned"]);
}

#[test]
fn failed_early_disposal_keeps_the_exclusive_lease_quarantined_without_retry() {
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("owner")
            .reserves_exclusively("lease")
            .provides::<Port>(0),
        |ctx| ctx.publish::<Port>(Box::new(ctx.control())),
    )
    .unwrap();
    let k = b.build();
    let target = Target::from_ids(&["owner"]);
    k.set_target("app", target.clone()).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let trace = log.clone();
    k.service::<Port>("app")
        .unwrap()
        .call(|control, ctx| {
            let key = ctx
                .effect(control, || {
                    Ok(move || {
                        trace.lock().unwrap().push("failed");
                        Err("release failed".into())
                    })
                })
                .unwrap();
            assert!(key.dispose(&ctx).is_err());
            assert!(key.dispose(&ctx).is_err());
        })
        .unwrap();
    assert!(matches!(
        k.set_target("app", Target::default()),
        Err(ReconcileError::Reclamation {
            published: true,
            ..
        })
    ));
    assert_eq!(&*log.lock().unwrap(), &["failed"]);
    assert!(k.set_target("peer", target.clone()).is_err());
    assert!(k.release_failed_resource(k.exclusive_resource_failure("lease").unwrap()));
    k.set_target("peer", target).unwrap();
}

#[test]
fn a_suspended_child_activation_cannot_resume_or_publish_after_the_owner_is_replaced() {
    use std::task::{Context, Poll, Waker};
    let mut b = KernelBuilder::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    b.register_configured::<u8>(Manifest::new("owner").provides::<Port>(0), |ctx, _| {
        ctx.publish::<Port>(Box::new(ctx.control()))
    })
    .unwrap();
    let trace = log.clone();
    b.register_async(
        Manifest::new("async").provides_named::<Port>("child", 0),
        move |ctx| {
            let log = trace.clone();
            Box::pin(async move {
                ctx.publish_named::<Port>("child", Box::new(ctx.control()))?;
                for number in [1u8, 2] {
                    let log = log.clone();
                    ctx.effect(|| {
                        Ok(move || {
                            log.lock().unwrap().push(number);
                            Ok(())
                        })
                    })?;
                }
                let mut first = true;
                std::future::poll_fn(|_| {
                    if std::mem::take(&mut first) {
                        Poll::Pending
                    } else {
                        log.lock().unwrap().push(99);
                        Poll::Ready(())
                    }
                })
                .await;
                Ok(())
            })
        },
    )
    .unwrap();
    let k = b.build();
    let target = |v: u8| {
        Target::new(&[ComponentSelection::configured_value("owner", v)])
            .allow_child("owner", ComponentSelection::new("async"))
    };
    k.set_target("app", target(1)).unwrap();
    let handle = k.service::<Port>("app").unwrap();
    let mut change = std::pin::pin!(handle.call_async(|control, c| Box::pin(async move {
        c.set_child_async(control, "async", true).await
    })));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(change.as_mut().poll(&mut cx).is_pending());
    assert!(k.service_named::<Port>("app", "child").is_none());
    k.set_target("app", target(2)).unwrap();
    assert!(matches!(
        change.as_mut().poll(&mut cx),
        Poll::Ready(Ok(Err(ReconcileError::Prepare(PrepareError::Stale { .. }))))
    ));
    assert_eq!(&*log.lock().unwrap(), &[2, 1]);
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
    assert!(k.service_named::<Port>("app", "child").is_none());
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 1);
}

#[test]
fn a_borrowed_provider_context_grants_no_control_over_its_owner() {
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("parent").provides_named::<Port>("parent", 0),
        |ctx| ctx.publish_named::<Port>("parent", Box::new(ctx.control())),
    )
    .unwrap();
    b.register(
        Manifest::new("other")
            .provides_named::<Port>("other", 0)
            .requires_named::<Port>("parent", 0),
        |ctx| ctx.publish_named::<Port>("other", Box::new(ctx.control())),
    )
    .unwrap();
    b.register(Manifest::new("child"), |_| Ok(())).unwrap();
    let k = b.build();
    let target = Target::from_ids(&["parent", "other"])
        .allow_child("parent", ComponentSelection::new("child"));
    k.set_target("app", target.clone()).unwrap();
    let other = k.service_named::<Port>("app", "other").unwrap();
    other
        .call(|other_control, ctx| {
            ctx.with_dependency_named::<Port, _>("parent", |_, provider| {
                assert!(provider.set_child(other_control, "child", true).is_err());
                assert!(provider.effect(other_control, || Ok(|| Ok(()))).is_err());
            })
            .unwrap();
        })
        .unwrap();
    let previous = k
        .service_named::<Port>("app", "parent")
        .unwrap()
        .call(|control, _| control.clone())
        .unwrap();
    k.set_target("app", Target::default()).unwrap();
    k.set_target("app", target).unwrap();
    k.service_named::<Port>("app", "parent")
        .unwrap()
        .call(|_, ctx| assert!(ctx.set_child(&previous, "child", true).is_err()))
        .unwrap();
    assert!(revision(&k, "child").is_none());
}

#[test]
fn parent_withdrawal_cascades_through_owner_edges_without_service_imports() {
    let mut b = KernelBuilder::new();
    for (id, child) in [
        ("p", Some("c")),
        ("c", Some("g")),
        ("g", None),
        ("peer", None),
    ] {
        let m = Manifest::new(id).provides_named::<Port>(id, 0);
        let m = if let Some(c) = child { m.mounts(c) } else { m };
        b.register(m, move |ctx| {
            ctx.publish_named::<Port>(id, Box::new(ctx.control()))
        })
        .unwrap();
    }
    let k = b.build();
    k.set_target(
        "app",
        Target::from_ids(&["p", "peer"])
            .allow_child("p", ComponentSelection::new("c"))
            .allow_child("c", ComponentSelection::new("g")),
    )
    .unwrap();
    let old = k.service_named::<Port>("app", "g").unwrap();
    health(&k, &["c", "g", "peer"]);
    for id in ["p", "c", "g"] {
        assert_eq!(revision(&k, id), None);
    }
    assert_eq!(revision(&k, "peer"), Some(1));
    health(&k, &["p", "c", "g", "peer"]);
    let new = revision(&k, "p").unwrap();
    assert!(new > 1);
    assert_eq!(revision(&k, "c"), Some(new));
    assert_eq!(revision(&k, "g"), Some(new));
    assert!(old.call(|_, _| ()).is_err());
}

#[test]
fn an_extended_preview_cannot_be_flattened_or_change_the_host_roots() {
    let mut b = KernelBuilder::new();
    b.register(Manifest::new("root").mounts("child"), |_| Ok(()))
        .unwrap();
    b.register(Manifest::new("child").requires::<Port>(0), |_| Ok(()))
        .unwrap();
    let k = b.build();
    k.open_scope("app", Default::default()).unwrap();
    let base = k.registry("app").unwrap();
    let roots = [ComponentSelection::new("root")];
    assert!(
        k.preview_extended_at(&base, &roots, |_| Target::default())
            .is_err()
    );
    let preview = k
        .preview_extended_at(&base, &roots, |t| {
            t.allow_child("root", ComponentSelection::new("child"))
        })
        .unwrap();
    assert_eq!(preview.plan().startup_order(), &["root"]);
    assert!(matches!(
        k.prepare_preview(preview.clone()),
        Err(PrepareError::InvalidTarget(_))
    ));
    let stale = preview.clone();
    k.commit_target_preview(preview).unwrap();
    assert!(k.commit_target_preview(stale).is_err());
    let r = k.target_report("app").unwrap();
    assert_eq!(r.requested_children["child"], "root");
    assert_eq!(r.suspended[0].component, "child");
}

#[test]
fn an_unused_grant_does_not_invalidate_private_activation_or_start_a_child() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};
    let mut b = KernelBuilder::new();
    let count = Arc::new(AtomicUsize::new(0));
    let starts = count.clone();
    b.register_async(Manifest::new("root"), move |_| {
        starts.fetch_add(1, Ordering::SeqCst);
        let mut wait = true;
        Box::pin(std::future::poll_fn(move |_| {
            if std::mem::take(&mut wait) {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }))
    })
    .unwrap();
    let k = b.build();
    let t = Target::from_ids(&["root"]).allow_child("root", ComponentSelection::new("unused"));
    let mut startup = std::pin::pin!(k.set_target_async("app", t));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(startup.as_mut().poll(&mut cx).is_pending());
    let mut batch = ComponentBatch::new();
    batch
        .register(Manifest::new("unused"), |_| panic!("inactive child"))
        .unwrap();
    k.register_components(batch).unwrap();
    assert!(matches!(startup.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(k.scope_usage("app").unwrap().component_instances, 1);
    assert_eq!(revision(&k, "unused"), None);
}

#[test]
fn an_automatic_child_request_is_idempotent_and_requires_a_delegated_target() {
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("root")
            .mounts("child")
            .provides_named::<Port>("root", 0),
        |ctx| ctx.publish_named::<Port>("root", Box::new(ctx.control())),
    )
    .unwrap();
    b.register(Manifest::new("child"), |_| Ok(())).unwrap();
    let k = b.build();
    assert_eq!(
        k.plan(&["root"]).unwrap_err(),
        kernel::AssemblyError::NeedsChildGrants("root")
    );
    let r = k
        .set_target(
            "app",
            Target::from_ids(&["root"]).allow_child("root", ComponentSelection::new("child")),
        )
        .unwrap()
        .revision;
    assert_eq!(set(&k, "root", "child", true).unwrap(), r);
    assert_eq!(revision(&k, "root"), Some(r));
    assert_eq!(revision(&k, "child"), Some(r));
}

#[test]
fn every_four_plugin_ownership_graph_agrees_with_independent_parent_walks() {
    // Each position is a root or names one of four owners. Include self-loops,
    // disconnected cycles, multiple roots and parents after their children.
    const IDS: [&str; 4] = ["d", "b", "a", "c"];
    let mut accepted = 0;
    let mut cases = 0;
    for n in 0..625usize {
        let parents: [usize; 4] = std::array::from_fn(|i| (n / 5usize.pow(i as u32)) % 5);
        let valid = (0..4).all(|mut i| {
            for _ in 0..4 {
                i = parents[i];
                if i == 4 {
                    return true;
                }
            }
            false
        });
        let roots: Vec<_> = (0..4)
            .filter(|&i| parents[i] == 4)
            .map(|i| IDS[i])
            .collect();
        let mut target = Target::from_ids(&roots);
        for (i, &parent) in parents.iter().enumerate().rev() {
            if parent != 4 {
                target = target.allow_child(IDS[parent], ComponentSelection::new(IDS[i]));
            }
        }
        if !valid {
            assert!(
                KernelBuilder::new()
                    .build()
                    .set_target("app", target)
                    .is_err()
            );
            continue;
        }
        accepted += 1;
        // Every subset of the granted edges, then every availability report.
        for requests in 0..16u8 {
            if (0..4).any(|i| parents[i] == 4 && requests & (1 << i) != 0) {
                continue;
            }
            let mut builder = KernelBuilder::new();
            for (p, &name) in IDS.iter().enumerate() {
                let mut m = Manifest::new(name);
                for i in 0..4 {
                    if parents[i] == p && requests & (1 << i) != 0 {
                        m = m.mounts(IDS[i]);
                    }
                }
                builder.register(m, |_| Ok(())).unwrap();
            }
            let k = builder.build();
            k.set_target("app", target.clone()).unwrap();
            for mask in 0..16u8 {
                let available: Vec<_> = (0..4)
                    .filter(|i| mask & (1 << i) != 0)
                    .map(|i| IDS[i])
                    .collect();
                health(&k, &available);
                let current = k.registry("app").unwrap();
                let usage = k.scope_usage("app").unwrap();
                assert_eq!(usage.component_instances, current.components.len());
                assert_eq!((usage.preparations, usage.retirements), (0, 0));
                for (i, &name) in IDS.iter().enumerate() {
                    let mut at = i;
                    let expected = loop {
                        if mask & (1 << at) == 0 {
                            break false;
                        }
                        if parents[at] == 4 {
                            break true;
                        }
                        if requests & (1 << at) == 0 {
                            break false;
                        }
                        at = parents[at];
                    };
                    let active = current.components.iter().find(|c| c.component == name);
                    assert_eq!(
                        active.is_some(),
                        expected,
                        "{parents:?} {requests} {mask} {name}"
                    );
                    if let Some(active) = active {
                        assert_eq!(active.owner, IDS.get(parents[i]).copied());
                        assert_eq!(active.state, kernel::ComponentState::Active);
                    }
                }
                cases += 1;
            }
        }
    }
    assert_eq!(accepted, 125);
    // Sum a weight of two per non-root edge over all four-node forests.
    assert_eq!(cases, 9usize.pow(3) * 16);
}

#[test]
fn a_replaced_owner_cannot_block_its_successors_plan_with_an_obsolete_child() {
    let mut b = KernelBuilder::new();
    b.register_configured::<u8>(
        Manifest::new("root").provides_named::<Port>("root", 0),
        |ctx, _| ctx.publish_named::<Port>("root", Box::new(ctx.control())),
    )
    .unwrap();
    for id in ["feature", "replacement"] {
        b.register(Manifest::new(id).provides::<Port>(0), |ctx| {
            ctx.publish::<Port>(Box::new(ctx.control()))
        })
        .unwrap();
    }
    let k = b.build();
    let target = |version: u8, replace| {
        let mut choices = vec![ComponentSelection::configured_value("root", version)];
        if replace {
            choices.push(ComponentSelection::new("replacement"));
        }
        Target::new(&choices).allow_child("root", ComponentSelection::new("feature"))
    };
    k.set_target("app", target(1, false)).unwrap();
    set(&k, "root", "feature", true).unwrap();
    // A real conflict with a surviving owner's request must still fail.
    assert!(k.set_target("app", target(1, true)).is_err());
    assert_eq!(revision(&k, "feature"), Some(2));
    // The successor has made no such request. It can use the same address.
    let report = k.set_target("app", target(2, true)).unwrap();
    assert!(report.requested_children.is_empty());
    assert_eq!(revision(&k, "feature"), None);
    assert_eq!(revision(&k, "replacement"), Some(report.revision));
}

#[test]
fn repeated_intercepts_on_one_import_preserve_every_layer_in_order() {
    let mut b = KernelBuilder::new();
    b.register(Manifest::new("detail"), |_| Ok(())).unwrap();
    for id in ["source", "reader"] {
        let mut m = Manifest::new(id).provides_named::<Port>(id, 0);
        if id == "reader" {
            m = m.requires_named::<Port>("source", 0);
        }
        b.register(m, move |ctx| {
            ctx.publish_named::<Port>(id, Box::new(ctx.control()))
        })
        .unwrap();
    }
    let k = b.build();
    let target = |first: &str| {
        Target::from_ids(&["reader", "source"])
            .allow_child("reader", ComponentSelection::new("detail"))
            .intercept::<Policy>(Some("source"), first.to_owned())
            .intercept::<Policy>(Some("source"), "inner".into())
            .intercept_for::<Policy>("reader", Some("source"), "shared".into())
            .intercept_for::<Policy>("reader", Some("source"), "last".into())
    };
    let read = || {
        k.service_named::<Port>("app", "reader")
            .unwrap()
            .call(|_, c| intercepted(&c, "source"))
            .unwrap()
    };
    k.set_target("app", target("outer")).unwrap();
    assert_eq!(read(), "outer/inner/shared/last");
    assert_eq!(k.set_target("app", target("outer")).unwrap().revision, 1);
    assert_eq!(set(&k, "reader", "detail", true).unwrap(), 2);
    assert_eq!(revision(&k, "detail"), Some(2));
    assert_eq!(k.set_target("app", target("new")).unwrap().revision, 3);
    assert_eq!(read(), "new/inner/shared/last");
    assert_eq!(revision(&k, "source"), Some(1));
    assert_eq!(revision(&k, "reader"), Some(3));
    assert_eq!(revision(&k, "detail"), None);
}

#[test]
fn simultaneous_sibling_edits_cannot_overwrite_a_published_request() {
    use std::sync::Barrier;
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("root").provides_named::<Port>("root", 0),
        |ctx| ctx.publish_named::<Port>("root", Box::new(ctx.control())),
    )
    .unwrap();
    for id in ["alpha", "beta"] {
        b.register(Manifest::new(id), |_| Ok(())).unwrap();
    }
    let k = b.build();
    let target = Target::from_ids(&["root"])
        .allow_child("root", ComponentSelection::new("alpha"))
        .allow_child("root", ComponentSelection::new("beta"));
    k.set_target("app", target).unwrap();
    let start = Barrier::new(2);
    let edit = |id: &'static str| {
        k.service_named::<Port>("app", "root")
            .unwrap()
            .call(|control, c| {
                start.wait();
                (id, c.set_child(control, id, true))
            })
            .unwrap()
    };
    let [first, second] = std::thread::scope(|scope| {
        let a = scope.spawn(|| edit("alpha"));
        let b = scope.spawn(|| edit("beta"));
        [a.join().unwrap(), b.join().unwrap()]
    });
    let (winning, losing) = if first.1.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(winning.1.unwrap().revision, 2);
    assert!(losing.1.is_err());
    assert_eq!(revision(&k, winning.0), Some(2));
    assert_eq!(revision(&k, losing.0), None);
    assert_eq!(set(&k, "root", losing.0, true).unwrap(), 3);
    assert_eq!(revision(&k, winning.0), Some(2));
    assert_eq!(revision(&k, losing.0), Some(3));
    assert_eq!(revision(&k, "root"), Some(1));
    assert_eq!(k.target_report("app").unwrap().requested_children.len(), 2);
}

// One public-API trace crosses all eleven project requirements. Compare only
// observable state, never revision numbers between different histories.
#[test]
fn all_eleven_hold_across_a_partial_start_a_replacement_and_a_withdrawal() {
    let mut b = KernelBuilder::new();
    let live = Arc::new(Mutex::new(std::collections::BTreeMap::<&str, i32>::new()));
    for id in ["provider", "owner", "sibling", "feature", "leaf", "broken"] {
        let mut m = Manifest::new(id).provides_named::<Port>(id, 0);
        if id == "feature" {
            m = m.requires_named::<Port>("provider", 0).mounts("leaf");
        }
        let live = live.clone();
        b.register(m, move |ctx| {
            let instances = live.clone();
            ctx.effect(|| {
                *instances.lock().unwrap().entry(id).or_default() += 1;
                Ok(move || {
                    *instances.lock().unwrap().get_mut(id).unwrap() -= 1;
                    Ok(())
                })
            })?;
            ctx.publish_named::<Port>(id, Box::new(ctx.control()))?;
            if id == "broken" {
                return Err("abort after private registration".into());
            }
            Ok(())
        })
        .unwrap();
    }
    let k = b.build();
    let count = |id: &str| live.lock().unwrap().get(id).copied().unwrap_or_default();
    k.set_target(
        "base",
        Target::from_ids(&["provider"]).intercept::<Policy>(Some("provider"), "common".into()),
    )
    .unwrap();
    let base = k.registry("base").unwrap();
    let target = |rule: &str| {
        Target::from_ids(&["owner", "sibling"])
            .inherit(&base)
            .allow_child("owner", ComponentSelection::new("feature"))
            .allow_child("feature", ComponentSelection::new("leaf"))
            .allow_child("feature", ComponentSelection::new("broken"))
            .intercept_for::<Policy>("feature", Some("provider"), rule.to_owned())
    };
    // Request a subtree behind an isolation boundary. It must stay dormant.
    k.set_target("app", target("old").isolate::<Port>(Some("provider")))
        .unwrap();
    set(&k, "owner", "feature", true).unwrap();
    assert_eq!(k.target_report("app").unwrap().suspended.len(), 2);
    assert_eq!(
        (count("owner"), count("sibling"), count("feature")),
        (1, 1, 0)
    );
    assert!(k.service_named::<Port>("base", "provider").is_some());
    k.set_target("app", target("old")).unwrap();
    let before = k.registry("app").unwrap();
    let f = k.service_named::<Port>("app", "feature").unwrap();
    f.call(|control, c| {
        assert_eq!(intercepted(&c, "provider"), "common/old");
        assert!(
            c.with_dependency_named::<Port, _>("sibling", |_, _| ())
                .is_err()
        );
        // A failed local activation must leave neither a service nor an effect.
        assert!(c.set_child(control, "broken", true).is_err());
        assert_eq!(count("broken"), 0);
        assert!(k.service_named::<Port>("app", "broken").is_none());
        assert_eq!(k.registry("app").unwrap().revision(), before.revision());
        k.set_target("app", target("new")).unwrap();
        assert_eq!(intercepted(&c, "provider"), "common/old");
        assert!(c.set_child(control, "leaf", false).is_err());
        let actual = k
            .service_named::<Port>("app", "feature")
            .unwrap()
            .call(|_, now| intercepted(&now, "provider"))
            .unwrap();
        assert_eq!(actual, "common/new");
        assert_eq!((count("feature"), count("leaf")), (2, 2));
        assert_eq!((count("owner"), count("sibling")), (1, 1));
    })
    .unwrap();
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
    assert_eq!((count("feature"), count("leaf")), (1, 1));
    // Direct assembly in a second scope must reach the same observable plan.
    k.set_target("other", target("new")).unwrap();
    k.service_named::<Port>("other", "owner")
        .unwrap()
        .call(|ctl, c| c.set_child(ctl, "feature", true))
        .unwrap()
        .unwrap();
    let state = |scope| {
        let s = k.registry(scope).unwrap();
        let components = s
            .components
            .into_iter()
            .map(|i| (i.component, i.owner, i.state))
            .collect::<Vec<_>>();
        let services = s
            .services
            .into_iter()
            .map(|s| (s.binding, s.available))
            .collect::<Vec<_>>();
        let policy = k
            .service_named::<Port>(scope, "feature")
            .unwrap()
            .call(|_, c| intercepted(&c, "provider"))
            .unwrap();
        (components, services, policy)
    };
    assert_eq!(state("other"), state("app"));
    let stable = state("other");
    let revision_before = k.registry("app").unwrap().revision();
    assert_eq!(
        k.set_target("app", target("new")).unwrap().revision,
        revision_before
    );
    set(&k, "owner", "feature", false).unwrap();
    assert_eq!(revision(&k, "leaf"), None);
    assert_eq!(revision(&k, "feature"), None);
    assert_eq!(
        (revision(&k, "sibling"), revision(&k, "owner")),
        (Some(1), Some(1))
    );
    assert_eq!(state("other"), stable);
    assert_eq!(
        (count("feature"), count("leaf"), count("provider")),
        (1, 1, 1)
    );
    for scope in ["app", "other", "base"] {
        k.set_target(scope, Target::default()).unwrap();
    }
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
    assert!(live.lock().unwrap().values().all(|count| *count == 0));
}

#[test]
fn a_withdrawn_host_edit_cannot_publish_a_private_activation_or_change_a_later_edit() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Waker};

    let mut builder = KernelBuilder::new();
    builder.register(Manifest::new("base"), |_| Ok(())).unwrap();
    builder
        .register_async(Manifest::new("extra"), |_| {
            let mut wait = true;
            Box::pin(std::future::poll_fn(move |_| {
                if std::mem::take(&mut wait) {
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(()))
                }
            }))
        })
        .unwrap();
    let kernel = builder.build();
    let base = Target::from_ids(&["base"]);
    let before = kernel.set_target("app", base.clone()).unwrap();
    let target = Target::from_ids(&["base", "extra"]);
    let allowed = Arc::new(AtomicBool::new(true));
    let check = allowed.clone();
    let mut edit = std::pin::pin!(kernel.set_target_checked_async(
        "app",
        target.clone(),
        move |_| check.load(Ordering::SeqCst)
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(edit.as_mut().poll(&mut cx).is_pending());
    allowed.store(false, Ordering::SeqCst);
    assert!(matches!(
        edit.as_mut().poll(&mut cx),
        Poll::Ready(Err(ReconcileError::Prepare(PrepareError::InvalidTarget(_))))
    ));
    assert_eq!(
        kernel.target_report("app").unwrap().revision,
        before.revision
    );
    assert_eq!(revision(&kernel, "extra"), None);
    assert_eq!(kernel.scope_usage("app").unwrap().component_instances, 1);
    let mut no_change = std::pin::pin!(kernel.set_target_checked_async("app", base, |_| false));
    assert!(matches!(
        no_change.as_mut().poll(&mut cx),
        Poll::Ready(Err(ReconcileError::Prepare(PrepareError::InvalidTarget(_))))
    ));
    let mut fresh = std::pin::pin!(kernel.set_target_async("app", target));
    assert!(fresh.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(fresh.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    assert!(revision(&kernel, "extra").is_some());
}

#[test]
fn only_the_publisher_observes_a_child_retirement_even_when_a_peer_releases_it() {
    use std::task::{Context, Poll, Waker};
    fn poll<T>(work: impl Future<Output = T>) -> Poll<T> {
        std::pin::pin!(work).poll(&mut Context::from_waker(Waker::noop()))
    }

    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("owner").provides_named::<Port>("owner", 0),
        |ctx| ctx.publish_named::<Port>("owner", Box::new(ctx.control())),
    )
    .unwrap();
    let mut target = Target::from_ids(&["owner"]);
    for id in ["first", "second"] {
        b.register(Manifest::new(id), move |ctx| {
            ctx.defer(move |_| Err(id.into()));
            Ok(())
        })
        .unwrap();
        target = target.allow_child("owner", ComponentSelection::new(id));
    }
    let k = b.build();
    k.set_target("app", target).unwrap();
    set(&k, "owner", "first", true).unwrap();
    let initial = set(&k, "owner", "second", true).unwrap();

    // Two old callers remain live across different publications. Neither
    // of them is the editor, even though they generate the final wake.
    let before = k.service_named::<Port>("app", "owner").unwrap();
    let mut a = Box::pin(before.call_async(|_, _| Box::pin(std::future::pending::<()>())));
    assert!(poll(a.as_mut()).is_pending());
    let mut change = Box::pin(k.track_call_retirements(async {
        let revision = set(&k, "owner", "first", false).unwrap();
        let mut pause = true;
        std::future::poll_fn(|_| {
            if std::mem::take(&mut pause) {
                Poll::Pending
            } else {
                Poll::Ready(revision)
            }
        })
        .await
    }));
    assert!(poll(change.as_mut()).is_pending());
    let Poll::Ready((next, first)) =
        std::thread::scope(|s| s.spawn(|| poll(change.as_mut())).join().unwrap())
    else {
        panic!("edit did not resume");
    };
    assert!(first.published());
    assert!(poll(first.wait()).is_pending());
    let after = k.service_named::<Port>("app", "owner").unwrap();
    let mut b = Box::pin(after.call_async(|_, _| Box::pin(std::future::pending::<()>())));
    assert!(poll(b.as_mut()).is_pending());
    let Poll::Ready((_, second)) =
        poll(k.track_call_retirements(async { set(&k, "owner", "second", false).unwrap() }))
    else {
        panic!("second publication")
    };
    assert!(second.published());
    assert!(poll(second.wait()).is_pending());
    let Poll::Ready(((), mut peer)) = std::thread::scope(|s| {
        s.spawn(|| poll(k.track_call_retirements(async { drop(a) })))
            .join()
            .unwrap()
    }) else {
        panic!("final peer")
    };
    assert!(!peer.published());
    assert!(matches!(poll(peer.wait()), Poll::Ready(Ok(()))));
    assert!(poll(first.wait()).is_pending());
    peer.take_release().unwrap()();
    assert!(peer.take_release().is_none());
    assert!(peer.failure().is_none());
    assert!(matches!(poll(first.wait()), Poll::Ready(Ok(()))));
    assert!(poll(second.wait()).is_pending());
    assert!(second.failure().is_none());
    drop(b);
    assert!(matches!(poll(second.wait()), Poll::Ready(Ok(()))));
    // The global failure coalesces. Each call retains its own evidence.
    assert_eq!(
        k.target_report("app")
            .unwrap()
            .last_reclamation_failure
            .unwrap()
            .revision,
        next
    );
    assert_eq!(second.failure().unwrap().revision, next);
    assert_eq!(first.failure().unwrap().revision, initial);
    assert_eq!(k.scope_usage("app").unwrap().retirements, 0);
    let Poll::Ready((_, no_op)) = poll(k.track_call_retirements(async {
        assert!(set(&k, "owner", "missing", false).is_err());
        set(&k, "owner", "second", false).unwrap()
    })) else {
        panic!("unchanged selection")
    };
    assert!(!no_op.published());
    assert!(no_op.failure().is_none());
}

#[test]
fn a_repeated_child_edit_does_not_adopt_parked_cleanup_after_cancellation() {
    use std::task::{Context, Poll, Waker};
    fn poll<T>(work: impl Future<Output = T>) -> Poll<T> {
        std::pin::pin!(work).poll(&mut Context::from_waker(Waker::noop()))
    }
    let mut b = KernelBuilder::new();
    b.register(
        Manifest::new("owner").provides_named::<Port>("owner", 0),
        |ctx| ctx.publish_named::<Port>("owner", Box::new(ctx.control())),
    )
    .unwrap();
    let parked = Arc::new(Mutex::new(None));
    let resume = parked.clone();
    b.register(Manifest::new("child"), move |ctx| {
        let resume = resume.clone();
        ctx.defer_async(move |_| {
            let mut first = true;
            Box::pin(std::future::poll_fn(move |cx| {
                if std::mem::take(&mut first) {
                    *resume.lock().unwrap() = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                Poll::Ready(Err("late failure".into()))
            }))
        });
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target(
        "app",
        Target::from_ids(&["owner"]).allow_child("owner", ComponentSelection::new("child")),
    )
    .unwrap();
    let old = set(&k, "owner", "child", true).unwrap();
    let Poll::Ready((next, mut call)) =
        poll(k.track_call_retirements(async { set(&k, "owner", "child", false).unwrap() }))
    else {
        panic!("publication blocked")
    };
    call.take_release().unwrap()();
    assert!(poll(call.wait()).is_pending());
    drop(call);
    let owner = k.service_named::<Port>("app", "owner").unwrap();
    let again = owner.call_async(|control, c| {
        Box::pin(async move { c.set_child_async(control, "child", false).await })
    });
    let Poll::Ready((Ok(Ok(report)), noop)) = poll(k.track_call_retirements(again)) else {
        panic!("no-op edit took over a parked cleanup");
    };
    assert_eq!(report.revision, next);
    assert!(!noop.published());
    assert_eq!(k.scope_usage("app").unwrap().retirements, 1);
    let waker = parked.lock().unwrap().take().unwrap();
    waker.wake();
    assert_eq!(k.scope_usage("app").unwrap().retirements, 0);
    assert_eq!(
        k.target_report("app")
            .unwrap()
            .last_reclamation_failure
            .unwrap()
            .revision,
        old
    );
}

#[test]
fn automatic_reaping_coalesces_queued_wakes_and_runs_a_dropped_submission() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Waker};
    fn poll<T>(work: impl Future<Output = T>) -> Poll<T> {
        std::pin::pin!(work).poll(&mut Context::from_waker(Waker::noop()))
    }

    let mut b = KernelBuilder::new();
    let submitted = Arc::new(Mutex::new(Vec::new()));
    let queue = submitted.clone();
    b.reaper_executor(move |job| queue.lock().unwrap().push(job));
    let take_jobs = || std::mem::take(&mut *submitted.lock().unwrap());
    b.register(
        Manifest::new("owner").provides_named::<Port>("owner", 0),
        |ctx| ctx.publish_named::<Port>("owner", Box::new(ctx.control())),
    )
    .unwrap();
    let parked = Arc::new(Mutex::new(None));
    let finish = Arc::new(AtomicBool::new(false));
    let (notifier, ready) = (parked.clone(), finish.clone());
    b.register(Manifest::new("child"), move |ctx| {
        let (notifier, ready) = (notifier.clone(), ready.clone());
        ctx.defer_async(move |_| {
            Box::pin(std::future::poll_fn(move |cx| {
                if ready.load(Ordering::Acquire) {
                    return Poll::Ready(Err("resumed cleanup".into()));
                }
                *notifier.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }))
        });
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target(
        "app",
        Target::from_ids(&["owner"]).allow_child("owner", ComponentSelection::new("child")),
    )
    .unwrap();
    let revision = set(&k, "owner", "child", true).unwrap();
    drop(take_jobs());
    let Poll::Ready((_, mut call)) =
        poll(k.track_call_retirements(async { set(&k, "owner", "child", false).unwrap() }))
    else {
        panic!("publication blocked")
    };
    call.take_release().unwrap()();
    // Record the order now, but leave the cleanup runnable before any
    // assertion can unwind through a deliberately broken dispatcher.
    let ran_inline = parked.lock().unwrap().is_some();
    let first = take_jobs();
    let submitted = !first.is_empty();
    for job in first {
        job();
    }
    finish.store(true, Ordering::Release);
    let resume = parked.lock().unwrap().take().expect("scheduled first poll");
    for _ in 0..32 {
        resume.wake_by_ref();
    }
    let waiting = poll(call.wait()).is_pending();
    let jobs = take_jobs();
    let queued = jobs.len();
    // A runtime may drop a pending submission during shutdown. It still
    // owns the handoff and must drive the same cleanup exactly once.
    drop(jobs);
    assert!(!ran_inline && submitted);
    assert!(waiting);
    assert_eq!(queued, 1);
    assert!(matches!(poll(call.wait()), Poll::Ready(Ok(()))));
    assert_eq!(call.failure().unwrap().revision, revision);
    assert_eq!(k.scope_usage("app").unwrap().retirements, 0);
    assert!(take_jobs().is_empty());
}
