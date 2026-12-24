use aios_bridge::{Connection, Node, NodeBuilder, Result};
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
use tokio::time::timeout;

#[event(wire,topic="screen",version="1.0",dispatch="bail",payload=u32,result=u32)]
struct Gate;
#[event(wire,topic="serial",version="1.0",dispatch="serial",payload=u32,result=u32)]
struct First;
#[event(wire,topic="around",version="1.0",dispatch="waterfall",asynchronous=true,payload=u32,result=u32)]
struct Around;
#[event(wire,topic="notice",version="1.0",dispatch="emit",payload=u32)]
struct Notice;
#[event(wire,topic="broadcast",version="1.0",dispatch="parallel",payload=u32)]
struct Broadcast;
#[service(key = "driver", version = "1.0")]
trait Driver {
    async fn run(&self, c: &Ctx<'_, Call>) -> Result<Vec<u32>>;
    fn decide(&self, c: &Ctx<'_, Call>, component: &'static str) -> Result<Option<u32>>;
    fn ping(&self, c: &Ctx<'_, Call>, value: u32) -> Result<()>;
}
struct Actions;
impl Driver for Actions {
    fn decide(&self, c: &Ctx<'_, Call>, component: &'static str) -> Result<Option<u32>> {
        Ok(c.filter(move |p| p.component() == component)
            .bail::<Gate>(&1)?)
    }
    fn ping(&self, c: &Ctx<'_, Call>, value: u32) -> Result<()> {
        Ok(c.emit::<Notice>(&value)?)
    }
    async fn run(&self, c: &Ctx<'_, Call>) -> Result<Vec<u32>> {
        let gate = c.bail::<Gate>(&7)?.unwrap_or(42);
        let first = c.serial::<First>(&10).await?.unwrap_or(42);
        let mapped = c
            .waterfall_async::<Around>(&9, || Box::pin(async { Ok(15) }))
            .await?;
        c.parallel::<Broadcast>(&11).await?;
        Ok(vec![gate, first, mapped])
    }
}
async fn connect(a: &Node, b: &Node) -> Result<(Connection, Connection)> {
    let (x, y) = tokio::io::duplex(241);
    let (cx, cy) = tokio::try_join!(
        a.attach_authenticated(b.id(), x),
        b.attach_authenticated(a.id(), y)
    )?;
    tokio::try_join!(cx.ready(), cy.ready())?;
    Ok((cx, cy))
}
async fn wait(n: &Node, id: &str, count: usize) -> Result<()> {
    let mut state = n.watch(id)?;
    timeout(
        Duration::from_secs(4),
        state.wait_for(|s| s.connected && s.listeners.len() == count),
    )
    .await??;
    Ok(())
}
async fn source(peers: &[&str]) -> Result<Node> {
    let mut a = NodeBuilder::new("a", "app");
    for p in peers {
        a.peer(p).discover();
    }
    host::register(
        a.kernel(),
        Manifest::new("app")
            .provide::<DriverService>(0)
            .emits::<Gate>()
            .emits::<First>()
            .emits::<Around>()
            .emits::<Notice>()
            .emits::<Broadcast>(),
        |ctx| ctx.provide::<DriverService>(Actions),
    )?;
    a.start(Target::from_ids(&["app"])).await
}
async fn endpoint(id: &str, peers: &[&str], base: u32, count: Arc<AtomicUsize>) -> Result<Node> {
    let mut d = NodeBuilder::new(id, id);
    for p in peers {
        d.peer(p).discover();
    }
    host::register(
        d.kernel(),
        Manifest::new("observer")
            .observes::<Gate>()
            .observes::<First>()
            .observes::<Notice>()
            .observes::<Around>()
            .observes::<Broadcast>(),
        move |c| {
            c.on::<Gate>(move |v| Ok(Some(*v + base)))?;
            c.on::<First>(move |v| Box::pin(async move { Ok(Some(*v + base)) }))?;
            c.on::<Around>(|step| Box::pin(async move { Ok(step.payload + step.next().await?) }))?;
            let n = count.clone();
            c.on::<Notice>(move |v| {
                n.fetch_add(*v as usize, Ordering::SeqCst);
                Ok(())
            })?;
            let n = count.clone();
            c.on::<Broadcast>(move |v| {
                let n = n.clone();
                Box::pin(async move {
                    n.fetch_add(*v as usize, Ordering::SeqCst);
                    Ok(())
                })
            })?;
            Ok(())
        },
    )?;
    d.start(Target::from_ids(&["observer"])).await
}
async fn relay(id: &str, both: bool) -> Result<Node> {
    let mut n = NodeBuilder::new(id, id);
    n.peer("a").transit();
    if both {
        n.peer("d").transit();
    } else {
        n.peer("d").discover();
    }
    n.start(Target::default()).await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_modes_over_a_diamond_deliver_once_then_failover_and_withdraw() -> Result<()> {
    let n = Arc::new(AtomicUsize::default());
    let a = source(&["b", "c"]).await?;
    let b = relay("b", true).await?;
    let c = relay("c", true).await?;
    let d = endpoint("d", &["b", "c"], 1, n.clone()).await?;
    let (ab, ba) = connect(&a, &b).await?;
    let (ac, ca) = connect(&a, &c).await?;
    let (bd, db) = connect(&b, &d).await?;
    let (cd, dc) = connect(&c, &d).await?;
    wait(&a, "b", 5).await?;
    wait(&a, "c", 5).await?;
    assert!(
        a.status("b")?
            .listeners
            .iter()
            .all(|e| e.path == ["d", "b"])
    );
    let h = a.kernel().service::<DriverService>("app").unwrap();
    let driver = DriverService::bind(&h);
    assert_eq!(driver.run().await?, [8, 11, 24]);
    assert_eq!(n.load(Ordering::SeqCst), 11);
    driver.ping(5)?;
    timeout(Duration::from_secs(3), async {
        while n.load(Ordering::SeqCst) < 16 {
            tokio::task::yield_now().await
        }
    })
    .await?;
    tokio::try_join!(bd.close(), db.wait())?;
    wait(&a, "b", 0).await?;
    assert_eq!(driver.run().await?, [8, 11, 24]);
    assert_eq!(n.load(Ordering::SeqCst), 27);
    d.set_target(Target::default()).await?;
    wait(&a, "c", 0).await?;
    assert_eq!(driver.run().await?, [42, 42, 15]);
    assert_eq!(n.load(Ordering::SeqCst), 27);
    tokio::try_join!(
        cd.close(),
        dc.wait(),
        ab.close(),
        ba.wait(),
        ac.close(),
        ca.wait()
    )?;
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctx_filter_selects_remote_listener_by_connection() -> Result<()> {
    let a = source(&["b", "c"]).await?;
    let b = endpoint("b", &["a"], 10, Default::default()).await?;
    let c = endpoint("c", &["a"], 20, Default::default()).await?;
    let (ab, ba) = connect(&a, &b).await?;
    let (ac, ca) = connect(&a, &c).await?;
    let h = a.kernel().service::<DriverService>("app").unwrap();
    let driver = DriverService::bind(&h);
    assert_eq!(driver.decide(a.event_component("c")?)?, Some(21));
    assert_eq!(driver.decide(a.event_component("b")?)?, Some(11));
    assert_eq!(driver.decide("local-only")?, None);
    tokio::try_join!(ac.close(), ca.wait())?;
    assert_eq!(driver.decide(a.event_component("c")?)?, None);
    tokio::try_join!(ab.close(), ba.wait())?;
    Ok(())
}
#[tokio::test]
async fn transit_requires_approval_on_both_legs() -> Result<()> {
    let a = source(&["b"]).await?;
    let b = relay("b", false).await?;
    let d = endpoint("d", &["b"], 1, Default::default()).await?;
    let (bd, db) = connect(&b, &d).await?;
    let (ab, ba) = connect(&a, &b).await?;
    assert_eq!(b.status("d")?.listeners.len(), 5);
    assert!(a.status("b")?.listeners.is_empty());
    tokio::try_join!(bd.close(), db.wait(), ab.close(), ba.wait())?;
    Ok(())
}

#[service(wire, key = "back", version = "1.0")]
trait Back {
    fn visit(&self, value: u32) -> Result<u32>;
}
impl Back for Actions {
    fn visit(&self, value: u32) -> Result<u32> {
        Ok(value + 1)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_once_listener_can_call_back_synchronously_and_withdraw_without_a_registry_edit()
-> Result<()> {
    let mut a = NodeBuilder::new("a", "a");
    let mut b = NodeBuilder::new("b", "b");
    a.peer("b").discover();
    b.peer("a").discover();
    let (result, mut answer) = tokio::sync::mpsc::channel(2);
    host::register(
        a.kernel(),
        Manifest::new("act")
            .emits::<Notice>()
            .provide::<DriverService>(0)
            .provide::<BackService>(0),
        |c| {
            c.provide::<BackService>(Actions)?;
            c.provide::<DriverService>(Actions)
        },
    )?;
    host::register(
        b.kernel(),
        Manifest::new("listener")
            .observes::<Notice>()
            .inject::<BackService>(0),
        move |c| {
            let result = result.clone();
            c.once_with_ctx::<Notice>(move |ctx, input| {
                result.try_send(ctx.back().visit(*input)?)?;
                Ok(())
            })?;
            Ok(())
        },
    )?;
    let a = a.start(Target::from_ids(&["act"])).await?;
    let b = b.start(Target::from_ids(&["listener"])).await?;
    let (c, d) = connect(&a, &b).await?;
    let mut watch = a.watch("b")?;
    timeout(
        Duration::from_secs(3),
        watch.wait_for(|s| s.listeners.iter().any(|l| l.topic == "notice")),
    )
    .await??;
    let driver = a.kernel().service::<DriverService>("a").ok_or("driver")?;
    DriverService::bind(&driver).ping(7)?;
    assert_eq!(
        timeout(Duration::from_secs(3), answer.recv()).await?,
        Some(8)
    );
    timeout(
        Duration::from_secs(3),
        watch.wait_for(|s| s.listeners.is_empty() && s.ready),
    )
    .await??;
    assert!(b.status("a")?.ready);
    tokio::try_join!(c.close(), d.wait())?;
    Ok(())
}

// Force both frames to arrive while the synchronous observer is running.
// A later decision must not collide with or pass the earlier notification.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordered_notice_precedes_next_request_without_stalling_link_io() -> Result<()> {
    let a = source(&["b"]).await?;
    let mut b = NodeBuilder::new("b", "b");
    b.peer("a").discover();
    let (arrived, mut seen) = tokio::sync::mpsc::channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let gate = Arc::new(std::sync::Mutex::new(released));
    host::register(
        b.kernel(),
        Manifest::new("serial-observer")
            .observes::<Notice>()
            .observes::<Gate>(),
        move |ctx| {
            let arrived = arrived.clone();
            let gate = gate.clone();
            let finished = Arc::new(AtomicUsize::default());
            let count = finished.clone();
            ctx.on::<Notice>(move |v| {
                arrived.try_send(())?;
                tokio::task::block_in_place(|| {
                    gate.lock().unwrap().recv_timeout(Duration::from_secs(5))
                })?;
                count.store(*v as usize, Ordering::SeqCst);
                Ok(())
            })?;
            ctx.on::<Gate>(move |v| Ok(Some(*v + finished.load(Ordering::SeqCst) as u32)))?;
            Ok(())
        },
    )?;
    let b = b.start(Target::from_ids(&["serial-observer"])).await?;
    let (ab, ba) = connect(&a, &b).await?;
    wait(&a, "b", 2).await?;
    let driver = a.kernel().service::<DriverService>("app").unwrap();
    DriverService::bind(&driver).ping(11)?;
    assert_eq!(
        timeout(Duration::from_secs(3), seen.recv()).await?,
        Some(())
    );
    let peer = a.event_component("b")?;
    let query = tokio::task::spawn_blocking(move || DriverService::bind(&driver).decide(peer));
    timeout(Duration::from_secs(3), async {
        while !query.is_finished() && b.link_load("a").unwrap().unwrap().incoming == 0 {
            tokio::task::yield_now().await
        }
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        !query.is_finished(),
        "the second event overtook the notification"
    );
    assert_eq!(b.link_load("a")?.unwrap().incoming, 1);
    release.send(())?;
    assert_eq!(timeout(Duration::from_secs(3), query).await???, Some(12));
    tokio::try_join!(ab.close(), ba.wait())?;
    Ok(())
}

#[tokio::test]
async fn private_topics_cannot_be_reintroduced_with_explicit_grants() -> Result<()> {
    for receive in [true, false] {
        let mut b = NodeBuilder::new("a", "a");
        let peer = b.peer("b").discover().private("notice")?;
        if receive {
            peer.receive_event::<Notice>()?;
        } else {
            peer.send_event::<Notice>()?;
        }
        assert!(b.start(Target::default()).await.is_err());
    }
    Ok(())
}
