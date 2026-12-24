use plugin_sdk::{
    host::{Kernel, KernelBuilder, Service, Target},
    prelude::*,
};
use std::time::Duration;

mod contracts {
    use plugin_sdk::prelude::*;

    #[service(key = "memory", version = "1.2", accessor = "memory")]
    pub trait Memory {
        fn search(&self, query: &str) -> Result<String>;
        fn origin(&self, ctx: &Ctx<'_, Call>) -> Result<(&'static str, &'static str)>;
        async fn lookup(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String>;
    }
    #[service(key = "text.index", version = "1.0", accessor = "text_index")]
    pub trait TextIndex {
        async fn prepare(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<String>;
    }
}
use contracts::*;

struct Store(&'static str);
impl Memory for Store {
    fn search(&self, query: &str) -> Result<String> {
        if query.is_empty() {
            return Err("empty query".into());
        }
        Ok(format!("{}:{query}", self.0))
    }
    fn origin(&self, ctx: &Ctx<'_, Call>) -> Result<(&'static str, &'static str)> {
        Ok((ctx.component(), ctx.caller().unwrap().component()))
    }
    async fn lookup(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String> {
        tokio::task::yield_now().await;
        if query == "wait" {
            std::future::pending::<()>().await;
        }
        let (_, caller) = self.origin(ctx)?;
        Ok(format!("{caller}/{}", self.search(&query)?))
    }
}
struct Index;
impl TextIndex for Index {
    async fn prepare(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<String> {
        ctx.memory().lookup(text).await
    }
}

fn builder() -> KernelBuilder {
    let mut b = KernelBuilder::new();
    for id in ["v1", "v2"] {
        b.register(Manifest::new(id).provide::<MemoryService>(2), move |ctx| {
            ctx.provide::<MemoryService>(Box::new(Store(id)))
        })
        .unwrap();
    }
    b.register(
        Manifest::new("reader")
            .inject::<MemoryService>(2)
            .provide::<TextIndexService>(0),
        |ctx| {
            assert_eq!(ctx.memory().origin()?.1, "reader");
            assert!(ctx.get::<MemoryService>()?.is_some());
            ctx.provide::<TextIndexService>(Box::new(Index))
        },
    )
    .unwrap();
    b.register(
        Manifest::new("maybe")
            .uses_optional::<MemoryService>(2)
            .provide::<TextIndexService>(0),
        |ctx| ctx.provide::<TextIndexService>(Box::new(Index)),
    )
    .unwrap();
    b.register(
        Manifest::new("denied").provide::<TextIndexService>(0),
        |ctx| ctx.provide::<TextIndexService>(Box::new(Index)),
    )
    .unwrap();
    b
}
fn app(k: &Kernel, ids: &[&str]) {
    k.set_target("app", Target::from_ids(ids)).unwrap();
}
fn report(k: &Kernel, ids: &[&str]) {
    let ticket = k
        .begin_availability_observation(&k.registry("app").unwrap())
        .unwrap();
    k.report_availability(ticket, ids).unwrap();
}

#[test]
fn preserves_original_keys_methods_and_errors() {
    assert_eq!(MemoryService::KEY, "memory");
    assert_eq!(MemoryService::ID.major, 1);
    assert_eq!(MemoryService::MINOR, 2);
    assert_eq!(MemoryService::VERSION, "1.2");
    assert_eq!(MemoryService::METHODS, &["search", "origin", "lookup"]);
    assert_eq!(TextIndexService::KEY, "text.index");
    let k = builder().build();
    app(&k, &["reader", "v1"]);
    k.service::<TextIndexService>("app")
        .unwrap()
        .call(|_, ctx| {
            let memory = ctx.get::<MemoryService>().unwrap().unwrap();
            assert_eq!(memory.search("q").unwrap(), "v1:q");
            assert_eq!(
                ctx.memory().search("").unwrap_err().to_string(),
                "empty query"
            );
            assert_eq!(ctx.memory().origin().unwrap(), ("v1", "reader"));
        })
        .unwrap();
}

#[test]
fn absent_optional_is_distinct_from_denied_or_unavailable() {
    let k = builder().build();
    app(&k, &["maybe"]);
    k.service::<TextIndexService>("app")
        .unwrap()
        .call(|_, ctx| {
            assert!(ctx.get::<MemoryService>().unwrap().is_none());
            assert_eq!(
                ctx.memory()
                    .search("x")
                    .unwrap_err()
                    .downcast_ref::<CallError>(),
                Some(&CallError::Unavailable(MemoryService::ID))
            );
        })
        .unwrap();
    app(&k, &["denied", "v1"]);
    k.service::<TextIndexService>("app")
        .unwrap()
        .call(|_, ctx| {
            assert!(matches!(
                ctx.get::<MemoryService>(),
                Err(CallError::UndeclaredDependency { .. })
            ));
            assert!(matches!(
                ctx.memory()
                    .search("x")
                    .unwrap_err()
                    .downcast_ref::<CallError>(),
                Some(CallError::UndeclaredDependency { .. })
            ));
        })
        .unwrap();
}

#[test]
fn switching_keeps_admitted_view_but_a_fault_revokes_the_client() {
    let k = builder().build();
    app(&k, &["reader", "v1"]);
    let old = k.service::<TextIndexService>("app").unwrap();
    old.call(|_, ctx| {
        let borrowed = ctx.get::<MemoryService>().unwrap().unwrap();
        app(&k, &["reader", "v2"]);
        assert_eq!(borrowed.search("x").unwrap(), "v1:x");
        assert_eq!(ctx.memory().search("x").unwrap(), "v1:x");
        let new = k.service::<TextIndexService>("app").unwrap();
        assert_eq!(
            new.call(|_, ctx| ctx.memory().search("x").unwrap())
                .unwrap(),
            "v2:x"
        );
        assert!(k.collect_retired(Duration::ZERO).pending > 0);
        report(&k, &["reader", "v2"]);
        assert!(matches!(
            borrowed
                .search("x")
                .unwrap_err()
                .downcast_ref::<CallError>(),
            Some(CallError::Withdrawn(_))
        ));
        assert!(matches!(
            ctx.get::<MemoryService>(),
            Err(CallError::Withdrawn(_))
        ));
    })
    .unwrap();
    assert!(old.call(|_, _| ()).is_err());
    assert_eq!(k.collect_retired(Duration::ZERO).pending, 0);
}

#[test]
fn named_lookup_cannot_fall_back_to_the_default() {
    let mut b = builder();
    b.register(
        Manifest::new("archive").provide_named::<MemoryService>("past", 2),
        |ctx| ctx.provide_named::<MemoryService>("past", Box::new(Store("archive"))),
    )
    .unwrap();
    b.register(
        Manifest::new("named")
            .inject_named::<MemoryService>("past", 2)
            .uses_optional_named::<MemoryService>("missing", 2),
        |ctx| {
            let found = ctx.get_named::<MemoryService>("past")?.unwrap();
            assert_eq!(found.search("key")?, "archive:key");
            assert!(ctx.get_named::<MemoryService>("missing")?.is_none());
            assert!(ctx.get_named::<MemoryService>("other").is_err());
            assert!(ctx.memory().search("denied").is_err());
            Ok(())
        },
    )
    .unwrap();
    app(&b.build(), &["archive", "named", "v1"]);
}

#[test]
fn isolate_cannot_recover_a_parent_service_via_a_generated_name() {
    let k = builder().build();
    app(&k, &["v1"]);
    let t = Target::from_ids(&["maybe"]).inherit(&k.registry("app").unwrap());
    k.set_target("child", t.clone()).unwrap();
    k.service::<TextIndexService>("child")
        .unwrap()
        .call(|_, ctx| {
            assert_eq!(ctx.memory().origin().unwrap(), ("v1", "maybe"));
        })
        .unwrap();
    k.set_target("child", t.isolate::<MemoryService>(None))
        .unwrap();
    k.service::<TextIndexService>("child")
        .unwrap()
        .call(|_, ctx| {
            assert!(ctx.get::<MemoryService>().unwrap().is_none());
            assert!(ctx.memory().search("no").is_err());
        })
        .unwrap();
}

#[tokio::test]
async fn nested_async_methods_receive_the_provider_ctx_and_one_result() {
    let mut b = builder();
    b.register(
        Manifest::new("entry")
            .inject::<TextIndexService>(0)
            .provide::<Entry>(0),
        |ctx| ctx.provide::<Entry>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    app(&k, &["entry", "reader", "v1"]);
    let entry = k.service::<Entry>("app").unwrap();
    let result = entry
        .call_async(|_, ctx| Box::pin(async move { ctx.text_index().prepare("q".into()).await }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, "reader/v1:q");
}
struct Entry;
impl Service for Entry {
    const ID: kernel::ServiceId = kernel::ServiceId {
        name: "entry",
        major: 1,
    };
    type Api = ();
}

#[cfg(feature = "scheduling")]
#[tokio::test]
async fn a_lookup_never_reserves_a_permit_and_each_invocation_is_admitted() {
    use kernel::{ChannelLimits, QueueLimits, ScheduleError};
    use std::num::NonZeroUsize;
    use std::task::{Context, Waker};
    let mut b = builder();
    b.service_backpressure(false); // Explicit immediate overload policy.
    b.service_channel(
        "v1",
        ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::new(1, 1024).unwrap()),
    );
    let k = b.build();
    app(&k, &["v1", "reader"]);
    let h = k.service::<MemoryService>("app").unwrap();
    let reader = k.service::<TextIndexService>("app").unwrap();
    let mut held = Box::pin(h.call_async::<()>(|_, _| Box::pin(std::future::pending())));
    assert!(
        held.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    reader
        .call(|_, ctx| {
            // Initialization already called origin(). Compare the full snapshot
            // immediately around get(), not a lifetime total since activation.
            let before = h.load().unwrap().unwrap();
            assert_eq!((before.running, before.queued), (1, 0));
            let proxy = ctx.get::<MemoryService>().unwrap().unwrap();
            assert_eq!(h.load().unwrap().unwrap(), before);
            assert_eq!(
                proxy.search("x").unwrap_err().downcast_ref::<CallError>(),
                Some(&CallError::Scheduling(ScheduleError::Busy))
            );
        })
        .unwrap();
    let make = || {
        reader.call_async(|_, ctx| Box::pin(async move { ctx.memory().lookup("q".into()).await }))
    };
    let mut first = Box::pin(make());
    assert!(
        first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(h.load().unwrap().unwrap().queued, 1);
    assert_eq!(
        make()
            .await
            .unwrap()
            .unwrap_err()
            .downcast_ref::<CallError>(),
        Some(&CallError::Scheduling(ScheduleError::QueueFull))
    );
    drop(first);
    assert_eq!(h.load().unwrap().unwrap().queued, 0);
    drop(held);
    assert_eq!(make().await.unwrap().unwrap(), "reader/v1:q");
    let end = h.load().unwrap().unwrap();
    assert_eq!((end.running, end.queued, end.peak_running), (0, 0, 1));
}
