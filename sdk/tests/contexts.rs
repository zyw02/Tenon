use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::{
    num::NonZeroUsize,
    sync::Arc,
    task::{Context, Waker},
};
use tokio::sync::Semaphore;

#[service(key = "memory", version = "1.0")]
trait Memory {
    fn get_value(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
    async fn hold(&self) -> Result<String>;
    fn replace(&self, ctx: &Ctx<'_, Call>) -> Result<()>;
}
struct Mode;
impl Setting for Mode {
    type Value = String;
    fn merge(layers: &[&String]) -> String {
        layers
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("/")
    }
}
impl ServicePolicy for Mode {
    type Service = MemoryService;
}
struct Store(&'static str, Arc<Semaphore>);
impl Memory for Store {
    fn get_value(&self, c: &Ctx<'_, Call>) -> Result<String> {
        assert_eq!(c.meta::<u32>(), Some(&11));
        Ok(format!("{}:{}", self.0, c.resolve_intercept::<Mode>()?))
    }
    async fn hold(&self) -> Result<String> {
        self.1.acquire().await?.forget();
        Ok(self.0.to_string())
    }
    fn replace(&self, c: &Ctx<'_, Call>) -> Result<()> {
        c.set::<MemoryService>(Store("v2", self.1.clone()))
    }
}
#[service(key = "lookup", version = "1.0")]
trait Lookup {
    fn read(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}
struct Reader;
impl Lookup for Reader {
    fn read(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        assert!(
            ctx.set::<MemoryService>(Store("denied", Arc::new(Semaphore::new(0))))
                .is_err()
        );
        assert_eq!(ctx.meta::<u32>(), None);
        let outer = ctx.extend(12u32);
        let nested = outer.extend(13u32);
        assert_eq!(nested.meta::<u32>(), Some(&13));
        assert_eq!(outer.meta::<u32>(), Some(&12));
        assert_eq!(ctx.meta::<u32>(), None);
        let root = ctx.intercept::<Mode>("outer".into());
        let branch = root.intercept::<Mode>("inner".into());
        let value = branch.memory().get_value()?;
        assert!(root.memory().get_value()?.ends_with("host/outer"));
        assert!(ctx.memory().get_value()?.ends_with(":host"));
        Ok(value)
    }
}

#[tokio::test]
async fn own_service_replacement_and_config_are_independent_from_admission() {
    let mut b = host::builder();
    let gate = Arc::new(Semaphore::new(0));
    let g = gate.clone();
    host::register(
        &mut b,
        Manifest::new("store")
            .provide::<MemoryService>(0)
            .scheduling(Scheduling {
                concurrency: Concurrency::Unlimited,
                execution: Execution::Async,
                ..Default::default()
            }),
        move |ctx| {
            let mut scoped = ctx.extend(11u32);
            assert!(scoped.set::<MemoryService>(Store("no", g.clone())).is_err());
            scoped.provide::<MemoryService>(Store("v0", g.clone()))?;
            assert_eq!(scoped.get(MemoryService)?.unwrap().get_value()?, "v0:host");
            scoped.set::<MemoryService>(Store("v1", g.clone()))?;
            Ok(())
        },
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("read")
            .provide::<LookupService>(0)
            .inject::<MemoryService>(0),
        |ctx| ctx.provide::<LookupService>(Reader),
    )
    .unwrap();
    b.service_channel(
        "store",
        host::ChannelLimits::new(NonZeroUsize::new(2).unwrap(), host::QueueLimits::NONE),
    );
    let k = b.build();
    k.set_target(
        "s",
        Target::from_ids(&["store", "read"]).intercept::<Mode>(None, "host".into()),
    )
    .unwrap();
    let h = k.service::<MemoryService>("s").unwrap();
    let d = MemoryService::bind(&h);
    let r = k.service::<LookupService>("s").unwrap();
    let mut old = Box::pin(d.hold());
    assert!(
        old.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(
        LookupService::bind(&r).read().unwrap(),
        "v1:host/outer/inner"
    );
    d.replace().unwrap();
    assert_eq!(
        LookupService::bind(&r).read().unwrap(),
        "v2:host/outer/inner"
    );
    assert_eq!(h.load().unwrap().unwrap().running, 1);
    gate.add_permits(1);
    assert_eq!(old.await.unwrap(), "v1");
    assert_eq!(h.load().unwrap().unwrap().running, 0);
}
