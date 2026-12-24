use plugin_sdk::{
    host::{self, KernelBuilder, Target},
    prelude::*,
};
#[service(key = "memory", version = "1.0", accessor = "memory")]
pub trait Memory {
    fn search(&self, query: &str) -> Result<String>;
}
struct Store(&'static str);
impl Memory for Store {
    fn search(&self, q: &str) -> Result<String> {
        Ok(format!("{}:{q}", self.0))
    }
}
#[service(key = "lookup", version = "1.0", accessor = "lookup")]
pub trait Lookup {
    fn run(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}
struct Reader(ScopeLabel);
impl Lookup for Reader {
    fn run(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        let scoped = ctx.isolate::<MemoryService>(Some(self.0));
        assert!(
            scoped
                .isolate::<MemoryService>(None)
                .get(MemoryService)?
                .is_none()
        );
        Ok(format!(
            "{}/{}",
            scoped.memory().search("q")?,
            ctx.memory().search("q")?
        ))
    }
}
#[test]
fn private_override_shared_label_and_fresh_labels_are_independent() {
    let mut b = KernelBuilder::new();
    host::register(
        &mut b,
        Manifest::new("store").provide::<MemoryService>(0),
        |ctx| ctx.provide::<MemoryService>(Store("outer")),
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("reader")
            .inject::<MemoryService>(0)
            .provide::<LookupService>(0),
        |ctx| {
            let label = ScopeLabel::new();
            {
                let mut branch = ctx.isolate::<MemoryService>(Some(label));
                assert!(branch.get(MemoryService)?.is_none());
                assert!(branch.memory().search("q").is_err());
                branch.provide::<MemoryService>(Store("inner"))?;
                assert!(branch.provide::<MemoryService>(Store("duplicate")).is_err());
                assert_eq!(branch.memory().search("q")?, "inner:q");
            }
            assert_eq!(
                ctx.isolate::<MemoryService>(Some(label))
                    .get(MemoryService)?
                    .unwrap()
                    .search("q")?,
                "inner:q"
            );
            assert_eq!(ctx.memory().search("q")?, "outer:q");
            ctx.provide::<LookupService>(Reader(label))
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["reader", "store"]))
        .unwrap();
    let handle = k.service::<LookupService>("app").unwrap();
    assert_eq!(
        LookupService::bind(&handle).run().unwrap(),
        "inner:q/outer:q"
    );
    assert_eq!(
        MemoryService::bind(&k.service::<MemoryService>("app").unwrap())
            .search("q")
            .unwrap(),
        "outer:q"
    );
    k.set_target("app", Target::from_ids(&["store"])).unwrap();
    assert!(LookupService::bind(&handle).run().is_err());
}

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[event(topic="text/indexed",version="1.0",dispatch="emit",payload=String)]
struct Indexed;
#[service(key = "ticker", version = "1.0", accessor = "ticker")]
pub trait Ticker {
    fn tick(&self, ctx: &Ctx<'_, Call>, msg: &str) -> Result<()>;
}
struct Emitter;
impl Ticker for Emitter {
    fn tick(&self, ctx: &Ctx<'_, Call>, msg: &str) -> Result<()> {
        Ok(ctx.emit::<Indexed>(&msg.to_owned())?)
    }
}
#[test]
fn inject_reactivates_only_the_fiber_and_removes_its_listeners_and_effects() {
    let mut b = KernelBuilder::new();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let token = Arc::new(Mutex::new(None));
    let saved = token.clone();
    let parent = log.clone();
    host::register(
        &mut b,
        Manifest::new("feature")
            .uses_optional::<MemoryService>(0)
            .observes::<Indexed>(),
        move |ctx| {
            parent.lock().unwrap().push("parent".into());
            let trace = parent.clone();
            let fiber = ctx.inject::<MemoryService>(move |ctx| {
                let response = ctx.memory().search("attached")?;
                trace.lock().unwrap().push(response);
                let listen = trace.clone();
                ctx.on::<Indexed>(move |value| {
                    listen.lock().unwrap().push(value.clone());
                    Ok(())
                })?;
                let cleanup = trace.clone();
                ctx.effect(move || {
                    Ok(move || {
                        cleanup.lock().unwrap().push("cleanup".into());
                        Ok(())
                    })
                })?;
                Ok(())
            })?;
            *saved.lock().unwrap() = Some(fiber);
            Ok(())
        },
    )
    .unwrap();
    for id in ["store", "replacement"] {
        host::register(
            &mut b,
            Manifest::new(id).provide::<MemoryService>(0),
            move |ctx| ctx.provide::<MemoryService>(Store(id)),
        )
        .unwrap();
    }
    host::register(
        &mut b,
        Manifest::new("sender")
            .emits::<Indexed>()
            .provide::<TickerService>(0),
        |ctx| ctx.provide::<TickerService>(Emitter),
    )
    .unwrap();
    host::register(&mut b, Manifest::new("other"), |_| Ok(())).unwrap();
    let k = b.build();
    let reconcile = |ids: &[&str]| {
        k.set_target("demo", Target::from_ids(ids)).unwrap();
        assert_eq!(k.collect_retired(Duration::from_secs(1)).pending, 0);
    };
    reconcile(&["feature", "sender"]);
    let handle = k.service::<TickerService>("demo").unwrap();
    let send = |m: &str| TickerService::bind(&handle).tick(m).unwrap();
    let state = || token.lock().unwrap().as_ref().unwrap().state();
    assert_eq!(state(), FiberState::Pending);
    send("not ready");
    assert_eq!(*log.lock().unwrap(), ["parent"]);
    reconcile(&["feature", "sender", "store"]);
    assert_eq!(state(), FiberState::Active);
    send("one");
    reconcile(&["feature", "sender", "store", "other"]);
    send("two");
    reconcile(&["feature", "sender"]);
    assert_eq!(state(), FiberState::Pending);
    send("withdrawn");
    assert_eq!(
        *log.lock().unwrap(),
        ["parent", "store:attached", "one", "two", "cleanup"]
    );
    reconcile(&["feature", "sender", "replacement"]);
    assert_eq!(state(), FiberState::Active);
    send("three");
    let fiber = token.lock().unwrap().take().unwrap();
    assert!(fiber.dispose().unwrap());
    assert!(!fiber.dispose().unwrap());
    send("disposed");
    reconcile(&["feature", "sender", "store"]);
    send("must not return");
    reconcile(&[]);
    assert!(fiber.is_disposed());
    assert_eq!(
        *log.lock().unwrap(),
        [
            "parent",
            "store:attached",
            "one",
            "two",
            "cleanup",
            "replacement:attached",
            "three",
            "cleanup"
        ]
    );
}

#[test]
fn failed_injection_rolls_back_and_an_ungranted_dependency_never_runs() {
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut b = KernelBuilder::new();
    let parent = count.clone();
    host::register(
        &mut b,
        Manifest::new("feature").uses_optional::<MemoryService>(0),
        move |ctx| {
            let shared = parent.clone();
            ctx.inject::<MemoryService>(move |ctx| {
                let c = shared.clone();
                ctx.defer(move |_| {
                    c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                });
                Err("rollback".into())
            })?;
            Ok(())
        },
    )
    .unwrap();
    host::register(&mut b, Manifest::new("denied"), |ctx| {
        assert!(
            ctx.inject::<MemoryService>(|_| panic!("ungranted"))
                .is_err()
        );
        Ok(())
    })
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("store").provide::<MemoryService>(0),
        |ctx| ctx.provide::<MemoryService>(Store("provider")),
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["feature", "denied"]))
        .unwrap();
    assert!(
        k.set_target("s", Target::from_ids(&["feature", "denied", "store"]))
            .is_err()
    );
    assert!(k.service::<MemoryService>("s").is_none());
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn grants_do_not_require_top_level_inject_and_group_waits_for_every_input() {
    let mut b = KernelBuilder::new();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let copy = log.clone();
    host::register(
        &mut b,
        Manifest::new("watcher").observes::<Indexed>(),
        move |ctx| {
            let copy = copy.clone();
            ctx.inject::<(MemoryService, TickerService)>(move |ctx| {
                let seen = copy.clone();
                ctx.on_with_ctx::<Indexed>(move |local, msg| {
                    assert_eq!(local.component(), "watcher");
                    assert!(local.caller().is_none());
                    let m = local.get(MemoryService)?.ok_or("missing")?;
                    seen.lock().unwrap().push(m.search(msg)?);
                    Ok(())
                })?;
                Ok(())
            })?;
            Ok(())
        },
    )
    .unwrap();
    b.allow_lookup::<MemoryService>("watcher")
        .unwrap()
        .allow_lookup::<TickerService>("watcher")
        .unwrap();
    host::register(
        &mut b,
        Manifest::new("sender")
            .emits::<Indexed>()
            .provide::<TickerService>(0),
        |ctx| ctx.provide::<TickerService>(Emitter),
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("store").provide::<MemoryService>(0),
        |ctx| ctx.provide::<MemoryService>(Store("ok")),
    )
    .unwrap();
    let k = b.build();
    for (ids, text) in [
        (&["watcher", "sender"][..], "ignored"),
        (&["watcher", "sender", "store"][..], "attached"),
        (&["watcher", "sender"][..], "not active"),
    ] {
        k.set_target("demo", Target::from_ids(ids)).unwrap();
        let sender = k.service::<TickerService>("demo").unwrap();
        TickerService::bind(&sender).tick(text).unwrap();
    }
    assert_eq!(*log.lock().unwrap(), ["ok:attached"]);
}

#[test]
fn same_label_is_shared_only_inside_an_assembly_and_rolls_back() {
    let mut b = KernelBuilder::new();
    let label = ScopeLabel::new();
    host::register(&mut b, Manifest::new("private"), move |ctx| {
        let mut c = ctx.isolate::<MemoryService>(Some(label));
        c.provide::<MemoryService>(Store("shared"))
    })
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("reader")
            .inject::<MemoryService>(0)
            .provide::<LookupService>(0),
        move |ctx| ctx.provide::<LookupService>(Reader(label)),
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("store").provide::<MemoryService>(0),
        |ctx| ctx.provide::<MemoryService>(Store("original")),
    )
    .unwrap();
    let k = b.build();
    k.set_target("a", Target::from_ids(&["private", "reader", "store"]))
        .unwrap();
    k.set_target("b", Target::from_ids(&["reader", "store"]))
        .unwrap();
    let reader = |scope| LookupService::bind(&k.service::<LookupService>(scope).unwrap()).run();
    assert_eq!(reader("a").unwrap(), "shared:q/original:q");
    assert!(reader("b").is_err());
    k.set_target("a", Target::from_ids(&["reader", "store"]))
        .unwrap();
    assert!(reader("a").is_err());
    k.set_target("a", Target::from_ids(&["private", "reader", "store"]))
        .unwrap();
    assert_eq!(reader("a").unwrap(), "shared:q/original:q");
}

#[test]
fn manual_dispose_removes_private_services_and_children_in_reverse_order() {
    let label = ScopeLabel::new();
    let trace = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = trace.clone();
    let captured = Arc::new(Mutex::new(None));
    let save = captured.clone();
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("read")
            .provide::<LookupService>(0)
            .inject::<MemoryService>(0),
        move |ctx| {
            ctx.provide::<LookupService>(Reader(label))?;
            let log = log.clone();
            let f = ctx.inject::<MemoryService>(move |c| {
                c.isolate::<MemoryService>(Some(label))
                    .provide::<MemoryService>(Store("local"))?;
                let a = log.clone();
                c.defer(move |_| {
                    a.lock().unwrap().push("outer".into());
                    Ok(())
                });
                let child = log.clone();
                c.inject::<MemoryService>(move |d| {
                    let inner = child.clone();
                    d.defer(move |_| {
                        inner.lock().unwrap().push("inner".into());
                        Ok(())
                    });
                    Ok(())
                })?;
                Ok(())
            })?;
            *save.lock().unwrap() = Some(f);
            Ok(())
        },
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("provider").provide::<MemoryService>(0),
        |c| c.provide::<MemoryService>(Store("public")),
    )
    .unwrap();
    host::register(&mut b, Manifest::new("other"), |_| Ok(())).unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["read", "provider"]))
        .unwrap();
    let read = k.service::<LookupService>("app").unwrap();
    assert_eq!(
        LookupService::bind(&read).run().unwrap(),
        "local:q/public:q"
    );
    k.set_target("app", Target::from_ids(&["read", "provider", "other"]))
        .unwrap();
    assert!(trace.lock().unwrap().is_empty());
    let handle = captured.lock().unwrap().take().unwrap();
    assert!(handle.dispose().unwrap());
    assert_eq!(*trace.lock().unwrap(), ["inner", "outer"]);
    assert!(LookupService::bind(&read).run().is_err());
    read.call(|_, ctx| {
        assert!(
            ctx.isolate::<MemoryService>(Some(label))
                .get::<MemoryService>()
                .unwrap()
                .is_none()
        )
    })
    .unwrap();
    k.set_target("app", Target::default()).unwrap();
    assert_eq!(k.collect_retired(Duration::from_secs(1)).pending, 0);
    assert_eq!(*trace.lock().unwrap(), ["inner", "outer"]);
}
