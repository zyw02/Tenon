use aios_bridge::{Node, NodeBuilder, Result};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::time::Duration;
use tokio::sync::mpsc;

#[event(topic="notice",version="1.0",dispatch="emit",payload=String)]
struct Notice;
#[event(topic="fanout",version="1.0",dispatch="parallel",payload=String)]
struct Fanout;
#[event(topic="decision",version="1.0",dispatch="serial",payload=String,result=String)]
struct Decision;
#[event(topic="nullable",version="1.0",dispatch="serial",payload=String,result=Option<String>)]
struct Nullable;
#[service(key = "source", version = "1.0")]
trait Source {
    fn emit(&self, c: &Ctx<'_, Call>, payload: String) -> Result<()>;
    async fn fan(&self, c: &Ctx<'_, Call>, payload: String) -> Result<()>;
    async fn decide(&self, c: &Ctx<'_, Call>, payload: String) -> Result<Option<String>>;
    async fn nullable(&self, c: &Ctx<'_, Call>, payload: String) -> Result<Option<Option<String>>>;
}
struct Producer;
impl Source for Producer {
    fn emit(&self, c: &Ctx<'_, Call>, payload: String) -> Result<()> {
        Ok(c.emit::<Notice>(&payload)?)
    }
    async fn fan(&self, c: &Ctx<'_, Call>, payload: String) -> Result<()> {
        Ok(c.parallel::<Fanout>(&payload).await?)
    }
    async fn decide(&self, c: &Ctx<'_, Call>, payload: String) -> Result<Option<String>> {
        Ok(c.serial::<Decision>(&payload).await?)
    }
    async fn nullable(&self, c: &Ctx<'_, Call>, payload: String) -> Result<Option<Option<String>>> {
        Ok(c.serial::<Nullable>(&payload).await?)
    }
}
async fn make(
    id: &'static str,
    other: &'static str,
) -> Result<(Node, mpsc::UnboundedReceiver<String>)> {
    let mut b = NodeBuilder::new(id, id);
    let (out, inbox) = mpsc::unbounded_channel::<String>();
    host::register(
        b.kernel(),
        Manifest::new("read")
            .observes::<Notice>()
            .observes::<Nullable>()
            .observes::<Fanout>()
            .observes::<Decision>(),
        move |ctx| {
            let copy = out.clone();
            ctx.on::<Notice>(move |data| {
                copy.send(data.clone())?;
                Ok(())
            })?;
            let copy = out.clone();
            ctx.on::<Fanout>(move |data| {
                let copy = copy.clone();
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    copy.send(data.clone())?;
                    Ok(())
                })
            })?;
            ctx.on::<Decision>(move |p| {
                Box::pin(async move {
                    Ok(if id == "a" || p == "none" {
                        None
                    } else {
                        Some(format!("{id}:{p}"))
                    })
                })
            })?;
            ctx.on::<Nullable>(move |p| {
                Box::pin(async move { Ok((id == "b" && p == "veto").then_some(None)) })
            })?;
            Ok(())
        },
    )?;
    host::register(
        b.kernel(),
        Manifest::new("publish")
            .emits::<Notice>()
            .emits::<Nullable>()
            .emits::<Fanout>()
            .emits::<Decision>()
            .provide::<SourceService>(0),
        |c| c.provide::<SourceService>(Producer),
    )?;
    b.peer(other)
        .send_event::<Notice>()?
        .receive_event::<Notice>()?
        .send_serial::<Nullable>()?
        .receive_serial::<Nullable>()?
        .send_parallel::<Fanout>()?
        .receive_parallel::<Fanout>()?
        .send_serial::<Decision>()?
        .receive_serial::<Decision>()?;
    Ok((
        b.start(Target::from_ids(&["read", "publish"])).await?,
        inbox,
    ))
}
#[tokio::test]
async fn emit_is_ordered_one_hop_parallel_waits_and_serial_returns_a_decision() -> Result<()> {
    let (a, mut rx) = make("a", "b").await?;
    let (b, mut ry) = make("b", "a").await?;
    let (r, w) = tokio::io::duplex(67);
    let (first, second) = tokio::try_join!(
        a.attach_authenticated("b", r),
        b.attach_authenticated("a", w)
    )?;
    tokio::try_join!(first.ready(), second.ready())?;
    let provider = a.kernel().service::<SourceService>("a").unwrap();
    let x = SourceService::bind(&provider);
    for i in 0..20 {
        x.emit(i.to_string())?;
    }
    for i in 0..20 {
        let message = i.to_string();
        assert_eq!(rx.recv().await, Some(message.clone()));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), ry.recv()).await?,
            Some(message)
        );
    }
    x.fan("async".into()).await?;
    assert_eq!(rx.try_recv()?.as_str(), "async");
    assert_eq!(ry.try_recv()?.as_str(), "async");
    assert_eq!(x.decide("ok".into()).await?.as_deref(), Some("b:ok"));
    assert_eq!(x.decide("none".into()).await?, None);
    assert_eq!(x.nullable("veto".into()).await?, Some(None));
    assert_eq!(x.nullable("pass".into()).await?, None);
    b.set_target(Target::from_ids(&["publish"])).await?;
    assert_eq!(x.decide("ok".into()).await?, None);
    b.set_target(Target::from_ids(&["read", "publish"])).await?;
    assert_eq!(x.decide("again".into()).await?.as_deref(), Some("b:again"));
    first.close().await?;
    second.wait().await?;
    assert_eq!(x.decide("gone".into()).await?, None);
    assert!(rx.try_recv().is_err());
    assert!(ry.try_recv().is_err());
    Ok(())
}

#[event(topic="policy",version="1.0",dispatch="waterfall",asynchronous=true,payload=String,result=String)]
struct Policy;
#[service(key = "execute", version = "1.0")]
trait Execute {
    async fn run(&self, ctx: &Ctx<'_, Call>, action: String) -> Result<String>;
}
struct Operation(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl Execute for Operation {
    async fn run(&self, ctx: &Ctx<'_, Call>, action: String) -> Result<String> {
        ctx.waterfall_async::<Policy>(&action, || {
            Box::pin(async {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok("performed".into())
            })
        })
        .await
    }
}
#[tokio::test]
async fn reverse_next_is_one_shot_and_remote_veto_never_runs_the_terminal() -> Result<()> {
    let mut a = NodeBuilder::new("app", "local");
    let mut b = NodeBuilder::new("policies", "foreign");
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let copy = count.clone();
    host::register(
        a.kernel(),
        Manifest::new("op")
            .provide::<ExecuteService>(0)
            .emits::<Policy>(),
        move |c| c.provide::<ExecuteService>(Operation(copy.clone())),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("review").observes::<Policy>(),
        |c| {
            c.on::<Policy>(|step| {
                Box::pin(async move {
                    if step.payload == "deny" {
                        return Ok("denied".into());
                    }
                    let value = step.next().await?;
                    assert!(step.next().await.is_err());
                    Ok(format!("review({value})"))
                })
            })?;
            Ok(())
        },
    )?;
    a.peer("policies").send_waterfall::<Policy>()?;
    b.peer("app").receive_waterfall::<Policy>()?;
    let a = a.start(Target::from_ids(&["op"])).await?;
    let b = b.start(Target::from_ids(&["review"])).await?;
    let (r, w) = tokio::io::duplex(80);
    let (x, y) = tokio::try_join!(
        a.attach_authenticated("policies", r),
        b.attach_authenticated("app", w)
    )?;
    tokio::try_join!(x.ready(), y.ready())?;
    let h = a.kernel().service::<ExecuteService>("local").unwrap();
    let op = ExecuteService::bind(&h);
    assert_eq!(op.run("deny".into()).await?, "denied");
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0);
    let v = tokio::time::timeout(Duration::from_secs(3), op.run("allow".into())).await??;
    assert_eq!(v, "review(performed)");
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    Ok(())
}
