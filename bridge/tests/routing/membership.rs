use super::*;
use plugin_sdk::host::ComponentSelection;

// Two unrelated contracts, provided in opposite directions on one connection.
// No component, service or alias is reserved for a particular product role.
#[service(key = "symbols", version = "1.0", wire)]
trait Symbols {
    async fn count(&self, text: String) -> Result<usize>;
}

struct Counter;
impl Symbols for Counter {
    async fn count(&self, text: String) -> Result<usize> {
        Ok(text.chars().count())
    }
}

struct Format;
impl Executor for Format {
    async fn echo(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<String> {
        let view = ctx.instances("metrics").await?;
        let target = view.accepting().next().ok_or("no counter")?;
        let counter = ctx.at::<SymbolsService>("metrics", &target.instance)?;
        Ok(format!("length={}", counter.count(text).await?))
    }

    async fn secret(&self) -> Result<()> {
        panic!("not granted")
    }
}

fn counter(b: &mut NodeBuilder) -> Result<()> {
    host::register(
        b.kernel(),
        Manifest::new("counter").provide::<SymbolsService>(0),
        |ctx| ctx.provide::<SymbolsService>(Counter),
    )?;
    Ok(())
}

fn format(b: &mut NodeBuilder) -> Result<()> {
    host::register(
        b.kernel(),
        Manifest::new("format")
            .inject_named::<SymbolsService>("metrics", 0)
            .inject_named::<DiscoveryService>("metrics", 0)
            .provide::<ExecutorService>(1),
        |ctx| ctx.provide::<ExecutorService>(Format),
    )?;
    Ok(())
}

fn peer_b() -> Member {
    Member::new("B", "b", "pod-2")
        .import("text")
        .export("metrics")
}

async fn pair() -> Result<(Node, Node)> {
    let symbols = Pool::<SymbolsService>::new("metrics", "tenant-1", &["count"])?;
    let text = profile("text", "trusted")?;
    let mut a = NodeBuilder::new("A", "a");
    let mut b = NodeBuilder::new("B", "b");
    a.routing_capacity(2)?;
    b.routing_capacity(2)?;
    counter(&mut a)?;
    format(&mut b)?;
    symbols.provide(&mut a, "publish", &[])?;
    symbols.consume(&mut b, "subscribe", &["format"], &[])?;
    text.consume(&mut a, "subscribe", &["use"], &[])?;
    text.provide(&mut b, "publish", &[])?;
    plugin(&mut a, "use", "text", "text")?;
    let a = a
        .start(Target::from_ids(&[
            "publish",
            "subscribe",
            "counter",
            "use",
        ]))
        .await?;
    let b = b
        .start(Target::new(&[
            ComponentSelection::new("format"),
            ComponentSelection::new("subscribe"),
            ComponentSelection::new("publish"),
        ]))
        .await?;
    b.set_routing_members(
        1,
        vec![
            Member::new("A", "a", "pod-1")
                .export("text")
                .import("metrics"),
        ],
    )
    .await?;
    Ok((a, b))
}

#[tokio::test(start_paused = true)]
async fn authorized_connecting_coverage_distinguishes_empty_after_churn() -> Result<()> {
    let (a, _b) = pair().await?;
    let handle = client(&a, "text");
    let api = ClientService::bind(&handle);
    let empty = api.view().await?;
    assert!(empty.candidates.is_empty() && empty.complete());

    let export_only = Member::new("other", "other", "pod-3").export("metrics");
    a.set_routing_members(1, vec![export_only.clone()]).await?;
    assert!(api.view().await?.same_cursor(&empty));
    a.set_routing_members(2, vec![export_only.clone(), peer_b()])
        .await?;
    let pending = api.view().await?;
    assert!(pending.candidates.is_empty() && !pending.complete());
    assert_eq!(pending.unconfirmed, 0);
    assert_eq!(pending.observation.unwrap().coverage.connecting, 1);

    a.set_routing_members(3, vec![export_only]).await?;
    let resync = timeout(Duration::from_millis(50), api.watch(empty.clone())).await??;
    assert!(resync.same_members(&empty) && resync.complete());
    assert!(resync.revision > empty.revision);
    assert!(resync.observation.unwrap().resynced);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_plugin_local_and_remote_with_two_simultaneous_directions() -> Result<()> {
    let mut local = NodeBuilder::new("L", "local");
    counter(&mut local)?;
    format(&mut local)?;
    Pool::<SymbolsService>::new("metrics", "tenant-1", &["count"])?.local(
        &mut local,
        "in-process",
        &["format"],
    )?;
    let local = local
        .start(Target::from_ids(&["format", "counter", "in-process"]))
        .await?;
    let local_handle = local.kernel().service::<ExecutorService>("local").unwrap();
    let text = "同一插件🌍".to_string();
    let expected = ExecutorService::bind(&local_handle)
        .echo(text.clone())
        .await?;
    assert_eq!(expected, "length=5");

    let (a, b) = pair().await?;
    let h = client(&a, "text");
    let api = ClientService::bind(&h);
    assert!(api.view().await?.candidates.is_empty());
    assert!(a.peers().next().is_none());
    assert!(connect(&a, &b).await.is_err());
    a.set_routing_members(1, vec![peer_b()]).await?;
    let (_out, _in) = connect(&a, &b).await?;
    let candidate = api.view().await?.candidates.remove(0);
    let id = candidate.instance;
    assert_eq!(api.direct(id.clone(), text.clone()).await?, expected);
    assert!(a.set_routing_members(1, vec![]).await.is_err());
    assert!(
        a.set_routing_members(2, vec![peer_b(), peer_b()])
            .await
            .is_err()
    );
    assert!(
        a.set_routing_members(2, vec![peer_b().import("missing")])
            .await
            .is_err()
    );
    assert_eq!(a.routing_members(), (1, vec![peer_b()]));
    let mut draining = peer_b();
    draining.draining = true;
    a.set_routing_members(4, vec![draining]).await?;
    assert!(api.view().await?.candidates[0].draining);
    let err = api.direct(id.clone(), text.clone()).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<RouteError>(),
        Some(&RouteError::Draining)
    );
    a.set_routing_members(6, vec![peer_b()]).await?;
    assert_eq!(api.direct(id.clone(), text.clone()).await?, expected);
    a.set_routing_members(7, vec![]).await?;
    assert!(api.view().await?.candidates.is_empty());
    assert!(api.direct(id.clone(), text.clone()).await.is_err());
    assert!(a.status("B").is_err());
    assert!(a.set_routing_members(5, vec![peer_b()]).await.is_err());
    assert!(connect(&a, &b).await.is_err());
    // A new member may reuse an address. Dropping one direction's grant must
    // invalidate both the old connection and its service advertisements.
    a.set_routing_members(8, vec![Member::new("B", "b", "pod-3").export("metrics")])
        .await?;
    let (_out2, _in2) = connect(&a, &b).await?;
    assert!(api.view().await?.candidates.is_empty());
    assert!(api.direct(id, text).await.is_err());
    Ok(())
}

#[tokio::test]
async fn link_diagnostics_follow_incarnation_and_drain_independently() -> Result<()> {
    let (a, b) = pair().await?;
    a.set_routing_members(1, vec![peer_b()]).await?;
    let _first = connect(&a, &b).await?;
    let (first, initial) = a.routing_links();
    assert_eq!((first, initial.len()), (1, 1));
    let live = &initial[0];
    assert_eq!(live.id, "B");
    assert_eq!(live.incarnation, "pod-2");
    assert!(live.status.ready && live.status.connected && !live.draining);

    let mut next = peer_b();
    next.draining = true;
    a.set_routing_members(2, vec![next.clone()]).await?;
    let (second, draining) = a.routing_links();
    assert_eq!(second, 2);
    assert!(draining[0].draining);
    assert_eq!(draining[0].status.epoch, live.status.epoch);

    next.incarnation = "pod-3".into();
    a.set_routing_members(3, vec![next]).await?;
    let (third, replaced) = a.routing_links();
    assert_eq!(third, 3);
    assert_eq!(replaced[0].incarnation, "pod-3");
    assert!(!replaced[0].status.connected && !replaced[0].status.ready);
    assert!(replaced[0].status.services.is_empty());
    let _second = connect(&a, &b).await?;
    let (_, current) = a.routing_links();
    assert_eq!(current[0].incarnation, "pod-3");
    assert_ne!(current[0].status.epoch, live.status.epoch);
    assert!(current[0].status.ready && current[0].draining);
    a.set_routing_members(4, vec![]).await?;
    assert_eq!(a.routing_links(), (4, vec![]));
    assert_eq!(live.incarnation, "pod-2");
    assert!(live.status.ready && !live.draining);
    Ok(())
}

#[tokio::test]
async fn stale_hello_cannot_reenter_a_reused_member_slot() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (a, b) = pair().await?;
    a.set_routing_members(1, vec![peer_b()]).await?;
    let (s, mut first) = tokio::io::duplex(4096);
    let old = a.clone();
    let pending = tokio::spawn(async move { old.attach_authenticated("B", s).await });
    // Read one byte to establish that admission started under revision 1.
    let byte = first.read_u8().await?;
    let mut replaced = peer_b();
    replaced.incarnation = "different-pod".into();
    a.set_routing_members(2, vec![replaced]).await?;
    let (mut relay, t) = tokio::io::duplex(4096);
    relay.write_u8(byte).await?;
    let forwarding =
        tokio::spawn(async move { tokio::io::copy_bidirectional(&mut first, &mut relay).await });
    let remote = b.attach_authenticated("A", t).await;
    assert!(pending.await?.is_err());
    drop(remote);
    forwarding.abort();
    assert!(!a.status("B")?.connected);
    let (_x, _y) = connect(&a, &b).await?;
    assert!(a.status("B")?.ready);
    Ok(())
}

#[tokio::test]
async fn named_service_and_ordinary_sibling_remain_independent() -> Result<()> {
    let source = profile("public", "shared")?.named_service("fast")?;
    let mut a = NodeBuilder::new("A", "a");
    let mut b = NodeBuilder::new("B", "b");
    plugin(&mut a, "use", "public", "public")?;
    source.consume(&mut a, "router", &["use"], &["B"])?;
    source.provide(&mut b, "gateway", &["A"])?;
    let log = Log::default();
    host::register(
        b.kernel(),
        Manifest::new("bundle")
            .provide_named::<ExecutorService>("fast", 1)
            .provide_named::<ExecutorService>("slow", 1),
        move |ctx| {
            ctx.provide_named::<ExecutorService>("fast", Execute("fast", log.clone()))?;
            ctx.provide_named::<ExecutorService>("slow", Execute("slow", log.clone()))
        },
    )?;
    b.peer("A")
        .export_methods::<ExecutorService>(Some("slow"), &["echo"])?;
    let target = Target::new(&[
        ComponentSelection::new("bundle"),
        source.provider_selection("gateway"),
    ]);
    let a = a.start(Target::from_ids(&["router", "use"])).await?;
    let b = b.start(target.clone()).await?;
    let (_out, _in) = connect(&a, &b).await?;
    let grants = a.status("B")?.services;
    assert!(grants.iter().any(|s| s.name.as_deref() == Some("slow")));
    assert!(!grants.iter().any(|s| s.name.as_deref() == Some("fast")));
    let h = client(&a, "public");
    let api = ClientService::bind(&h);
    let instance = api.view().await?.candidates.remove(0).instance;
    assert_eq!(
        api.direct(instance.clone(), "one".into()).await?,
        "fast:one"
    );
    b.set_target(target.isolate::<ExecutorService>(Some("fast")))
        .await?;
    assert!(api.direct(instance, "private".into()).await.is_err());
    assert!(
        a.status("B")?
            .services
            .iter()
            .any(|s| s.name.as_deref() == Some("slow"))
    );
    Ok(())
}

#[service(key = "select", version = "1.0")]
trait Select {
    async fn choose(&self, ctx: &Ctx<'_, Call>, pin: Option<InstanceId>) -> Result<InstanceId>;
}

enum Policy {
    RoundRobin(AtomicUsize),
    Load,
}

impl Select for Policy {
    async fn choose(&self, ctx: &Ctx<'_, Call>, pin: Option<InstanceId>) -> Result<InstanceId> {
        if let Some(id) = pin {
            return Ok(id);
        }
        let view = ctx.instances("red").await?;
        let candidates = view.accepting().collect::<Vec<_>>();
        if candidates.is_empty() {
            return Err("no candidates".into());
        }
        let selected = match self {
            Policy::RoundRobin(next) => {
                candidates[next.fetch_add(1, Ordering::SeqCst) % candidates.len()]
            }
            Policy::Load => candidates
                .into_iter()
                .min_by_key(|c| c.running + c.queued)
                .unwrap(),
        };
        Ok(selected.instance.clone())
    }
}

// A held local call changes the load synchronously. Advance virtual time
// across several refreshes before initiating a real membership change.
#[tokio::test(start_paused = true)]
async fn watch_skips_load_until_drain() -> Result<()> {
    let mut builder = NodeBuilder::new("local", "studio");
    let log = Log::default();
    let local = log.clone();
    host::register(
        builder.kernel(),
        Manifest::new("here").provide::<ExecutorService>(1),
        move |ctx| ctx.provide::<ExecutorService>(Execute("here", local.clone())),
    )?;
    plugin(&mut builder, "entry", "red", "red")?;
    let drain = profile("red", "red")?.local(&mut builder, "proxy", &["entry"])?;
    let node = builder
        .start(Target::from_ids(&["entry", "proxy", "here"]))
        .await?;
    let h = client(&node, "red");
    let api = ClientService::bind(&h);
    let before = api.view().await?;
    let id = before.candidates[0].instance.clone();
    let copy = client(&node, "red");
    let running =
        tokio::spawn(async move { ClientService::bind(&copy).direct(id, "hold".into()).await });
    timeout(Duration::from_secs(2), log.started.notified()).await?;
    let loaded = api.view().await?;
    assert_eq!(loaded.candidates[0].running, 1);
    assert_ne!(before, loaded);
    assert!(before.same_members(&loaded));
    let (change, ()) = tokio::join!(timeout(Duration::from_secs(3), api.watch(before)), async {
        sleep(Duration::from_secs(1)).await;
        drain.begin();
    });
    let changed = change??;
    assert_eq!(changed.revision, loaded.revision + 1);
    assert!(changed.candidates[0].draining);
    log.finish.notify_one();
    running.await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_strategy_only_affects_new_objects() -> Result<()> {
    let log = Log::default();
    let mut builder = NodeBuilder::new("c1", "controllers");
    profile("red", "red")?.consume(
        &mut builder,
        "routing",
        &["entry", "rr", "load"],
        &["w1", "w2"],
    )?;
    plugin(&mut builder, "entry", "red", "red")?;
    for name in ["rr", "load"] {
        host::register(
            builder.kernel(),
            Manifest::new(name)
                .provide::<SelectService>(0)
                .inject_named::<DiscoveryService>("red", 0),
            move |ctx| {
                ctx.provide::<SelectService>(if name == "rr" {
                    Policy::RoundRobin(AtomicUsize::new(0))
                } else {
                    Policy::Load
                })
            },
        )?;
    }
    let c = builder
        .start(Target::from_ids(&["entry", "routing", "rr"]))
        .await?;
    let (w1, _) = worker("w1", log.clone()).await?;
    let (w2, _) = worker("w2", log.clone()).await?;
    let _first = connect(&c, &w1).await?;
    let _second = connect(&c, &w2).await?;
    let h = client(&c, "red");
    let api = ClientService::bind(&h);
    let view = api.view().await?;
    let select = || c.kernel().service::<SelectService>(c.scope()).unwrap();
    let old = select();
    let rr = SelectService::bind(&old);
    let original = rr.choose(None).await?;
    let second = rr.choose(None).await?;
    assert_eq!(view.candidates[0].instance, original);
    assert_eq!(view.candidates[1].instance, second);
    let locator = original.clone();
    let copy = client(&c, "red");
    let running = tokio::spawn(async move {
        ClientService::bind(&copy)
            .direct(locator, "hold".into())
            .await
    });
    timeout(Duration::from_secs(5), log.started.notified()).await?;
    // Wait for the actual load sample instead of guessing when the
    // previous sample will expire under network and executor contention.
    let loaded = timeout(Duration::from_secs(5), async {
        loop {
            let next = api.view().await?;
            if next
                .candidates
                .first()
                .is_some_and(|c| c.instance == original && c.running == 1)
            {
                return Result::Ok(next);
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert!(loaded.same_members(&view));
    assert_eq!(loaded.revision, view.revision);
    assert_eq!(loaded.candidates[0].running, 1);
    c.set_target(Target::from_ids(&["entry", "routing", "load"]))
        .await?;
    assert!(rr.choose(None).await.is_err());
    let next = select();
    let by_load = SelectService::bind(&next);
    let third = by_load.choose(None).await?;
    assert_eq!(third, second);
    assert_eq!(by_load.choose(Some(original.clone())).await?, original);
    log.finish.notify_one();
    running.await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_unrelated_assembly_keeps_routes_but_provider_replacement_rotates_them()
-> Result<()> {
    let a = controller("c1").await?;
    let mut builder = NodeBuilder::new("w1", "workers");
    for id in ["old", "fresh"] {
        host::register(
            builder.kernel(),
            Manifest::new(id).provide::<ExecutorService>(1),
            move |ctx| ctx.provide::<ExecutorService>(Execute(id, Log::default())),
        )?;
    }
    let barrier = Log::default();
    let gate = barrier.clone();
    host::register_async(builder.kernel(), Manifest::new("independent"), move |_| {
        let gate = gate.clone();
        Box::pin(async move {
            gate.started.notify_one();
            gate.finish.notified().await;
            Ok(())
        })
    })?;
    profile("red", "red")?.provide(&mut builder, "export", &["c1"])?;
    let b = builder.start(Target::from_ids(&["old", "export"])).await?;
    let (out, _in) = connect(&a, &b).await?;
    let h = client(&a, "red");
    let api = ClientService::bind(&h);
    let original = api.view().await?.candidates.remove(0).instance;
    let change = b.set_target(Target::from_ids(&["old", "export", "independent"]));
    tokio::pin!(change);
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = barrier.started.notified() => (),
            _ = &mut change => panic!("candidate was not staged"),
        }
    })
    .await?;
    assert_eq!(
        timeout(
            Duration::from_secs(3),
            api.direct(original.clone(), "live".into())
        )
        .await??,
        "old:live"
    );
    barrier.finish.notify_one();
    change.await?;
    assert_eq!(api.view().await?.candidates[0].instance, original);
    // Swap only the implementation, retaining the gateway root in the target.
    b.set_target(Target::from_ids(&["fresh", "export", "independent"]))
        .await?;
    let fresh = timeout(Duration::from_secs(4), async {
        loop {
            if let Ok(view) = api.view().await
                && let Some(c) = view.candidates.first()
                && c.instance != original
            {
                break c.instance.clone();
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert!(api.direct(original, "late".into()).await.is_err());
    assert_eq!(api.direct(fresh, "next".into()).await?, "fresh:next");
    assert_eq!(out.epoch(), a.status("w1")?.epoch);
    Ok(())
}

#[tokio::test]
async fn one_view_contains_local_and_remote_without_implicit_fallback() -> Result<()> {
    let mut builder = NodeBuilder::new("c1", "controllers");
    let calls = Log::default();
    let local = calls.clone();
    host::register(
        builder.kernel(),
        Manifest::new("here").provide::<ExecutorService>(1),
        move |ctx| ctx.provide::<ExecutorService>(Execute("here", local.clone())),
    )?;
    plugin(&mut builder, "entry", "red", "red")?;
    let gate =
        profile("red", "red")?.consume_with_local(&mut builder, "proxy", &["entry"], &["w1"])?;
    let a = builder
        .start(Target::from_ids(&["entry", "proxy", "here"]))
        .await?;
    let h = client(&a, "red");
    let api = ClientService::bind(&h);
    let first = api.view().await?;
    let here = first.candidates[0].instance.clone();
    let (b, _) = worker("w1", Log::default()).await?;
    let (x, _y) = connect(&a, &b).await?;
    let both = timeout(Duration::from_secs(3), api.watch(first)).await??;
    assert_eq!(both.candidates.len(), 2);
    let there = both
        .accepting()
        .find(|c| c.instance != here)
        .unwrap()
        .instance
        .clone();
    assert_eq!(api.direct(there.clone(), "x".into()).await?, "w1:x");
    assert_eq!(api.direct(here.clone(), "x".into()).await?, "here:x");
    x.close().await?;
    let last = timeout(Duration::from_secs(3), api.watch(both)).await??;
    assert_eq!(last.candidates.len(), 1);
    assert!(api.direct(there, "lost".into()).await.is_err());
    gate.begin();
    assert!(api.direct(here, "drained".into()).await.is_err());
    assert_eq!(calls.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn discovery_cannot_target_an_unrelated_local_import() -> Result<()> {
    let mut builder = NodeBuilder::new("c1", "controllers");
    let log = Log::default();
    let calls = log.clone();
    host::register(
        builder.kernel(),
        Manifest::new("ordinary").provide_named::<ExecutorService>("blue", 1),
        move |ctx| ctx.provide_named::<ExecutorService>("blue", Execute("wrong", calls.clone())),
    )?;
    plugin(&mut builder, "entry", "red", "red")?;
    profile("red", "red")?.consume(&mut builder, "proxy", &["entry"], &["w1"])?;
    let a = builder
        .start(Target::new(&[
            ComponentSelection::new("entry")
                .bind_dependency::<ExecutorService>(Some("red"), Some("blue")),
            ComponentSelection::new("proxy"),
            ComponentSelection::new("ordinary"),
        ]))
        .await?;
    let (b, _) = worker("w1", Log::default()).await?;
    let _live = connect(&a, &b).await?;
    let h = client(&a, "red");
    let api = ClientService::bind(&h);
    let id = api.view().await?.candidates.remove(0).instance;
    assert!(api.direct(id, "denied".into()).await.is_err());
    assert_eq!(log.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn same_lease_remote_drain_wakes_a_cached_observer() -> Result<()> {
    let a = controller("c1").await?;
    let (w, gate) = worker("w1", Log::default()).await?;
    let _link = connect(&a, &w).await?;
    let h = client(&a, "red");
    let api = ClientService::bind(&h);
    let before = api.view().await?;
    let link = a.status("w1")?;
    let wait = api.watch(before.clone());
    tokio::pin!(wait);
    // The old view is still in the 50 ms sample cache at notification.
    assert!(timeout(Duration::from_millis(10), &mut wait).await.is_err());
    // Isolate the actual publication wake from the initial cached read.
    assert!(
        timeout(Duration::from_millis(140), &mut wait)
            .await
            .is_err()
    );
    let cached = api.view().await?;
    assert!(cached.same_members(&before));
    gate.stop_new_bindings();
    let after = timeout(Duration::from_millis(120), wait).await??;
    assert_eq!(before.candidates[0].instance, after.candidates[0].instance);
    assert!(after.candidates[0].draining);
    assert_eq!(after.revision, before.revision + 1);
    let next = a.status("w1")?;
    assert_eq!(next.epoch, link.epoch);
    assert_eq!(next.services, link.services);
    assert_eq!(a.routing_stats().probes, 4);
    Ok(())
}
