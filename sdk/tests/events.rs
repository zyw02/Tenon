use plugin_sdk::{
    host::{self, KernelBuilder, Service, Target},
    prelude::*,
};
use std::sync::{Arc, Mutex};
#[event(topic="text/indexed",version="1.0",dispatch="emit",payload=String)]
pub struct TextIndexed;

#[service(key = "text.index", version = "1.0", accessor = "text_index")]
pub trait TextIndex {
    fn write(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<()>;
}
struct Index;
impl TextIndex for Index {
    fn write(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<()> {
        ctx.emit::<TextIndexed>(&text)?;
        Ok(())
    }
}
struct IndexPlugin(Arc<Mutex<Vec<String>>>);
impl Drop for IndexPlugin {
    fn drop(&mut self) {
        self.0.lock().unwrap().push("dropped".into());
    }
}
impl Plugin for IndexPlugin {
    type Config = bool;
    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, fail: &bool) -> Result<()> {
        let log = self.0.clone();
        ctx.effect(move || {
            Ok(move || {
                log.lock().unwrap().push("cleanup".into());
                Ok(())
            })
        })?;
        tokio::task::yield_now().await;
        ctx.provide::<TextIndexService>(Index)?;
        if *fail {
            return Err("rollback".into());
        }
        Ok(())
    }
}
struct Entry;
impl Service for Entry {
    const ID: kernel::ServiceId = kernel::ServiceId {
        name: "entry",
        major: 1,
    };
    type Api = ();
}
#[tokio::test]
async fn listeners_report_all_errors_in_order_and_once_runs_once() {
    let mut b = KernelBuilder::new();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let owner = log.clone();
    host::register_plugin(
        &mut b,
        Manifest::new("index")
            .provide::<TextIndexService>(0)
            .emits::<TextIndexed>(),
        move || IndexPlugin(owner.clone()),
        false,
    )
    .unwrap();
    let track = log.clone();
    host::register(
        &mut b,
        Manifest::new("watch").observes::<TextIndexed>(),
        move |ctx| {
            let a = track.clone();
            ctx.on::<TextIndexed>(move |text| {
                a.lock().unwrap().push(text.clone());
                Err("first".into())
            })?;
            let z = track.clone();
            ctx.once::<TextIndexed>(move |_| {
                z.lock().unwrap().push("once".into());
                Ok(())
            })?;
            ctx.on::<TextIndexed>(|_| Err("last".into()))?;
            Ok(())
        },
    )
    .unwrap();
    b.register(
        Manifest::new("entry")
            .inject::<TextIndexService>(0)
            .provide::<Entry>(0),
        |ctx| ctx.provide::<Entry>(Box::new(())),
    )
    .unwrap();
    let k = b.build();
    k.set_target_async("s", Target::from_ids(&["index", "watch", "entry"]))
        .await
        .unwrap();
    for text in ["a", "b"] {
        let err = k
            .service::<Entry>("s")
            .unwrap()
            .call(|_, ctx| ctx.text_index().write(text.into()))
            .unwrap()
            .unwrap_err();
        let Some(EmitError::Aggregate(errors)) = err.downcast_ref() else {
            panic!("{err}")
        };
        assert_eq!(errors.len(), 2);
        assert!(errors[0].to_string().ends_with("first"));
        assert!(errors[1].to_string().ends_with("last"));
    }
    k.set_target_async("s", Target::default()).await.unwrap();
    k.collect_retired_async().await;
    assert_eq!(
        *log.lock().unwrap(),
        ["a", "once", "b", "cleanup", "dropped"]
    );
}

#[tokio::test]
async fn failed_apply_cleans_up_before_plugin_drops() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let owner = log.clone();
    let mut b = KernelBuilder::new();
    host::register_plugin(
        &mut b,
        Manifest::new("index").provide::<TextIndexService>(0),
        move || IndexPlugin(owner.clone()),
        true,
    )
    .unwrap();
    let k = b.build();
    assert!(
        k.set_target_async("s", Target::from_ids(&["index"]))
            .await
            .is_err()
    );
    assert!(k.service::<TextIndexService>("s").is_none());
    assert_eq!(*log.lock().unwrap(), ["cleanup", "dropped"]);
}

#[test]
fn a_serial_plugin_can_emit_its_own_event_and_preserve_the_originating_deadline() {
    let mut b = host::builder();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let trace = seen.clone();
    host::register(
        &mut b,
        Manifest::new("index")
            .provide::<TextIndexService>(0)
            .emits::<TextIndexed>()
            .observes::<TextIndexed>(),
        move |c| {
            let seen = trace.clone();
            c.on_with_ctx::<TextIndexed>(move |ctx, text| {
                assert!(ctx.deadline().is_some());
                seen.lock().unwrap().push(text.clone());
                Ok(())
            })?;
            c.provide::<TextIndexService>(Index)
        },
    )
    .unwrap();
    b.service_channel(
        "index",
        host::ChannelLimits::new(std::num::NonZeroUsize::MIN, host::QueueLimits::NONE)
            .with_timeout(std::time::Duration::from_secs(2)),
    );
    let k = b.build();
    k.set_target("s", Target::from_ids(&["index"])).unwrap();
    let h = k.service::<TextIndexService>("s").unwrap();
    TextIndexService::bind(&h).write("first".into()).unwrap();
    assert_eq!(*seen.lock().unwrap(), ["first"]);
    assert_eq!(h.load().unwrap().unwrap().running, 0);
}
