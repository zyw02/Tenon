use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::sync::{Arc, Mutex};
#[event(topic="audit",version="1.0",dispatch="emit",payload=String)]
struct Audit;
#[event(topic="check",version="1.0",dispatch="bail",payload=String,result=i32)]
struct Check;
#[event(topic="work",version="1.0",dispatch="parallel",payload=String)]
struct Work;
#[event(topic="wrap",version="1.0",dispatch="waterfall",payload=String,result=i32)]
struct Wrap;
#[event(topic="around",version="1.0",dispatch="waterfall",payload=String,result=i32,asynchronous=true)]
struct Around;
#[event(topic="ask",version="1.0",dispatch="serial",payload=String,result=i32)]
struct Ask;
#[service(key = "source", version = "1.0")]
trait Source {
    async fn run(&self, ctx: &Ctx<'_, Call>) -> Result<()>;
}
type Disposer = Arc<Mutex<Option<plugin_sdk::ListenerDisposer>>>;
struct Runner(Disposer);
impl Source for Runner {
    async fn run(&self, c: &Ctx<'_, Call>) -> Result<()> {
        let attached = c.with_receiver(8u16);
        let deny = attached.filter(|_| false);
        let text = String::from("ok");
        deny.emit::<Audit>(&text)?;
        assert_eq!(deny.bail::<Check>(&text)?, None);
        assert_eq!(deny.serial::<Ask>(&text).await?, None);
        assert_eq!(deny.waterfall::<Wrap>(&text, || Ok(100))?, 100);
        deny.parallel::<Work>(&text).await?;
        let only = attached.filter(|owner| owner.component() == "a");
        let callbacks = only.events().dispatch::<Audit>()?;
        assert_eq!(callbacks.len(), 2);
        assert_eq!(callbacks[0].component(), "a");
        for callback in callbacks {
            callback.emit(&text)?;
        }
        // Once is consumed before the handler runs. A fresh snapshot must
        // neither enumerate its slot nor ask the receiver to filter it.
        let remaining = attached.events().dispatch::<Audit>()?;
        assert_eq!(remaining.len(), 2);
        // Calling one bound function propagates *its* error. Only a
        // broadcast collects multiple listener failures into Aggregate.
        assert!(matches!(
            remaining[1].emit(&text),
            Err(EmitError::Listener { component: "b", reason, .. }) if reason == "individual"
        ));
        assert_eq!(only.events().dispatch::<Audit>()?.len(), 1);
        only.emit::<Audit>(&text)?;
        assert_eq!(only.events().dispatch::<Check>()?[0].bail(&text)?, Some(0));
        assert_eq!(
            only.events().dispatch::<Ask>()?[0].serial(&text).await?,
            Some(3)
        );
        only.events().dispatch::<Work>()?[0].parallel(&text).await?;
        let saved = only.events().dispatch::<Wrap>()?;
        assert_eq!(saved[0].waterfall(&text, || Ok(2))?, 10);
        assert!(self.0.lock().unwrap().take().unwrap().dispose());
        assert_eq!(saved[0].waterfall(&text, || Ok(2))?, 2);
        assert!(c.events().dispatch::<Wrap>()?.is_empty());
        let removed = c.filter(|_| panic!("filter visited a removed listener"));
        assert!(removed.events().dispatch::<Wrap>()?.is_empty());
        assert_eq!(removed.waterfall::<Wrap>(&text, || Ok(3))?, 3);
        assert_eq!(
            only.events().dispatch::<Around>()?[0]
                .waterfall_async(&text, || Box::pin(async { Ok(2) }))
                .await?,
            10
        );
        assert!(c.receiver::<u16>().is_none());
        Ok(())
    }
}
#[tokio::test]
async fn filtering_is_before_once_and_bound_callbacks_recheck_revocation_and_receiver() {
    let mut b = host::builder();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture = log.clone();
    let token: Disposer = Arc::default();
    let copy = token.clone();
    host::register(
        &mut b,
        Manifest::new("a")
            .observes::<Audit>()
            .observes::<Check>()
            .observes::<Work>()
            .observes::<Wrap>()
            .observes::<Around>()
            .observes::<Ask>(),
        move |ctx| {
            let log = capture.clone();
            ctx.once_with_ctx::<Audit>(move |c, p| {
                log.lock()
                    .unwrap()
                    .push(format!("{p}:{}", c.receiver::<u16>().unwrap()));
                Ok(())
            })?;
            ctx.on_with_ctx::<Check>(|c, _| {
                assert_eq!(c.receiver::<u16>(), Some(&8));
                Ok(Some(0))
            })?;
            ctx.on_with_ctx::<Ask>(|c, _| {
                Box::pin(async move {
                    assert_eq!(c.receiver::<u16>(), Some(&8));
                    Ok(Some(3))
                })
            })?;
            let trace = capture.clone();
            ctx.on_with_ctx::<Work>(move |c, _| {
                let log = trace.clone();
                Box::pin(async move {
                    log.lock()
                        .unwrap()
                        .push(format!("work:{}", c.receiver::<u16>().unwrap()));
                    Ok(())
                })
            })?;
            *copy.lock().unwrap() = Some(ctx.on_with_ctx::<Wrap>(|c, p| {
                Ok(*c.receiver::<u16>().unwrap() as i32 + p.next()?)
            })?);
            ctx.on_with_ctx::<Around>(|c, p| {
                Box::pin(async move { Ok(*c.receiver::<u16>().unwrap() as i32 + p.next().await?) })
            })?;
            Ok(())
        },
    )
    .unwrap();
    let capture = log.clone();
    host::register(&mut b, Manifest::new("b").observes::<Audit>(), move |ctx| {
        let log = capture.clone();
        ctx.on_global::<Audit>(move |_| {
            log.lock().unwrap().push("all".into());
            Ok(())
        })?;
        ctx.on::<Audit>(|_| Err("individual".into()))?;
        Ok(())
    })
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("s")
            .provide::<SourceService>(0)
            .emits::<Audit>()
            .emits::<Check>()
            .emits::<Work>()
            .emits::<Wrap>()
            .emits::<Around>()
            .emits::<Ask>(),
        move |ctx| ctx.provide::<SourceService>(Runner(token.clone())),
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["s", "a", "b"]))
        .unwrap();
    SourceService::bind(&k.service::<SourceService>("app").unwrap())
        .run()
        .await
        .unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        ["all", "ok:8", "all", "all", "work:8"]
    );
}
