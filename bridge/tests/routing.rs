#![cfg(feature = "routing")]

use bridge::{
    Connection, Node, NodeBuilder, OutcomeUnknown, Result,
    routing::{Delivery, Drain, Member, Pool},
};
use plugin_sdk::{
    host::{self, ServiceHandle, Target},
    prelude::*,
    routing::{DiscoveryService, InstanceId, RouteError, Snapshot},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::time::{sleep, timeout};

type Id = &'static str;

#[service(key = "executor", version = "2.1", wire)]
trait Executor {
    async fn echo(&self, ctx: &Ctx<'_, Call>, message: String) -> Result<String>;
    async fn secret(&self) -> Result<()>;
}

// The authenticated invocation wakes its dispatch future on cancellation.
async fn wait_cancelled(ctx: &Ctx<'_, Call>) {
    std::future::poll_fn(|_| {
        if ctx.cancelled() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
}

#[derive(Default, Clone)]
struct Log {
    calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    cancellation_seen: Arc<tokio::sync::Notify>,
    finish: Arc<tokio::sync::Notify>,
}

struct Execute(Id, Log);
impl Executor for Execute {
    async fn echo(&self, ctx: &Ctx<'_, Call>, message: String) -> Result<String> {
        self.1.calls.fetch_add(1, Ordering::SeqCst);
        if message == "identity" {
            return Ok(Delivery::current(ctx)
                .unwrap()
                .instance()
                .as_str()
                .to_owned());
        }
        if message == "lost" {
            return Err(RouteError::Unavailable.into());
        }
        let address = if self.0 == "fast" {
            "executor@2[fast]"
        } else {
            "executor@2"
        };
        assert_eq!(Delivery::current(ctx).unwrap().service(), address);
        if message == "hold" || message == "cancel-running" {
            self.1.started.notify_one();
            if message == "cancel-running" {
                wait_cancelled(ctx).await;
                self.1.cancellation_seen.notify_one();
            }
            self.1.finish.notified().await;
        }
        Ok(format!("{}:{message}", self.0))
    }
    async fn secret(&self) -> Result<()> {
        panic!("ungranted method executed")
    }
}

#[service(key = "client", version = "1.0")]
trait Client {
    async fn direct(&self, ctx: &Ctx<'_, Call>, id: InstanceId, text: String) -> Result<String>;
    async fn limited(
        &self,
        ctx: &Ctx<'_, Call>,
        id: InstanceId,
        budget: Duration,
    ) -> Result<String>;
    async fn view(&self, ctx: &Ctx<'_, Call>) -> Result<Snapshot>;
    async fn watch(&self, ctx: &Ctx<'_, Call>, previous: Snapshot) -> Result<Snapshot>;
    async fn secret(&self, ctx: &Ctx<'_, Call>, id: InstanceId) -> Result<()>;
    async fn unselected(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

// Identical SDK calls for local, remote and mixed products.
struct Plugin(Id);
impl Client for Plugin {
    async fn direct(&self, ctx: &Ctx<'_, Call>, id: InstanceId, text: String) -> Result<String> {
        ctx.at::<ExecutorService>(self.0, &id)?.echo(text).await
    }
    async fn limited(
        &self,
        ctx: &Ctx<'_, Call>,
        id: InstanceId,
        budget: Duration,
    ) -> Result<String> {
        ctx.with_timeout(budget)
            .at::<ExecutorService>(self.0, &id)?
            .echo("hold".into())
            .await
    }
    async fn view(&self, ctx: &Ctx<'_, Call>) -> Result<Snapshot> {
        ctx.instances(self.0).await
    }
    async fn watch(&self, ctx: &Ctx<'_, Call>, previous: Snapshot) -> Result<Snapshot> {
        ctx.watch_instances(self.0, previous).await
    }
    async fn secret(&self, ctx: &Ctx<'_, Call>, id: InstanceId) -> Result<()> {
        ctx.at::<ExecutorService>(self.0, &id)?.secret().await
    }
    async fn unselected(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        ctx.get_named::<ExecutorService>(self.0)?
            .unwrap()
            .echo("missing".into())
            .await
    }
}

const CONTROLLERS: &[Id] = &["c1", "c2", "c3", "c4"];
const WORKERS: &[Id] = &["w1", "w2", "w3", "w4", "w5"];
const TENANTS: [(Id, Id, Id); 2] = [
    ("red", "red.router", "red.entry"),
    ("blue", "blue.router", "blue.entry"),
];

fn profile(name: Id, namespace: &str) -> Result<Pool<ExecutorService>> {
    Pool::new(name, namespace, &["echo"])
}

fn plugin(builder: &mut NodeBuilder, id: Id, name: Id, alias: Id) -> Result<()> {
    host::register(
        builder.kernel(),
        Manifest::new(id)
            .inject_named::<DiscoveryService>(name, 0)
            .inject_named::<ExecutorService>(name, 1)
            .provide_named::<ClientService>(alias, 0),
        move |ctx| ctx.provide_named::<ClientService>(alias, Plugin(name)),
    )?;
    Ok(())
}

fn target() -> Target {
    Target::from_ids(&[
        "red.router",
        "red.entry",
        "blue.router",
        "blue.entry",
        "denied",
    ])
}

async fn controller(id: Id) -> Result<Node> {
    let mut b = NodeBuilder::new(id, "controllers");
    for (name, router, caller) in TENANTS {
        profile(name, name)?.consume(&mut b, router, &[caller], WORKERS)?;
        plugin(&mut b, caller, name, name)?;
    }
    plugin(&mut b, "denied", "blue", "denied")?;
    b.start(target()).await
}

fn client(node: &Node, name: Id) -> ServiceHandle<ClientService> {
    node.kernel()
        .service_named::<ClientService>(node.scope(), name)
        .expect("controller active")
}

fn worker_target() -> Target {
    Target::from_ids(&["executor", "red.router", "blue.router"])
}

async fn worker(id: Id, log: Log) -> Result<(Node, Drain)> {
    let mut b = NodeBuilder::new(id, "workers");
    let shared = log.clone();
    host::register(
        b.kernel(),
        Manifest::new("executor").provide::<ExecutorService>(1),
        move |ctx| ctx.provide::<ExecutorService>(Execute(id, shared.clone())),
    )?;
    let mut drains = Vec::new();
    for (name, router, _) in TENANTS {
        drains.push(profile(name, name)?.provide(&mut b, router, CONTROLLERS)?);
    }
    Ok((b.start(worker_target()).await?, drains.remove(0)))
}

async fn connect(a: &Node, b: &Node) -> Result<(Connection, Connection)> {
    let (left, right) = tokio::io::duplex(1024);
    let (x, y) = tokio::try_join!(
        a.attach_authenticated(b.id(), left),
        b.attach_authenticated(a.id(), right)
    )?;
    tokio::try_join!(x.ready(), y.ready())?;
    Ok((x, y))
}

#[tokio::test(start_paused = true)]
async fn foreign_pool_and_router_cursors_resync_even_when_members_match() -> Result<()> {
    let a = controller("c1").await?;
    let b = controller("c2").await?;
    let first_handle = client(&a, "red");
    let other_handle = client(&a, "blue");
    let replica_handle = client(&b, "red");
    let first = ClientService::bind(&first_handle);
    let baseline = first.view().await?;
    let deadline = Duration::from_millis(50);
    for handle in [&other_handle, &replica_handle] {
        let resync = timeout(
            deadline,
            ClientService::bind(handle).watch(baseline.clone()),
        )
        .await??;
        assert!(resync.same_members(&baseline));
        assert!(!resync.same_cursor(&baseline));
        assert!(resync.observation.unwrap().resynced);
    }
    assert!(
        timeout(deadline, first.watch(baseline.clone()))
            .await
            .is_err()
    );
    let mut legacy = baseline.clone();
    legacy.observation = None;
    assert!(timeout(deadline, first.watch(legacy)).await.is_err());
    a.set_target(Target::default()).await?;
    a.set_target(target()).await?;
    let reloaded_handle = client(&a, "red");
    let reloaded = ClientService::bind(&reloaded_handle);
    let resync = timeout(deadline, reloaded.watch(baseline.clone())).await??;
    assert!(resync.same_members(&baseline));
    assert!(!resync.same_cursor(&baseline));
    assert!(resync.observation.unwrap().resynced);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stale_locators_share_only_a_complete_live_sample() -> Result<()> {
    let a = controller("c1").await?;
    let log = Log::default();
    let (one, _) = worker("w1", log.clone()).await?;
    let (two, _) = worker("w2", log.clone()).await?;
    let _first = connect(&a, &one).await?;
    let _second = connect(&a, &two).await?;
    let h = client(&a, "red");
    let api = ClientService::bind(&h);
    for n in 0..16 {
        let id = InstanceId::from_host(format!("stale-{n}"));
        let error = api.direct(id, "stale".into()).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<RouteError>(),
            Some(&RouteError::Unavailable)
        );
    }
    assert_eq!(log.calls.load(Ordering::SeqCst), 0);
    assert_eq!(a.routing_stats().probes, 2);
    let (three, _) = worker("w3", log.clone()).await?;
    let _third = connect(&a, &three).await?;
    assert_eq!(api.view().await?.candidates.len(), 3);
    assert_eq!(a.routing_stats().probes, 5);
    tokio::time::advance(Duration::from_millis(51)).await;
    assert_eq!(api.view().await?.candidates.len(), 3);
    assert_eq!(a.routing_stats().probes, 8);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn directed_probes_are_scoped_and_preserve_other_locators() -> Result<()> {
    let original = controller("c1").await?;
    let cold = controller("c2").await?;
    let log = Log::default();
    let (one, _) = worker("w1", log.clone()).await?;
    let (two, _) = worker("w2", log.clone()).await?;
    let _a = connect(&original, &one).await?;
    let _b = connect(&original, &two).await?;
    let _c = connect(&cold, &one).await?;
    let _d = connect(&cold, &two).await?;
    let ids = ClientService::bind(&client(&original, "red"))
        .view()
        .await?
        .candidates;
    let sibling = ClientService::bind(&client(&original, "blue"))
        .view()
        .await?
        .candidates;
    assert_eq!((ids.len(), sibling.len()), (2, 2));
    let handle = client(&cold, "red");
    let api = ClientService::bind(&handle);
    assert_eq!(cold.routing_stats().probes, 0);
    // A real ID from a different pool points to the very same host. Receipt
    // of its Inspect response still cannot authorize the wrong activation.
    let error = api
        .direct(sibling[0].instance.clone(), "wrong".into())
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<RouteError>(),
        Some(&RouteError::Unavailable)
    );
    assert_eq!(log.calls.load(Ordering::SeqCst), 0);
    assert_eq!(cold.routing_stats().probes, 1);
    // A complete observation on this exact grant can answer a repeated
    // stale locator for 50ms without sending another packet or a payload.
    for _ in 0..15 {
        let error = api
            .direct(sibling[0].instance.clone(), "wrong".into())
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<RouteError>(),
            Some(&RouteError::Unavailable)
        );
    }
    assert_eq!(
        (
            cold.routing_stats().probes,
            cold.routing_stats().sample_hits
        ),
        (1, 15)
    );
    for _ in 0..2 {
        for c in &ids {
            let actual = api.direct(c.instance.clone(), "identity".into()).await?;
            assert_eq!(actual, c.instance.as_str());
        }
        assert_eq!(cold.routing_stats().probes, 2);
    }
    // The most recent single-peer reply cannot stand in for a pool list.
    assert_eq!(api.view().await?.candidates.len(), 2);
    assert_eq!(cold.routing_stats().probes, 4);
    assert_eq!(log.calls.load(Ordering::SeqCst), 4);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn silent_cold_target_does_not_block_another_target_or_a_list() -> Result<()> {
    let log = Log::default();
    let (slow, _) = worker("w1", log.clone()).await?;
    let (live, _) = worker("w2", log.clone()).await?;
    let original = controller("c1").await?;
    let _one = connect(&original, &slow).await?;
    let original_handle = client(&original, "red");
    let reader = ClientService::bind(&original_handle);
    let a = reader.view().await?.candidates.remove(0).instance;
    let _two = connect(&original, &live).await?;
    let b = reader
        .view()
        .await?
        .candidates
        .into_iter()
        .find(|c| c.instance != a)
        .unwrap()
        .instance;
    let mut builder = NodeBuilder::new("c2", "controllers");
    builder.kernel().service_channel(
        "client",
        host::ChannelLimits::new(8.try_into()?, host::QueueLimits::NONE),
    );
    profile("red", "red")?.consume(&mut builder, "router", &["client"], WORKERS)?;
    plugin(&mut builder, "client", "red", "red")?;
    let cold = builder
        .start(Target::from_ids(&["router", "client"]))
        .await?;
    let _healthy = connect(&cold, &live).await?;
    // Forward only the handshake. Wait for a real probe before sending
    // new work to the same router through a different authenticated peer.
    let (left, mut inbound) = tokio::io::duplex(8192);
    let (mut outbound, right) = tokio::io::duplex(8192);
    let _silent = tokio::select! {
        result = async {
            let (x, y) = tokio::try_join!(
                cold.attach_authenticated(slow.id(), left),
                slow.attach_authenticated(cold.id(), right)
            )?;
            tokio::try_join!(x.ready(), y.ready())?;
            Result::Ok((x, y))
        } => result?,
        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => panic!("closed"),
    };
    let handle = client(&cold, "red");
    let api = ClientService::bind(&handle);
    let start = tokio::time::Instant::now();
    let first = api.direct(a.clone(), "stalled".into());
    let others = async {
        use tokio::io::AsyncReadExt;
        assert!(inbound.read(&mut [0u8; 8192]).await? > 0);
        assert_eq!(cold.routing_stats().probes, 1);
        let healthy = async {
            let answer = timeout(
                Duration::from_millis(120),
                api.direct(b.clone(), "identity".into()),
            )
            .await;
            println!(
                "new target during a stalled cold lookup: {:?} {answer:?}",
                start.elapsed()
            );
            assert_eq!(answer.expect("unrelated cold lookup blocked")?, b.as_str());
            let view = timeout(Duration::from_millis(550), api.view()).await??;
            assert_eq!((view.candidates.len(), view.unconfirmed), (1, 1));
            assert_eq!(view.candidates[0].instance, b);
            Result::Ok(())
        };
        let (same, done) = tokio::join!(api.direct(a, "also stalled".into()), healthy);
        done?;
        Result::Ok(same)
    };
    let (first, second) = tokio::join!(first, others);
    for result in [first, second?] {
        assert_eq!(
            result.unwrap_err().downcast_ref::<RouteError>(),
            Some(&RouteError::Unavailable)
        );
    }
    assert!(start.elapsed() <= Duration::from_millis(2010));
    let stats = cold.routing_stats();
    assert_eq!((stats.probes, stats.joined_searches), (4, 1));
    assert_eq!(log.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn incomplete_sample_does_not_hide_a_recovering_peer() -> Result<()> {
    let a = controller("c1").await?;
    let b = controller("c2").await?;
    let log = Log::default();
    let (one, _) = worker("w1", log.clone()).await?;
    let (two, _) = worker("w2", log.clone()).await?;
    let _known = connect(&b, &two).await?;
    let id = ClientService::bind(&client(&b, "red"))
        .view()
        .await?
        .candidates
        .remove(0)
        .instance;
    let _healthy = connect(&a, &one).await?;

    // Pump this connection only during handshake and direct lookup.
    // The intervening snapshot times out on just this peer.
    let (left, mut inbound) = tokio::io::duplex(4096);
    let (mut outbound, right) = tokio::io::duplex(4096);
    let pump = tokio::io::copy_bidirectional(&mut inbound, &mut outbound);
    tokio::pin!(pump);
    let _delayed = tokio::select! {
        result = async {
            let (x, y) = tokio::try_join!(
                a.attach_authenticated(two.id(), left),
                two.attach_authenticated(a.id(), right)
            )?;
            tokio::try_join!(x.ready(), y.ready())?;
            Result::Ok((x, y))
        } => result?,
        result = &mut pump => panic!("early disconnect: {result:?}"),
    };
    let handle = client(&a, "red");
    let api = ClientService::bind(&handle);
    let partial = api.view().await?;
    assert_eq!((partial.candidates.len(), partial.unconfirmed), (1, 1));
    let coverage = partial.observation.unwrap().coverage;
    assert_eq!(
        (coverage.connecting, coverage.unanswered, coverage.deferred),
        (3, 1, 0)
    );
    let reply = tokio::select! {
        result = api.direct(id, "resume".into()) => result?,
        result = &mut pump => panic!("early disconnect: {result:?}"),
    };
    assert_eq!(reply, "w2:resume");
    // Two list probes, then just w2 to confirm the supplied locator.
    assert_eq!(a.routing_stats().probes, 3);
    assert_eq!(log.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn queue_timing_counts_only_granted_waiters_across_connections() -> Result<()> {
    // One tenant, three independent callers. Only the provider's execution
    // service is saturated. Its admission delay must travel over the gateway.
    let mut builder = NodeBuilder::new("w1", "workers");
    let log = Log::default();
    let shared = log.clone();
    builder.kernel().service_channel(
        "executor",
        host::ChannelLimits::new(
            std::num::NonZeroUsize::new(1).unwrap(),
            host::QueueLimits::new(4, 65536)?,
        ),
    );
    host::register(
        builder.kernel(),
        Manifest::new("executor").provide::<ExecutorService>(1),
        move |ctx| ctx.provide::<ExecutorService>(Execute("w1", shared.clone())),
    )?;
    let _drain = profile("red", "red")?.provide(&mut builder, "gate", CONTROLLERS)?;
    let host = builder
        .start(Target::from_ids(&["executor", "gate"]))
        .await?;
    let a = controller("c1").await?;
    let b = controller("c2").await?;
    let c = controller("c3").await?;
    let _connections = (
        connect(&a, &host).await?,
        connect(&b, &host).await?,
        connect(&c, &host).await?,
    );
    let handles = [client(&a, "red"), client(&b, "red"), client(&c, "red")];
    let [blocker, caller, observer] = handles.each_ref().map(ClientService::bind);
    let sample = async || -> Result<bridge::routing::Candidate> {
        observer
            .view()
            .await?
            .candidates
            .pop()
            .ok_or("missing candidate".into())
    };
    let before = sample().await?;
    let id = before.instance.clone();
    assert_eq!(before.queue_handoffs, 0);
    assert_eq!(before.mean_queue_wait_since(&before), None);
    let wait_for_queue = async |expected| -> Result<()> {
        loop {
            let view = sample().await?;
            if view.running == 1 && view.queued == expected {
                assert_eq!(view.queue_handoffs, 0);
                assert_eq!(view.available, 0);
                return Ok(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(5), async {
        // Drop the first call after the handler has started. The handler
        // observes cancellation and keeps the only slot until it returns.
        tokio::select! {
            _=log.started.notified()=>{},
            early=blocker.direct(id.clone(), "cancel-running".into())=>panic!("blocking call returned {early:?}"),
        }
        log.cancellation_seen.notified().await;
        wait_for_queue(0).await?;
        // A second cancellation before handler entry withdraws the waiter.
        {
            let cancelled = caller.direct(id.clone(), "withdrawn".into());
            tokio::select! {
                status=wait_for_queue(1)=>status?,
                early=cancelled=>panic!("withdrawn call returned {early:?}"),
            }
        }
        wait_for_queue(0).await?;
        let next = caller.direct(id.clone(), "next".into());
        tokio::pin!(next);
        tokio::select! {
            status=wait_for_queue(1)=>status?,
            early=&mut next=>panic!("queued call returned {early:?}"),
        }
        sleep(Duration::from_millis(35)).await;
        log.finish.notify_one();
        assert_eq!(next.await?, "w1:next");
        loop {
            let after = sample().await?;
            if after.queue_handoffs != 0 {
                assert_eq!(after.queue_handoffs, 1);
                assert_eq!(after.peak_queue_wait_us, after.queue_wait_us);
                assert!(after.mean_queue_wait_since(&before).unwrap() >= Duration::from_millis(30));
                assert_eq!(before.mean_queue_wait_since(&after), None);
                let mut other = before.clone();
                other.instance = InstanceId::from_host("replacement".into());
                assert_eq!(after.mean_queue_wait_since(&other), None);
                return Result::Ok(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

#[tokio::test]
async fn explicit_route_uses_the_declared_method_and_never_falls_back() -> Result<()> {
    let a = controller("c1").await?;
    let (b, drain) = worker("w1", Log::default()).await?;
    let handle = client(&a, "red");
    let api = ClientService::bind(&handle);
    assert!(api.view().await?.candidates.is_empty());
    let (_first, _second) = connect(&a, &b).await?;
    let view = api.view().await?;
    assert_eq!(view.candidates.len(), 1);
    let id = view.candidates[0].instance.clone();
    assert!(view.candidates[0].available > 0);
    assert!(api.unselected().await.is_err());
    assert_eq!(api.direct(id.clone(), "typed".into()).await?, "w1:typed");
    assert!(
        ClientService::bind(&client(&a, "denied"))
            .direct(id.clone(), "no".into())
            .await
            .is_err()
    );
    assert!(api.secret(id.clone()).await.is_err());
    assert!(
        ClientService::bind(&client(&a, "denied"))
            .view()
            .await
            .is_err()
    );
    assert!(
        ClientService::bind(&client(&a, "blue"))
            .direct(id.clone(), "two".into())
            .await
            .is_err()
    );
    let blue = client(&a, "blue");
    let authorized = ClientService::bind(&blue)
        .view()
        .await?
        .candidates
        .remove(0);
    // The destination and method are both valid. Only the caller is wrong.
    assert!(
        ClientService::bind(&client(&a, "denied"))
            .direct(authorized.instance, "forbidden".into())
            .await
            .is_err()
    );
    // The caller still has the pre-drain view. The fixed peer must
    // reject this unbound call before a watcher receives the new view.
    drain.stop_new_bindings();
    let err = api.direct(id.clone(), "late".into()).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<RouteError>(),
        Some(&RouteError::Draining)
    );
    let change = timeout(Duration::from_secs(3), api.watch(view.clone())).await??;
    assert!(change.revision > view.revision && change.candidates[0].draining);
    drain.begin();
    assert!(api.direct(id, "two".into()).await.is_err());
    Ok(())
}

#[tokio::test]
async fn old_peer_missing_grant_and_plain_export_are_rejected() -> Result<()> {
    let mut a = NodeBuilder::new("c1", "controllers");
    for (name, router, caller, peers) in [
        ("red", "red.router", "red.entry", WORKERS),
        ("only", "only.router", "only.entry", &["w1"][..]),
    ] {
        profile(name, name)?.consume(&mut a, router, &[caller], peers)?;
        plugin(&mut a, caller, name, name)?;
    }
    let a = a
        .start(Target::from_ids(&[
            "red.router",
            "red.entry",
            "only.router",
            "only.entry",
        ]))
        .await?;
    let mut b = NodeBuilder::new("w1", "workers");
    b.peer("c1").discover();
    let b = b.start(Target::default()).await?;
    let (_x, _y) = connect(&a, &b).await?;
    let partial = ClientService::bind(&client(&a, "red")).view().await?;
    assert!(partial.candidates.is_empty() && !partial.complete());
    assert_eq!(
        partial.observation.unwrap().coverage.connecting,
        WORKERS.len() - 1
    );
    let err = ClientService::bind(&client(&a, "only"))
        .view()
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<RouteError>(),
        Some(&RouteError::Unsupported)
    );

    let mut b = NodeBuilder::new("w2", "workers");
    b.peer("c1").export::<ExecutorService>()?;
    profile("red", "red")?.provide(&mut b, "gateway", &["c1"])?;
    assert!(b.start(Target::default()).await.is_err());
    assert!(Pool::<ExecutorService>::new("red", "red", &["typo"]).is_err());
    assert!(Pool::<ExecutorService>::new("red", "red", &["echo", "echo"]).is_err());
    Ok(())
}

#[path = "routing/fanout.rs"]
mod fanout;

#[path = "routing/source.rs"]
mod source;

#[path = "routing/membership.rs"]
mod membership;

#[cfg(all(unix, feature = "tls", feature = "cli"))]
#[path = "routing/cluster.rs"]
mod cluster;

#[tokio::test]
async fn route_deadline_distinguishes_queued_from_potentially_executed() -> Result<()> {
    let a = controller("c1").await?;
    let log = Log::default();
    let (b, _) = worker("w1", log.clone()).await?;
    let _link = connect(&a, &b).await?;
    let handle = client(&a, "red");
    let api = ClientService::bind(&handle);
    let id = api.view().await?.candidates.remove(0).instance;
    // Nothing could have started before the router acquired its own permit.
    let early = api.limited(id.clone(), Duration::ZERO).await.unwrap_err();
    assert_eq!(early.to_string(), "deadline_exceeded");
    assert_eq!(
        std::future::ready(Result::<()>::Err(early))
            .classified()
            .await
            .unwrap_err()
            .kind,
        plugin_sdk::routing::FailureKind::DeadlineExceeded
    );
    assert_eq!(log.calls.load(Ordering::SeqCst), 0);
    // The remote handler entered and cannot return before the deadline.
    let late = api
        .limited(id.clone(), Duration::from_millis(350))
        .await
        .unwrap_err();
    log.finish.notify_one();
    assert_eq!(log.calls.load(Ordering::SeqCst), 1);
    assert!(late.is::<OutcomeUnknown>(), "{late:?}");
    assert_eq!(
        std::future::ready(Result::<()>::Err(late))
            .classified()
            .await
            .unwrap_err()
            .kind,
        plugin_sdk::routing::FailureKind::OutcomeUnknown
    );
    assert_eq!(api.direct(id, "next".into()).await?, "w1:next");
    assert_eq!(log.calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn ambiguous_execution_is_never_replayed_or_treated_as_rejection() -> Result<()> {
    let a = controller("c1").await?;
    let log = Log::default();
    let (b, _) = worker("w1", log.clone()).await?;
    let (other, _) = worker("w2", log.clone()).await?;
    let _links = (connect(&a, &b).await?, connect(&a, &other).await?);
    let h = client(&a, "red");
    let api = ClientService::bind(&h);
    let to = api.view().await?.candidates.remove(0).instance;
    let error = api.direct(to, "lost".into()).await.unwrap_err();
    assert!(error.is::<OutcomeUnknown>(), "{error:?}");
    assert_eq!(log.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[cfg(all(feature = "tls", feature = "process"))]
#[path = "routing/affinity.rs"]
mod affinity;
