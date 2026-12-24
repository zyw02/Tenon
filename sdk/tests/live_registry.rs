use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering::SeqCst},
};

#[service(key = "store", version = "1.0")]
trait Store {
    fn read(&self) -> Result<u32>;
}
struct Data;
impl Store for Data {
    fn read(&self) -> Result<u32> {
        Ok(7)
    }
}
#[event(topic="log",version="1.0",dispatch="emit",payload=u32)]
struct Log;
#[service(key = "controller", version = "1.0")]
trait Controller {
    async fn enable(&self, c: &Ctx<'_, Call>, mode: u32) -> Result<Fiber>;
    fn registered(&self, c: &Ctx<'_, Call>) -> Result<Vec<u64>>;
}
struct Custom(Arc<AtomicU32>);
impl Controller for Custom {
    fn registered(&self, c: &Ctx<'_, Call>) -> Result<Vec<u64>> {
        let r = c.registry();
        let ids = r.values().map(|f| f.uid().unwrap()).collect::<Vec<_>>();
        assert_eq!(r.size(), ids.len());
        assert_eq!(r.keys().collect::<Vec<_>>(), ids);
        assert!(r.entries().all(|(id, f)| f.uid() == Some(id)));
        for &id in &ids {
            assert!(r.has(id))
        }
        Ok(ids)
    }
    async fn enable(&self, c: &Ctx<'_, Call>, mode: u32) -> Result<Fiber> {
        let count = self.0.clone();
        match mode {
            0 => {
                c.inject::<StoreService>(move |c| {
                    let value = c.store().read()?;
                    count.fetch_add(value, SeqCst);
                    let counter = count.clone();
                    c.defer(move |_| {
                        counter.fetch_sub(value, SeqCst);
                        Ok(())
                    });
                    Ok(())
                })
                .await
            }
            1 => {
                c.on::<Log>(move |n| {
                    count.fetch_add(*n, SeqCst);
                    Ok(())
                })
                .await
            }
            2 => {
                c.plugin_async(move |mut ctx| {
                    let counter = count.clone();
                    Box::pin(async move {
                        counter.fetch_add(1, SeqCst);
                        ctx.defer(move |_| {
                            counter.fetch_sub(1, SeqCst);
                            Ok(())
                        });
                        Err("rolled back".into())
                    })
                })
                .await
            }
            3 => {
                c.plugin(|ctx| {
                    ctx.inject::<ControllerService>(|_| Ok(()))?;
                    Ok(())
                })
                .await
            }
            4 => {
                let f = c.plugin(|_| Ok(())).await?;
                assert!(
                    c.plugin(|_| Ok(())).await.is_err(),
                    "stale context published twice"
                );
                Ok(f)
            }
            _ => c.plugin(|_| Ok(())).await,
        }
    }
}
#[service(key = "sender", version = "1.0")]
trait Sender {
    fn emit(&self, c: &Ctx<'_, Call>) -> Result<()>;
}
struct Producer;
impl Sender for Producer {
    fn emit(&self, c: &Ctx<'_, Call>) -> Result<()> {
        assert_eq!(c.registry().values().count(), 0);
        c.emit::<Log>(&3)?;
        Ok(())
    }
}
#[tokio::test]
async fn late_registration_tracks_dependencies_is_isolated_and_does_not_revive() {
    let mut b = host::builder();
    let count = Arc::new(AtomicU32::new(0));
    let capture = count.clone();
    host::register(
        &mut b,
        Manifest::new("store").provide::<StoreService>(0),
        |c| c.provide::<StoreService>(Data),
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("controller")
            .provide::<ControllerService>(0)
            .observes::<Log>()
            .uses_optional::<StoreService>(0),
        move |c| c.provide::<ControllerService>(Custom(capture.clone())),
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("sender")
            .provide::<SenderService>(0)
            .emits::<Log>(),
        |c| c.provide::<SenderService>(Producer),
    )
    .unwrap();
    let k = b.build();
    let base = || Target::from_ids(&["controller", "sender"]);
    let all = || Target::from_ids(&["controller", "sender", "store"]);
    k.set_target("s", base()).unwrap();
    let handle = k.service::<ControllerService>("s").unwrap();
    let emit = k.service::<SenderService>("s").unwrap();
    let driver = ControllerService::bind(&handle);
    let send = SenderService::bind(&emit);
    assert!(driver.registered().unwrap().is_empty());
    let pending = driver.enable(0).await.unwrap();
    assert_eq!(pending.state(), FiberState::Pending);
    let listening = driver.enable(1).await.unwrap();
    assert_eq!(
        driver.registered().unwrap(),
        [pending.uid().unwrap(), listening.uid().unwrap()]
    );
    assert_eq!(listening.state(), FiberState::Active);
    send.emit().unwrap();
    assert_eq!(count.load(SeqCst), 3);
    assert!(driver.enable(2).await.is_err());
    assert!(driver.enable(3).await.is_err());
    assert_eq!(count.load(SeqCst), 3);
    k.set_target("s", all()).unwrap();
    assert_eq!(count.load(SeqCst), 10);
    listening.dispose_async().await.unwrap();
    send.emit().unwrap();
    assert_eq!(count.load(SeqCst), 10);
    k.set_target("s", base()).unwrap();
    assert_eq!(count.load(SeqCst), 3);
    k.set_target("s", all()).unwrap();
    assert_eq!(count.load(SeqCst), 10);
    let extra = driver.enable(4).await.unwrap();
    assert_eq!(
        driver.registered().unwrap(),
        [pending.uid().unwrap(), extra.uid().unwrap()]
    );
    pending.dispose_async().await.unwrap();
    assert_eq!(count.load(SeqCst), 3);
    k.set_target("s", Target::default()).unwrap();
    k.collect_retired_async().await;
    assert!(extra.is_disposed());
    k.set_target("s", all()).unwrap();
    assert!(
        ControllerService::bind(&k.service::<ControllerService>("s").unwrap())
            .registered()
            .unwrap()
            .is_empty()
    );
}

#[event(topic="install",version="1.0",dispatch="parallel",payload=())]
struct Install;
#[service(key = "trigger", version = "1.0")]
trait Trigger {
    async fn run(&self, c: &Ctx<'_, Call>) -> Result<()>;
}
struct TriggerImpl;
impl Trigger for TriggerImpl {
    async fn run(&self, c: &Ctx<'_, Call>) -> Result<()> {
        c.with_receiver(String::from("temporary"))
            .parallel::<Install>(&())
            .await?;
        Ok(())
    }
}
#[tokio::test]
async fn dynamically_mounted_descendant_belongs_to_parent_activation_not_just_component() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let count = Arc::new(AtomicU32::new(0));
    let (copy, counter) = (saved.clone(), count.clone());
    host::register(
        &mut b,
        Manifest::new("trigger")
            .provide::<TriggerService>(0)
            .emits::<Install>(),
        |c| c.provide::<TriggerService>(TriggerImpl),
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("parent").observes::<Install>(),
        move |c| {
            let n = counter.clone();
            *copy.lock().unwrap() = Some(c.plugin(move |child| {
                let n = n.clone();
                child.on_with_ctx::<Install>(move |during, _| {
                    let count = n.clone();
                    Box::pin(async move {
                        assert_eq!(
                            during.receiver::<String>().map(String::as_str),
                            Some("temporary")
                        );
                        assert_eq!(during.registry().values().count(), 0);
                        during
                            .plugin(move |nested| {
                                count.fetch_add(1, SeqCst);
                                let counter = count.clone();
                                nested.defer(move |_| {
                                    counter.fetch_sub(1, SeqCst);
                                    Ok(())
                                });
                                Ok(())
                            })
                            .await?;
                        Ok(())
                    })
                })?;
                Ok(())
            })?);
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["parent", "trigger"]))
        .unwrap();
    let parent = saved.lock().unwrap().take().unwrap();
    let t = k.service::<TriggerService>("s").unwrap();
    TriggerService::bind(&t).run().await.unwrap();
    assert_eq!(count.load(SeqCst), 1);
    parent.restart().await.unwrap();
    assert_eq!(count.load(SeqCst), 0);
    TriggerService::bind(&t).run().await.unwrap();
    parent.dispose_async().await.unwrap();
    assert_eq!(count.load(SeqCst), 0);
}

#[tokio::test]
async fn registry_deletion_is_limited_to_direct_children_and_is_idempotent() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let out = saved.clone();
    host::register(&mut b, Manifest::new("owner"), move |ctx| {
        let a = ctx.plugin(|_| Ok(()))?;
        let b = ctx.plugin(|_| Ok(()))?;
        *out.lock().unwrap() = Some((ctx.registry(), a, b));
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["owner"])).unwrap();
    let (registry, a, b) = saved.lock().unwrap().take().unwrap();
    assert_eq!(registry.size(), 2);
    let id = a.uid().unwrap();
    assert!(!registry.delete(u64::MAX).await.unwrap());
    assert!(registry.delete(id).await.unwrap());
    assert!(!registry.delete(id).await.unwrap());
    assert!(a.is_disposed());
    assert_eq!(registry.keys().collect::<Vec<_>>(), [b.uid().unwrap()]);
    k.set_target_async("s", Target::default()).await.unwrap();
    assert_eq!(registry.size(), 0);
}
