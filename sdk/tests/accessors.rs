use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};

#[accessor(key="greeting",version="1.0", value=String)]
struct Greeting;
#[accessor(key="amount",version="1.0",value=u32,writable)]
struct Amount;

#[test]
fn accessor_names_keep_the_namespace_and_preserve_the_wire_key() {
    #[accessor(key="site.config/current-value", version="1.0", value=String)]
    struct SiteName;
    #[service(key = "demo.search-items", version = "1.0")]
    trait Search {
        fn query(&self) -> Result<String>;
    }
    assert_eq!(SiteName::KEY, "site.config/current-value");
    assert_eq!(SearchService::KEY, "demo.search-items");
    let mut b = host::builder();
    host::register(&mut b, Manifest::new("reader"), |ctx| {
        assert!(ctx.site_config_current_value().get().is_err());
        assert!(ctx.demo_search_items().query().is_err());
        Ok(())
    })
    .unwrap();
    b.build()
        .set_target("s", Target::from_ids(&["reader"]))
        .unwrap();
}

#[service(key = "sample", version = "1.0")]
trait Sample {
    #[method(name = "timesTwo", mixin = "double_sample")]
    fn twice(&self, n: u32) -> Result<u32>;
    #[method(mixin = "read_sample")]
    async fn current(&self) -> Result<u32>;
}
struct Source(u32);
impl Sample for Source {
    fn twice(&self, n: u32) -> Result<u32> {
        Ok(n * 2 + self.0)
    }
    async fn current(&self) -> Result<u32> {
        Ok(self.0)
    }
}
#[service(key = "consumer", version = "1.0")]
trait Consumer {
    async fn read(&self, c: &Ctx<'_, Call>) -> Result<(String, u32, u32, u32)>;
}
struct Reader;
impl Consumer for Reader {
    async fn read(&self, c: &Ctx<'_, Call>) -> Result<(String, u32, u32, u32)> {
        let text = c.greeting().get()?;
        let old = c.get(Amount)?.ok_or("amount missing")?.get()?;
        c.amount().set(old + 1)?;
        let count = c.amount().get()?;
        assert!(c.isolate::<SampleService>(None).double_sample(9).is_err());
        assert!(c.isolate::<Greeting>(None).greeting().get().is_err());
        Ok((text, count, c.double_sample(3)?, c.read_sample().await?))
    }
}
#[tokio::test]
async fn aliases_and_properties_use_the_same_grants_and_follow_provider_changes() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let copy = saved.clone();
    host::register(
        &mut b,
        Manifest::new("data")
            .provide::<Greeting>(0)
            .provide::<Amount>(0)
            .provide::<SampleService>(0),
        move |c| {
            let n = Arc::new(AtomicU32::new(1));
            let write = n.clone();
            c.accessor::<Amount>(
                Accessor::new(move |_| Ok(n.load(Ordering::SeqCst))).with_set(move |_, v| {
                    write.store(v, Ordering::SeqCst);
                    Ok(())
                }),
            )?;
            c.accessor::<Greeting>(Accessor::new(|_| Ok("hello".into())))?;
            *copy.lock().unwrap() = Some(c.provide_with_handle::<SampleService>(Source(0))?);
            Ok(())
        },
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("reader")
            .provide::<ConsumerService>(0)
            .inject::<Greeting>(0)
            .inject::<Amount>(0)
            .uses_optional::<SampleService>(0),
        |c| c.provide::<ConsumerService>(Reader),
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["data", "reader"]))
        .unwrap();
    let handle = k.service::<ConsumerService>("s").unwrap();
    let read = ConsumerService::bind(&handle);
    assert_eq!(read.read().await.unwrap(), ("hello".into(), 2, 6, 0));
    let slot = saved.lock().unwrap().take().unwrap();
    slot.set(Source(3)).await.unwrap();
    assert_eq!(read.read().await.unwrap(), ("hello".into(), 3, 9, 3));
    slot.dispose().await.unwrap();
    assert!(read.read().await.is_err());
    assert_eq!(SampleService::METHODS, ["timesTwo", "current"]);
    assert_eq!(Amount::METHODS, ["get", "set"]);
    assert_eq!(Greeting::METHODS, ["get"]);
}
#[test]
fn readonly_and_writable_properties_must_match_their_contract() {
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("data")
            .provide::<Amount>(0)
            .provide::<Greeting>(0),
        |c| {
            assert!(c.accessor::<Amount>(Accessor::new(|_| Ok(1))).is_err());
            assert!(
                c.accessor::<Greeting>(
                    Accessor::new(|_| Ok(String::new())).with_set(|_, _| Ok(()))
                )
                .is_err()
            );
            c.accessor::<Greeting>(Accessor::new(|_| Ok("visible".to_owned())))?;
            c.accessor::<Amount>(Accessor::new(|_| Ok(2)).with_set(|_, _| Ok(())))
        },
    )
    .unwrap();
    host::register(&mut b, Manifest::new("unauthorized"), |c| {
        assert!(c.greeting().get().is_err());
        assert!(c.amount().set(5).is_err());
        assert!(c.double_sample(1).is_err());
        Ok(())
    })
    .unwrap();
    b.build()
        .set_target("s", Target::from_ids(&["data", "unauthorized"]))
        .unwrap();
}
