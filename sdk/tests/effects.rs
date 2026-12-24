use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use tokio::sync::Notify;

#[tokio::test]
async fn cancelling_manual_disposal_resumes_the_same_operation_on_unmount() {
    let mut b = host::builder();
    let log = Arc::new(Mutex::new(Vec::new()));
    let saved = Arc::new(Mutex::new(None));
    let gate = Arc::new(Notify::new());
    let (events, token, unlock) = (log.clone(), saved.clone(), gate.clone());
    host::register(&mut b, Manifest::new("reader"), move |ctx| {
        let group = ctx.effect_group("reader");
        let first = events.clone();
        group.defer("close", move || {
            first.lock().unwrap().push("close");
            Ok(())
        })?;
        let (trace, ready) = (events.clone(), unlock.clone());
        group.defer_async("flush", move || async move {
            trace.lock().unwrap().push("flushing");
            ready.notified().await;
            trace.lock().unwrap().push("flushed");
            Ok(())
        })?;
        let info = ctx.get_effects();
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].label, "reader");
        assert_eq!(info[0].children[1].label, "flush");
        *token.lock().unwrap() = Some(group);
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["reader"])).unwrap();
    let group = saved.lock().unwrap().take().unwrap();
    let mut draining = Box::pin(group.dispose());
    assert!(
        draining
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(draining);
    assert!(group.defer("late", || Ok(())).is_err());
    assert_eq!(*log.lock().unwrap(), ["flushing"]);
    gate.notify_one();
    k.set_target_async("s", Target::default()).await.unwrap();
    assert_eq!(*log.lock().unwrap(), ["flushing", "flushed", "close"]);
    assert!(!group.dispose().await.unwrap());
    assert!(group.info().is_none());
}

#[tokio::test]
async fn error_is_reported_and_never_skips_or_repeats_the_remaining_steps() {
    let mut b = host::builder();
    let log = Arc::new(Mutex::new(Vec::new()));
    let events = log.clone();
    host::register(&mut b, Manifest::new("writer"), move |ctx| {
        let group = ctx.effect_group("writer");
        let (a, z) = (events.clone(), events.clone());
        group.defer("close", move || {
            a.lock().unwrap().push("close");
            Ok(())
        })?;
        group.defer_async("write", move || async move {
            z.lock().unwrap().push("write");
            Err("write failed".into())
        })?;
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["writer"])).unwrap();
    assert!(k.set_target_async("s", Target::default()).await.is_err());
    assert_eq!(*log.lock().unwrap(), ["write", "close"]);
    k.collect_retired_async().await;
    assert_eq!(*log.lock().unwrap(), ["write", "close"]);
}

#[event(topic="events",version="1.0",dispatch="emit",payload=String)]
struct Notice;
#[service(key = "relay", version = "1.0")]
trait Relay {
    fn send(&self, ctx: &Ctx<'_, Call>) -> Result<()>;
}
struct Forward;
impl Relay for Forward {
    fn send(&self, c: &Ctx<'_, Call>) -> Result<()> {
        c.emit::<Notice>(&"hi".to_string())?;
        Ok(())
    }
}
#[tokio::test]
async fn async_and_live_resources_are_owned_by_the_fiber_not_its_parent() {
    let mut b = host::builder();
    let log = Arc::new(Mutex::new(Vec::new()));
    let saved = Arc::new(Mutex::new(None));
    let (events, token) = (log.clone(), saved.clone());
    host::register(
        &mut b,
        Manifest::new("owner").observes::<Notice>(),
        move |ctx| {
            let events = events.clone();
            *token.lock().unwrap() = Some(ctx.plugin_async(move |mut c| {
                let events = events.clone();
                Box::pin(async move {
                    let log = events.clone();
                    let group = c
                        .effect_async("opening", move || async move {
                            log.lock().unwrap().push("open");
                            Ok(move || async move {
                                tokio::task::yield_now().await;
                                log.lock().unwrap().push("closed");
                                Ok(())
                            })
                        })
                        .await?;
                    assert!(group.info().is_some());
                    c.on_with_ctx::<Notice>(move |invocation, _| {
                        let log = events.clone();
                        invocation.effect(move || {
                            log.lock().unwrap().push("acquired");
                            Ok(move || {
                                log.lock().unwrap().push("released");
                                Ok(())
                            })
                        })?;
                        assert!(
                            invocation
                                .get_effects()
                                .iter()
                                .any(|e| e.label == "opening")
                        );
                        Ok(())
                    })?;
                    Ok(())
                })
            })?);
            Ok(())
        },
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("relay")
            .provide::<RelayService>(0)
            .emits::<Notice>(),
        |c| c.provide::<RelayService>(Forward),
    )
    .unwrap();
    let k = b.build();
    k.set_target_async("s", Target::from_ids(&["owner", "relay"]))
        .await
        .unwrap();
    let relay = k.service::<RelayService>("s").unwrap();
    RelayService::bind(&relay).send().unwrap();
    let f = saved.lock().unwrap().take().unwrap();
    f.dispose_async().await.unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        ["open", "acquired", "released", "closed"]
    );
    RelayService::bind(&relay).send().unwrap();
    k.set_target_async("s", Target::default()).await.unwrap();
    assert_eq!(log.lock().unwrap().len(), 4);
}

#[service(key = "installer", version = "1.0")]
trait Installer {
    async fn check(&self, ctx: &Ctx<'_, Call>) -> Result<()>;
}
struct Install;
impl Installer for Install {
    async fn check(&self, ctx: &Ctx<'_, Call>) -> Result<()> {
        let before = ctx.get_effects();
        let failure = ctx
            .effect_async("open", || async {
                Err::<fn() -> std::future::Ready<StartResult>, _>("unavailable".into())
            })
            .await;
        assert!(failure.is_err());
        assert_eq!(ctx.get_effects(), before);
        let mut abandoned = Box::pin(ctx.effect_async("open", || async {
            std::future::pending::<()>().await;
            Ok(|| async { Ok(()) })
        }));
        assert!(
            abandoned
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        let done = ctx
            .effect_async("open", || async { Ok(|| async { Ok(()) }) })
            .await?;
        drop(abandoned);
        assert_eq!(ctx.get_effects().len(), before.len() + 1);
        assert!(done.info().is_some());
        assert!(done.dispose().await?);
        assert_eq!(ctx.get_effects(), before);
        Ok(())
    }
}

#[tokio::test]
async fn cancelled_or_failed_installation_leaves_no_live_effect_or_sibling_damage() {
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("test").provide::<InstallerService>(0),
        |ctx| ctx.provide::<InstallerService>(Install),
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["test"])).unwrap();
    let handle = k.service::<InstallerService>("s").unwrap();
    InstallerService::bind(&handle).check().await.unwrap();
    k.set_target_async("s", Target::default()).await.unwrap();
}
