use aios_bridge::{Connection, Limits, Node, NodeBuilder, Result};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[service(key = "alpha", version = "1.0", wire)]
trait Alpha {
    fn outer(&self, ctx: &Ctx<'_, Call>, input: &str) -> Result<String>;
    async fn check(&self, input: String) -> Result<String>;
}
#[service(key = "beta", version = "1.0", wire)]
trait Beta {
    fn reverse(&self, ctx: &Ctx<'_, Call>, input: String) -> Result<String>;
}
#[service(key = "finish", version = "1.0", wire)]
trait Finish {
    fn value(&self, input: &str) -> Result<String>;
}
struct Calls;
impl Alpha for Calls {
    fn outer(&self, ctx: &Ctx<'_, Call>, input: &str) -> Result<String> {
        Ok(format!("B({})", ctx.beta().reverse(input.to_owned())?))
    }
    async fn check(&self, input: String) -> Result<String> {
        Ok(input)
    }
}
impl Beta for Calls {
    fn reverse(&self, ctx: &Ctx<'_, Call>, input: String) -> Result<String> {
        Ok(format!("A({})", ctx.finish().value(&input)?))
    }
}
impl Finish for Calls {
    fn value(&self, input: &str) -> Result<String> {
        Ok(format!("B:{input}"))
    }
}

#[event(topic="gate",version="1.0",dispatch="bail",payload=String,result=u32)]
struct Gate;
#[event(topic="step",version="1.0",dispatch="waterfall",payload=String,result=String)]
struct Step;
#[service(key = "entry", version = "1.0")]
trait Entry {
    fn bail(&self, ctx: &Ctx<'_, Call>, input: String) -> Result<Option<u32>>;
    fn change(&self, ctx: &Ctx<'_, Call>, input: String) -> Result<String>;
}
struct EntryImpl(Arc<AtomicUsize>);
impl Entry for EntryImpl {
    fn bail(&self, ctx: &Ctx<'_, Call>, input: String) -> Result<Option<u32>> {
        Ok(ctx.bail::<Gate>(&input)?)
    }
    fn change(&self, ctx: &Ctx<'_, Call>, input: String) -> Result<String> {
        ctx.waterfall::<Step>(&input, || {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("terminal".into())
        })
    }
}
async fn fixture() -> Result<(Node, Node, Connection, Connection, Arc<AtomicUsize>)> {
    let mut a = NodeBuilder::new(String::from("a"), "app");
    let mut b = NodeBuilder::new(String::from("b"), "edge");
    let limits = Limits {
        timeout: Duration::from_secs(3),
        ..Default::default()
    };
    a.limits(limits);
    b.limits(limits);
    let count = Arc::new(AtomicUsize::default());
    let calls = count.clone();
    host::register(
        a.kernel(),
        Manifest::new("entry")
            .emits::<Gate>()
            .emits::<Step>()
            .provide::<EntryService>(0),
        move |c| c.provide::<EntryService>(EntryImpl(calls.clone())),
    )?;
    host::register(
        a.kernel(),
        Manifest::new("middle")
            .inject::<FinishService>(0)
            .provide::<BetaService>(0),
        |c| c.provide::<BetaService>(Calls),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("last").provide::<FinishService>(0),
        |c| c.provide::<FinishService>(Calls),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("first")
            .inject::<BetaService>(0)
            .provide::<AlphaService>(0),
        |c| c.provide::<AlphaService>(Calls),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("listener")
            .observes::<Gate>()
            .observes::<Step>(),
        |c| {
            c.on::<Gate>(|text| Ok((text == "stop").then_some(0)))?;
            c.on::<Step>(|step| {
                if step.payload == "veto" {
                    return Ok("blocked".into());
                }
                let value = step.next()?;
                assert!(step.next().is_err());
                Ok(format!("before({value})after"))
            })?;
            Ok(())
        },
    )?;
    a.peer("b")
        .import::<AlphaService>("edge.alpha")?
        .import::<FinishService>("edge.finish")?
        .export::<BetaService>()?
        .send_bail::<Gate>()?
        .send_sync_waterfall::<Step>()?;
    b.peer("a")
        .export::<AlphaService>()?
        .export::<FinishService>()?
        .import::<BetaService>("app.beta")?
        .receive_bail::<Gate>()?
        .receive_sync_waterfall::<Step>()?;
    let a = a.start(Target::from_ids(&["entry", "middle"])).await?;
    let b = b
        .start(Target::from_ids(&["last", "first", "listener"]))
        .await?;
    let (x, y) = tokio::io::duplex(89);
    let (c, d) = tokio::try_join!(
        a.attach_authenticated("b", x),
        b.attach_authenticated("a", y)
    )?;
    tokio::try_join!(c.ready(), d.ready())?;
    let mut watch = a.watch("b")?;
    tokio::time::timeout(
        Duration::from_secs(3),
        watch.wait_for(|s| s.services.iter().any(|o| o.key == "alpha")),
    )
    .await??;
    Ok((a, b, c, d, count))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn sync_round_trip_reenters_twice_on_the_same_stream_and_stale_handles_stop() -> Result<()> {
    let (a, _b, c, d, _) = fixture().await?;
    let h = a.kernel().service::<AlphaService>("app").unwrap();
    let client = AlphaService::bind(&h);
    assert_eq!(client.outer("test")?, "B(A(B:test))");
    assert_eq!(client.check("async".into()).await?, "async");
    let worker = a.kernel().service::<AlphaService>("app").unwrap();
    let answer = std::thread::spawn(move || AlphaService::bind(&worker).outer("worker"))
        .join()
        .unwrap()?;
    assert_eq!(answer, "B(A(B:worker))");
    assert_eq!(a.link_load("b")?.unwrap().outgoing, 0);
    tokio::try_join!(c.close(), d.wait())?;
    assert!(client.outer("after").is_err());
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn synchronous_decision_and_around_have_local_return_semantics() -> Result<()> {
    let (a, _b, c, d, count) = fixture().await?;
    let entry = a.kernel().service::<EntryService>("app").unwrap();
    let entry = EntryService::bind(&entry);
    assert_eq!(entry.bail("stop".into())?, Some(0));
    assert_eq!(entry.bail("pass".into())?, None);
    assert_eq!(entry.change("veto".into())?, "blocked");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(entry.change("ok".into())?, "before(terminal)after");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    tokio::try_join!(c.close(), d.wait())?;
    assert_eq!(entry.bail("stop".into())?, None);
    assert_eq!(entry.change("veto".into())?, "terminal");
    Ok(())
}
#[tokio::test]
async fn single_thread_refuses_before_sending_and_remains_usable() -> Result<()> {
    let (a, _b, c, d, _) = fixture().await?;
    let entry = a.kernel().service::<AlphaService>("app").unwrap();
    let entry = AlphaService::bind(&entry);
    let before = a.link_load("b")?.unwrap().sent;
    assert!(
        entry
            .outer("stop")
            .unwrap_err()
            .to_string()
            .contains("multithread")
    );
    assert_eq!(a.link_load("b")?.unwrap().sent, before);
    assert_eq!(entry.check("ok".into()).await?, "ok");
    tokio::try_join!(c.close(), d.wait())?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_router_without_application_types_forwards_callbacks_and_revokes_its_routes() -> Result<()>
{
    let mut a = NodeBuilder::new("a", "app");
    let mut relay = NodeBuilder::new("router", "transport");
    let mut b = NodeBuilder::new("b", "edge");
    host::register(
        a.kernel(),
        Manifest::new("caller").inject::<AlphaService>(0),
        |_| Ok(()),
    )?;
    host::register(
        a.kernel(),
        Manifest::new("middle")
            .inject::<FinishService>(0)
            .provide::<BetaService>(0),
        |c| c.provide::<BetaService>(Calls),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("last").provide::<FinishService>(0),
        |c| c.provide::<FinishService>(Calls),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("first")
            .inject::<BetaService>(0)
            .provide::<AlphaService>(0),
        |c| c.provide::<AlphaService>(Calls),
    )?;
    a.peer("router").discover();
    b.peer("router").discover();
    relay.peer("a").transit();
    relay.peer("b").transit();
    let a = a.start(Target::from_ids(&["caller", "middle"])).await?;
    let b = b.start(Target::from_ids(&["last", "first"])).await?;
    let relay = relay.start(Target::default()).await?;
    let (x, y) = tokio::io::duplex(105);
    let (w, z) = tokio::io::duplex(118);
    let (ab, ba, bc, cb) = tokio::try_join!(
        a.attach_authenticated("router", x),
        relay.attach_authenticated("a", y),
        relay.attach_authenticated("b", w),
        b.attach_authenticated("router", z)
    )?;
    tokio::try_join!(ab.ready(), ba.ready(), bc.ready(), cb.ready())?;
    let mut state = a.watch("router")?;
    tokio::time::timeout(
        Duration::from_secs(4),
        state.wait_for(|s| {
            s.services
                .iter()
                .any(|r| r.key == "alpha" && r.path == ["b", "router"])
        }),
    )
    .await??;
    let h = a.kernel().service::<AlphaService>("app").unwrap();
    let client = AlphaService::bind(&h);
    assert_eq!(client.outer("test")?, "B(A(B:test))");
    assert_eq!(client.check("async".into()).await?, "async");
    assert!(
        relay
            .kernel()
            .service::<AlphaService>("transport")
            .is_none()
    );
    tokio::try_join!(cb.close(), bc.wait())?;
    tokio::time::timeout(
        Duration::from_secs(4),
        state.wait_for(|s| s.services.is_empty()),
    )
    .await??;
    assert!(client.outer("old").is_err());
    tokio::try_join!(ab.close(), ba.wait())?;
    Ok(())
}
