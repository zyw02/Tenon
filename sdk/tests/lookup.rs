//! Exercise the plugin-facing ctx, not the lower-level kernel context.
use plugin_sdk::{host, prelude::*};

#[service(key = "probe", version = "1.0")]
trait Probe {
    async fn inspect(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

#[cfg_attr(feature = "wire", service(key = "memory", version = "1.2", wire))]
#[cfg_attr(not(feature = "wire"), service(key = "memory", version = "1.2"))]
trait Memory {
    fn search(&self, text: &str) -> Result<String>;
    #[method(name = "getPair")]
    async fn pair(&self, left: String, right: String) -> Result<String>;
}

struct Store(&'static str);
impl Memory for Store {
    fn search(&self, text: &str) -> Result<String> {
        Ok(format!("{}:{text}", self.0))
    }
    async fn pair(&self, left: String, right: String) -> Result<String> {
        self.search(&format!("{left}/{right}"))
    }
}

// The explicit compatibility import keeps existing zero-argument lookups
// usable in a module without adding a second get method to the prelude.
mod previous {
    use super::MemoryService;
    use plugin_sdk::compat::Get;
    use plugin_sdk::prelude::*;
    pub fn read(ctx: &Ctx<'_, Call>) -> Result<Option<String>> {
        ctx.get::<MemoryService>()?
            .map(|c| c.search("q"))
            .transpose()
    }
}

struct Reader;
impl Probe for Reader {
    async fn inspect(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        let typed = ctx.get(MemoryService)?.map(|c| c.search("q")).transpose()?;
        assert_eq!(previous::read(ctx)?, typed);
        let old = plugin_sdk::compat::Get::get::<MemoryService>(ctx)?;
        assert_eq!(old.is_some(), typed.is_some());
        if let Some(expected) = &typed {
            assert_eq!(&ctx.memory().search("q")?, expected);
            assert_eq!(
                ctx.memory().pair("q".into(), "r".into()).await?,
                format!("{expected}/r")
            );
        }
        #[cfg(feature = "wire")]
        {
            use serde_json::json;
            assert!(plugin_sdk::discovery::keys(ctx)?.is_empty());
            assert!(ctx.get("probe")?.is_none());
            assert!(ctx.get("absent")?.is_none());
            assert!(ctx.isolate::<MemoryService>(None).get("memory")?.is_none());
            let by_name = ctx.get("memory")?;
            assert_eq!(by_name.is_some(), typed.is_some());
            if let Some(service) = by_name {
                let meta = service.describe().await?;
                assert_eq!(meta["key"], "memory");
                assert_eq!(meta["version"], "1.2");
                assert_eq!(meta["methods"], json!({"search": 1, "getPair": 2}));
                assert_eq!(service.call("search", json!("q")).await?, json!(typed));
                let name = String::from("memory");
                let named = ctx.get(&name)?.unwrap();
                drop(name);
                assert_eq!(
                    named.call("getPair", json!(["a", "b"])).await?,
                    json!(ctx.memory().pair("a".into(), "b".into()).await?)
                );
                assert!(named.call("pair", json!(["a", "b"])).await.is_err());
                assert!(named.call("getPair", json!("a")).await.is_err());
            }
        }
        Ok(typed.unwrap_or_else(|| "absent".into()))
    }
}

#[tokio::test]
async fn get_uses_the_same_optional_binding_across_switch_withdrawal_and_recovery() {
    let mut builder = host::builder();
    for name in ["v1", "v2"] {
        host::register(
            &mut builder,
            Manifest::new(name).provide::<MemoryService>(2),
            move |ctx| ctx.provide::<MemoryService>(Store(name)),
        )
        .unwrap();
    }
    host::register(
        &mut builder,
        Manifest::new("reader")
            .provide::<ProbeService>(0)
            .uses_optional::<MemoryService>(2),
        |ctx| ctx.provide::<ProbeService>(Reader),
    )
    .unwrap();
    let kernel = builder.build();
    for (provider, expected) in [
        (None, "absent"),
        (Some("v1"), "v1:q"),
        (Some("v2"), "v2:q"),
        (None, "absent"),
        (Some("v1"), "v1:q"),
    ] {
        let mut ids = vec!["reader"];
        ids.extend(provider);
        kernel
            .set_target("main", host::Target::from_ids(&ids))
            .unwrap();
        let handle = kernel.service::<ProbeService>("main").unwrap();
        assert_eq!(
            ProbeService::bind(&handle).inspect().await.unwrap(),
            expected
        );
    }
}

#[cfg(feature = "wire")]
#[tokio::test]
async fn an_undeclared_name_cannot_recover_a_private_or_missing_route() {
    struct Denied;
    impl Probe for Denied {
        async fn inspect(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
            assert!(ctx.get(String::from("memory"))?.is_none());
            assert!(ctx.get(MemoryService).is_err());
            assert!(ctx.memory().search("q").is_err());
            assert_eq!(
                ctx.get_named::<MemoryService>("private")?
                    .unwrap()
                    .search("q")?,
                "private:q"
            );
            Ok("ok".into())
        }
    }
    let mut builder = host::builder();
    host::register(
        &mut builder,
        Manifest::new("provider")
            .provide::<MemoryService>(2)
            .provide_named::<MemoryService>("private", 2),
        |ctx| {
            ctx.provide::<MemoryService>(Store("public"))?;
            ctx.provide_named::<MemoryService>("private", Store("private"))
        },
    )
    .unwrap();
    host::register(
        &mut builder,
        Manifest::new("consumer")
            .inject_named::<MemoryService>("private", 2)
            .provide::<ProbeService>(0),
        |ctx| ctx.provide::<ProbeService>(Denied),
    )
    .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("main", host::Target::from_ids(&["consumer", "provider"]))
        .unwrap();
    let handle = kernel.service::<ProbeService>("main").unwrap();
    assert_eq!(ProbeService::bind(&handle).inspect().await.unwrap(), "ok");
}

#[cfg(feature = "wire")]
#[tokio::test]
async fn incremental_aliases_and_groups_reserve_exact_families() {
    for scoped in [false, true] {
        check_incremental_families(scoped).await;
    }
}

#[cfg(feature = "wire")]
use plugin_sdk::discovery::{IncrementalServiceService as Slot, keys};

#[cfg(feature = "wire")]
struct Endpoint(&'static str);

#[cfg(feature = "wire")]
impl plugin_sdk::discovery::IncrementalService for Endpoint {
    async fn request(
        &self,
        _: &Ctx<'_, Call>,
        _: String,
        _: plugin_sdk::Value,
    ) -> Result<plugin_sdk::Value> {
        Ok(self.0.into())
    }
    async fn describe(&self) -> Result<plugin_sdk::Value> {
        Ok(self.0.into())
    }
}

#[cfg(feature = "wire")]
#[tokio::test]
async fn injected_and_mounted_listeners_respect_a_late_typed_grant() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[event(topic = "check", version = "1.0", dispatch = "emit", payload = AtomicUsize)]
    struct Check;
    fn listen(ctx: &mut Ctx<'_, Setup>) -> StartResult {
        ctx.on_with_ctx::<Check>(|local, count| {
            assert_eq!(keys(local)?, ["other"]);
            assert!(local.get("other")?.is_some());
            assert_eq!(local.get(MemoryService)?.unwrap().search("q")?, "typed:q");
            count.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;
        Ok(())
    }
    struct Mount;
    impl Probe for Mount {
        async fn inspect(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
            ctx.inject::<MemoryService>(listen).await?;
            Ok("mounted".into())
        }
    }
    let mut builder = host::builder();
    // The listener calls the default MemoryService synchronously. Emit from
    // a different instance so it also works with one available CPU.
    host::register(
        &mut builder,
        Manifest::new("publisher")
            .provide_named::<MemoryService>("publisher", 2)
            .emits::<Check>(),
        |ctx| ctx.provide_named::<MemoryService>("publisher", Store("publisher")),
    )
    .unwrap();
    host::register(
        &mut builder,
        Manifest::new("provider")
            .provide::<MemoryService>(2)
            .provide_named::<Slot>("memory", 0)
            .provide_named::<Slot>("other", 0),
        |ctx| {
            ctx.provide::<MemoryService>(Store("typed"))?;
            ctx.provide_named::<Slot>("memory", Endpoint("shadow"))?;
            ctx.provide_named::<Slot>("other", Endpoint("other"))
        },
    )
    .unwrap();
    host::register(
        &mut builder,
        Manifest::new("reader")
            .observes::<Check>()
            .provide::<ProbeService>(0)
            .allow_scoped_service_discovery::<Slot>(),
        |ctx| {
            ctx.inject::<MemoryService>(listen)?;
            ctx.provide::<ProbeService>(Mount)
        },
    )
    .unwrap();
    // This inserts a typed import *after* SDK registration.
    builder.allow_lookup::<MemoryService>("reader").unwrap();
    let kernel = builder.build();
    let all = || host::Target::from_ids(&["reader", "provider", "publisher"]);
    kernel.set_target("main", all()).unwrap();
    let handle = kernel.service::<ProbeService>("main").unwrap();
    let check = |expected| {
        handle
            .call(|_, raw| {
                assert!(raw.get_discovered::<Slot>("memory").unwrap().is_none());
                assert!(raw.get_named::<Slot>("memory").is_err());
            })
            .unwrap();
        let calls = AtomicUsize::new(0);
        kernel
            .service_named::<MemoryService>("main", "publisher")
            .unwrap()
            .call(|_, raw| raw.emit::<Check>(&calls))
            .unwrap()
            .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), expected);
    };
    check(1);
    assert_eq!(
        ProbeService::bind(&handle).inspect().await.unwrap(),
        "mounted"
    );
    check(2);
    kernel
        .set_target("main", host::Target::from_ids(&["reader"]))
        .unwrap();
    kernel.set_target("main", all()).unwrap();
    check(2);
}

#[cfg(feature = "wire")]
fn family_routes(m: Manifest) -> Manifest {
    m.provide::<ProbeService>(0)
        .provide_named::<Slot>("demo.exported#alternate", 0)
        .uses_optional_named::<Slot>("demo.named#private", 0)
        .uses_group::<Slot>("demo.group#steps", 0)
        .uses_optional_named::<Slot>("demo.both#private", 0)
        .uses_optional_named::<Slot>("demo.both", 0)
}

#[cfg(feature = "wire")]
async fn check_incremental_families(scoped: bool) {
    use serde_json::Value;

    const BLOCKED: &[&str] = &[
        "demo.named",
        "demo.exported",
        "demo.group",
        "demo.internal#hidden",
        "demo.host-policy",
        "demo.second-policy",
        "aios.native.incremental",
    ];
    struct Consumer;
    impl Probe for Consumer {
        async fn inspect(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
            for &key in BLOCKED {
                assert!(ctx.get(key)?.is_none(), "{key}");
            }
            assert!(ctx.get("demo.named#private")?.is_none());
            assert_eq!(keys(ctx)?, ["demo.named.extra", "demo.named2", "memory"]);
            // A private typed route can exist without a manifest import.
            // Its isolation must not hide the name in the outer context.
            let private = ctx.isolate::<MemoryService>(None);
            assert_eq!(keys(&private)?, ["demo.named.extra", "demo.named2"]);
            assert!(private.get("memory")?.is_none());
            assert!(ctx.get("memory")?.is_some());
            for key in ["demo.both", "demo.named.extra", "demo.named2"] {
                let client = ctx.get(key)?.ok_or("missing default binding")?;
                assert_eq!(client.call("id", Value::Null).await?, key);
            }
            Ok("ok".into())
        }
    }

    let mut builder = host::builder();
    let names =
        BLOCKED
            .iter()
            .copied()
            .chain(["demo.both", "demo.named.extra", "demo.named2", "memory"]);
    let services = names.clone().fold(Manifest::new("provider"), |m, key| {
        m.provide_named::<Slot>(key, 0)
    });
    let address = services
        .exports
        .iter()
        .map(|e| e.key())
        .find(|key| key.name == Some("demo.named2"))
        .unwrap();
    let scope = [(address, ScopeLabel::new())];
    host::register(&mut builder, services, move |ctx| {
        for key in names.clone() {
            ctx.provide_named::<Slot>(key, Endpoint(key))?;
        }
        Ok(())
    })
    .unwrap();
    // Discovery can be authorized before any of the declarations are added.
    let consumer = if scoped {
        Manifest::new("consumer").allow_scoped_service_discovery::<Slot>()
    } else {
        Manifest::new("consumer")
            .allow_discovery(&[
                "demo.*".into(),
                "aios.native.incremental".into(),
                "memory".into(),
            ])
            .unwrap()
    };
    let consumer = consumer.restrict_service_discovery::<Slot>(["demo.host-policy"], &[]);
    assert!(!consumer.discovery_granted::<Slot>("demo.host-policy"));
    let consumer = consumer.restrict_service_discovery::<Slot>(["demo.second-policy"], &[]);
    assert!(!consumer.discovery_granted::<Slot>("demo.second-policy"));
    host::register(&mut builder, family_routes(consumer), move |ctx| {
        ctx.isolate_keys(&scope)
            .provide_named::<Slot>("demo.named2", Endpoint("private"))?;
        ctx.provide_named::<Slot>("demo.exported#alternate", Endpoint("alternate"))?;
        ctx.provide::<ProbeService>(Consumer)
    })
    .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("main", host::Target::from_ids(&["consumer", "provider"]))
        .unwrap();
    let handle = kernel.service::<ProbeService>("main").unwrap();
    assert_eq!(ProbeService::bind(&handle).inspect().await.unwrap(), "ok");
    handle
        .call_async(move |_, raw| {
            Box::pin(async move {
                use plugin_sdk::discovery::request_named;
                let outer = Ctx::from_invocation(raw);
                let local = outer.isolate_keys(&scope);
                assert_eq!(keys(&local).unwrap(), ["demo.named.extra", "memory"]);
                assert!(local.get("demo.named2").unwrap().is_none());
                let explicit = local.get_named::<Slot>("demo.named2").unwrap().unwrap();
                assert_eq!(
                    explicit.request("id".into(), Value::Null).await.unwrap(),
                    "private"
                );
                // An immediate image request has the same named authority as
                // get_named. A discovery grant alone cannot select this route.
                assert_eq!(
                    request_named(&local, |_, _| Ok("demo.named2"), "id", Value::Null)
                        .await
                        .unwrap(),
                    "private"
                );
                let public_named = outer.get_named::<Slot>("demo.named2").unwrap().unwrap();
                let public_value = public_named
                    .request("id".into(), Value::Null)
                    .await
                    .unwrap();
                assert_eq!(public_value, "demo.named2");
                assert_eq!(
                    request_named(&outer, |_, _| Ok("demo.named2"), "id", Value::Null)
                        .await
                        .unwrap(),
                    public_value
                );
                assert!(
                    request_named(&outer, |_, _| Ok("demo.host-policy"), "id", Value::Null)
                        .await
                        .is_err()
                );
                assert_eq!(
                    request_named(&outer, |_, _| Ok("demo.both#private"), "id", Value::Null)
                        .await
                        .unwrap_err()
                        .to_string(),
                    "incremental dependency unavailable"
                );
                let public = outer.get("demo.named2").unwrap().unwrap();
                assert_eq!(public.call("id", Value::Null).await.unwrap(), "demo.named2");
            })
        })
        .await
        .unwrap();
    handle
        .call(|_, raw| {
            for &key in BLOCKED {
                assert!(raw.get_discovered::<Slot>(key).unwrap().is_none(), "{key}");
                assert!(raw.get_named::<Slot>(key).is_err(), "{key}");
            }
            assert_eq!(
                raw.discovered_names::<Slot>().unwrap(),
                ["demo.named.extra", "demo.named2", "memory"]
            );
            assert!(raw.get_discovered::<Slot>("demo.both").unwrap().is_none());
            assert!(raw.get_named::<Slot>("demo.both").unwrap().is_some());
            assert!(
                raw.get_discovered::<Slot>("demo.named.extra")
                    .unwrap()
                    .is_some()
            );
        })
        .unwrap();
}

#[cfg(feature = "wire")]
#[test]
fn sdk_catalog_filters_a_context_registered_directly_by_the_host() {
    let mut builder = host::KernelBuilder::new();
    let names = [
        "demo#private",
        "demo.both",
        "demo.exported",
        "demo.group",
        "demo.named",
        "memory",
        "other",
        "probe",
    ];
    let services = names.iter().fold(Manifest::new("services"), |m, name| {
        m.provide_named::<Slot>(name, 0)
    });
    builder
        .register(services, move |ctx| {
            for name in names {
                ctx.provide_named::<Slot>(name, Box::new(Endpoint(name)))?;
            }
            Ok(())
        })
        .unwrap();
    // Register without any SDK wrapper.
    builder
        .register(
            family_routes(Manifest::new("native"))
                .with_dynamic_lookups()
                .uses_optional::<MemoryService>(2)
                .allow_scoped_service_discovery::<Slot>(),
            |ctx| {
                ctx.provide_named::<Slot>("demo.exported#alternate", Box::new(Endpoint("alt")))?;
                ctx.provide::<ProbeService>(Box::new(Reader))
            },
        )
        .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("main", host::Target::from_ids(&["native", "services"]))
        .unwrap();
    kernel
        .service::<ProbeService>("main")
        .unwrap()
        .call(|_, raw| {
            let alias = Manifest::new("local")
                .provide_named::<Slot>("other#local", 0)
                .exports[0]
                .key();
            let scoped = raw.isolate_keys(&[(alias, ScopeLabel::new())]);
            assert!(scoped.discovered_names::<Slot>().unwrap().is_empty());
            assert!(scoped.get_discovered::<Slot>("other").unwrap().is_none());
            assert!(scoped.get_named::<Slot>("other").is_err());
            let local = Ctx::from_invocation(scoped);
            assert!(keys(&local).unwrap().is_empty());
            assert!(local.get("other").unwrap().is_none());
            assert_eq!(raw.discovered_names::<Slot>().unwrap(), ["other"]);
            assert!(raw.get_discovered::<Slot>("other").unwrap().is_some());
            assert!(raw.get_named::<Slot>("other").unwrap().is_some());
            let ctx = Ctx::from_invocation(raw);
            assert_eq!(keys(&ctx).unwrap(), ["other"]);
            for name in names {
                assert_eq!(
                    ctx.get(name).unwrap().is_some(),
                    matches!(name, "demo.both" | "other"),
                    "{name}"
                );
            }
        })
        .unwrap();
}

#[cfg(feature = "wire")]
#[tokio::test]
async fn catalog_does_not_advertise_a_key_reserved_by_an_absent_import() {
    use plugin_sdk::discovery::{IncrementalService, IncrementalServiceService};
    use serde_json::Value;

    struct OtherStore;
    impl IncrementalService for OtherStore {
        async fn request(&self, _: &Ctx<'_, Call>, _: String, _: Value) -> Result<Value> {
            Err("unexpected call to a shadowed service".into())
        }
        async fn describe(&self) -> Result<Value> {
            Err("unexpected access to a shadowed service".into())
        }
    }
    let mut builder = host::builder();
    host::register(
        &mut builder,
        Manifest::new("other").provide_named::<IncrementalServiceService>("memory", 0),
        |ctx| ctx.provide_named::<IncrementalServiceService>("memory", OtherStore),
    )
    .unwrap();
    host::register(
        &mut builder,
        Manifest::new("reader")
            .provide::<ProbeService>(0)
            .uses_optional::<MemoryService>(2)
            .allow_discovery(&["memory".into()])
            .unwrap(),
        |ctx| ctx.provide::<ProbeService>(Reader),
    )
    .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("main", host::Target::from_ids(&["reader", "other"]))
        .unwrap();
    let handle = kernel.service::<ProbeService>("main").unwrap();
    handle
        .call(|_, ctx| {
            assert!(
                ctx.discovered_names::<IncrementalServiceService>()
                    .unwrap()
                    .is_empty()
            );
            assert!(
                ctx.get_discovered::<IncrementalServiceService>("memory")
                    .unwrap()
                    .is_none()
            );
            assert!(
                ctx.get_named::<IncrementalServiceService>("memory")
                    .is_err()
            );
        })
        .unwrap();
    assert_eq!(
        ProbeService::bind(&handle).inspect().await.unwrap(),
        "absent"
    );
}
