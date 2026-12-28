//! A real Kernel, activated provider and authenticated test stream per member.
//! No guest or mTLS cost is included here. Measure the routing layer in isolation.
use super::*;
use tokio::io::DuplexStream;

struct Fleet {
    entry: Node,
    providers: Vec<Node>,
    links: Vec<(Connection, Connection)>,
    paused: Vec<(DuplexStream, DuplexStream)>,
    log: Log,
}

fn members(n: usize) -> Vec<Member> {
    (0..n)
        .map(|i| Member::new(&format!("p{i:04}"), "workers", "first").import("jobs"))
        .collect()
}

impl Fleet {
    async fn new(n: usize, paused: usize) -> Result<Self> {
        let mut builder = NodeBuilder::new("entry", "fronts");
        builder.routing_capacity(n)?;
        builder.kernel().service_channel(
            "client",
            host::ChannelLimits::new(16.try_into()?, host::QueueLimits::NONE),
        );
        let pool = profile("jobs", "customers")?;
        pool.consume(&mut builder, "proxy", &["client"], &[])?;
        plugin(&mut builder, "client", "jobs", "jobs")?;
        let entry = builder
            .start(Target::from_ids(&["proxy", "client"]))
            .await?;
        entry.set_routing_members(1, members(n)).await?;
        let mut fleet = Self {
            entry,
            providers: vec![],
            links: vec![],
            paused: vec![],
            log: Log::default(),
        };
        for (i, m) in members(n).into_iter().enumerate() {
            let mut b = NodeBuilder::new(m.id, "workers");
            let log = fleet.log.clone();
            host::register(
                b.kernel(),
                Manifest::new("service").provide::<ExecutorService>(1),
                move |ctx| ctx.provide::<ExecutorService>(Execute("job", log.clone())),
            )?;
            pool.provide(&mut b, "gate", &["entry"])?;
            let peer = b.start(Target::from_ids(&["service", "gate"])).await?;
            let link = if i < paused {
                let (left, mut a) = tokio::io::duplex(8192);
                let (mut b, right) = tokio::io::duplex(8192);
                let pair = tokio::select! {
                    result = async {
                        let (x, y) = tokio::try_join!(
                            fleet.entry.attach_authenticated(peer.id(), left),
                            peer.attach_authenticated(fleet.entry.id(), right),
                        )?;
                        tokio::try_join!(x.ready(), y.ready())?;
                        Result::Ok((x, y))
                    } => result?,
                    result = tokio::io::copy_bidirectional(&mut a, &mut b) =>
                        panic!("closed during handshake: {result:?}"),
                };
                fleet.paused.push((a, b));
                pair
            } else {
                connect(&fleet.entry, &peer).await?
            };
            fleet.providers.push(peer);
            fleet.links.push(link);
        }
        Ok(fleet)
    }
}

#[tokio::test]
async fn a_connected_dynamic_member_can_lose_its_last_provider() -> Result<()> {
    let fleet = Fleet::new(1, 0).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let node = &fleet.providers[0];
    let first = api.view().await?;
    let old = first.candidates[0].instance.clone();
    let epoch = fleet.entry.status(node.id())?.epoch;
    let revision = fleet.entry.routing_members().0;

    node.set_target(Target::default()).await?;
    let empty = timeout(Duration::from_secs(3), api.watch(first.clone())).await??;
    assert!(empty.candidates.is_empty() && empty.revision > first.revision);
    assert_eq!(empty.unconfirmed, 0);
    let error = api.direct(old.clone(), "retired".into()).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<RouteError>(),
        Some(&RouteError::Unavailable)
    );
    assert!(api.view().await?.candidates.is_empty());

    node.set_target(Target::from_ids(&["service", "gate"]))
        .await?;
    let next = timeout(Duration::from_secs(3), api.watch(empty.clone())).await??;
    assert_eq!(next.candidates.len(), 1);
    let fresh = next.candidates[0].instance.clone();
    assert!(next.revision > empty.revision && old != fresh);
    assert_eq!(fleet.entry.routing_members().0, revision);
    assert_eq!(fleet.entry.status(node.id())?.epoch, epoch);
    let error = api.direct(old, "stale".into()).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<RouteError>(),
        Some(&RouteError::Unavailable)
    );
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 0);
    assert_eq!(api.direct(fresh, "new".into()).await?, "job:new");
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn silent_prefix_cannot_consume_one_probe_window_per_batch() -> Result<()> {
    let fleet = Fleet::new(65, 64).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let start = tokio::time::Instant::now();
    let partial = api.view().await?;
    let elapsed = start.elapsed();
    assert_eq!((partial.candidates.len(), partial.unconfirmed), (1, 64));
    assert!(
        elapsed <= Duration::from_millis(510),
        "sample took {elapsed:?}"
    );
    let id = partial.candidates[0].instance.clone();
    assert_eq!(api.direct(id.clone(), "ok".into()).await?, "job:ok");
    let start = tokio::time::Instant::now();
    let err = api
        .direct(InstanceId::from_host("expired".into()), "stale".into())
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<RouteError>(),
        Some(&RouteError::Unavailable)
    );
    let locate = start.elapsed();
    println!("64 unresponsive, 1 healthy: list={elapsed:?} missing-id={locate:?}");
    assert!(locate <= Duration::from_millis(2010));
    assert_eq!(fleet.entry.routing_stats().failed_probes, 128);
    assert_eq!(fleet.entry.routing_stats().probes, 130);
    // A partial view cannot authorize delivery after withdrawal.
    fleet.entry.set_routing_members(2, vec![]).await?;
    assert!(api.direct(id, "stale".into()).await.is_err());
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release scale measurement with separate kernels (no TLS or VM)"]
async fn measure_large_dynamic_pool() -> Result<()> {
    use std::time::Instant;
    let n: usize = std::env::var("ROUTING_MEMBERS")
        .unwrap_or_else(|_| "1024".into())
        .parse()?;
    assert!((2..=4096).contains(&n));
    let started = Instant::now();
    let fleet = Fleet::new(n, 0).await?;
    let ready = started.elapsed();
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let sample = Instant::now();
    let view = api.view().await?;
    let discovery = sample.elapsed();
    assert_eq!((view.candidates.len(), view.unconfirmed), (n, 0));
    let initial = fleet.entry.routing_stats();
    assert_eq!(initial.probes, n as u64);
    let mut latencies = Vec::new();
    for candidate in &view.candidates {
        let before = Instant::now();
        assert_eq!(
            api.direct(candidate.instance.clone(), "run".into()).await?,
            "job:run"
        );
        latencies.push(before.elapsed().as_micros());
    }
    latencies.sort_unstable();
    let stats = fleet.entry.routing_stats();
    assert_eq!(stats.probes, initial.probes);
    assert_eq!(stats.locator_hits, n as u64);
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), n);
    let start = Instant::now();
    fleet.entry.set_routing_members(2, members(n / 2)).await?;
    let smaller = api.view().await?;
    let retired = start.elapsed();
    assert_eq!((smaller.candidates.len(), smaller.unconfirmed), (n / 2, 0));
    let gone = view
        .candidates
        .iter()
        .find(|old| {
            !smaller
                .candidates
                .iter()
                .any(|live| live.instance == old.instance)
        })
        .unwrap();
    assert!(
        api.direct(gone.instance.clone(), "gone".into())
            .await
            .is_err()
    );
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), n);
    println!(
        "dynamic-pool nodes={n} setup-ms={} discovery-us={} warm-p50-us={} warm-p95-us={} warm-p99-us={} probes={} hits={} shrink-and-sample-ms={}",
        ready.as_millis(),
        discovery.as_micros(),
        latencies[n / 2],
        latencies[n * 95 / 100],
        latencies[n * 99 / 100],
        stats.probes,
        stats.locator_hits,
        retired.as_millis()
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn list_and_directed_lookups_share_one_fanout_limit() -> Result<()> {
    let mut fleet = Fleet::new(32, 32).await?;
    // Learn a real ID, then remount the client and its proxy with an
    // empty cache. All 32 live connections are silent after the remount.
    let id = {
        let handle = client(&fleet.entry, "jobs");
        let api = ClientService::bind(&handle);
        let (a, b) = &mut fleet.paused[0];
        tokio::select! {
            result = api.view() => result?.candidates.remove(0).instance,
            _ = tokio::io::copy_bidirectional(a, b) => panic!("closed"),
        }
    };
    fleet.entry.set_target(Target::default()).await?;
    fleet
        .entry
        .set_target(Target::from_ids(&["proxy", "client"]))
        .await?;
    let handle = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&handle);
    let initial = fleet.entry.routing_stats();
    let first = api.direct(id, "never".into());
    let list = async {
        sleep(Duration::from_millis(20)).await;
        assert_eq!(fleet.entry.routing_stats().probes - initial.probes, 1);
        let sample = api.view().await?;
        assert_eq!((sample.unconfirmed, sample.candidates.len()), (32, 0));
        let during = fleet.entry.routing_stats();
        assert_eq!(during.probes - initial.probes, 32);
        assert_eq!(during.deferred_probes - initial.deferred_probes, 1);
        assert_eq!(during.failed_probes - initial.failed_probes, 31);
        Result::Ok(())
    };
    let (reply, done) = tokio::join!(first, list);
    done?;
    assert_eq!(
        reply.unwrap_err().downcast_ref::<RouteError>(),
        Some(&RouteError::Unavailable)
    );
    // Timed out calls have returned all permits.
    assert_eq!(api.view().await?.unconfirmed, 32);
    let after = fleet.entry.routing_stats();
    assert_eq!(after.probes - initial.probes, 64);
    assert_eq!(after.failed_probes - initial.failed_probes, 64);
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_older_list_cannot_erase_a_newly_confirmed_connection() -> Result<()> {
    let mut fleet = Fleet::new(2, 1).await?;
    let handle = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&handle);
    let id = api.view().await?.candidates.remove(0).instance;
    let (a, b) = fleet.links.pop().unwrap();
    fleet.entry.set_routing_members(2, members(1)).await?;
    let _ = tokio::join!(a.wait(), b.wait());
    // Start a pool scan with only the silent peer. Add the second peer
    // back on a new grant while that scan is still awaiting a response.
    let before = fleet.entry.routing_stats().probes;
    let join = async {
        sleep(Duration::from_millis(20)).await;
        assert_eq!(fleet.entry.routing_stats().probes, before + 1);
        fleet.entry.set_routing_members(3, members(2)).await?;
        let connection = connect(&fleet.entry, &fleet.providers[1]).await?;
        let answer = api.direct(id.clone(), "identity".into()).await?;
        assert_eq!(answer, id.as_str());
        Result::Ok(connection)
    };
    let (older, added) = tokio::join!(api.view(), join);
    let _connection = added?;
    assert_eq!(older?.unconfirmed, 1);
    assert_eq!(
        api.direct(id.clone(), "identity".into()).await?,
        id.as_str()
    );
    assert_eq!(fleet.entry.routing_stats().probes, before + 2);
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_live_replacement_stays_unconfirmed_until_its_own_probe() -> Result<()> {
    let mut fleet = Fleet::new(2, 1).await?;
    let handle = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&handle);
    let initial = api.view().await?;
    let id = initial.candidates[0].instance.clone();
    tokio::time::advance(Duration::from_millis(51)).await;
    let pending = api.view();
    tokio::pin!(pending);
    assert!(
        timeout(Duration::from_millis(100), &mut pending)
            .await
            .is_err()
    );
    // A healthy reply has already arrived. Replace its connection while
    // waiting for the other peer. Neither grant is a confirmed answer now.
    let (a, b) = fleet.links.pop().unwrap();
    fleet.entry.set_routing_members(2, members(1)).await?;
    let _ = tokio::join!(a.wait(), b.wait());
    fleet.entry.set_routing_members(3, members(2)).await?;
    let _new = connect(&fleet.entry, &fleet.providers[1]).await?;
    let view = pending.await?;
    assert_eq!((view.candidates.len(), view.unconfirmed), (0, 2));
    let next = api.view().await?;
    assert_eq!((next.candidates.len(), next.unconfirmed), (1, 1));
    assert_eq!(next.candidates[0].instance, id);
    assert!(initial.revision < view.revision && view.revision < next.revision);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn deferred_peers_lead_the_next_round_and_never_count_as_absent() -> Result<()> {
    // The silent prefix consumes the round. Grant 257 is live but has not
    // been probed yet. Repeating the same prefix would starve it forever.
    let fleet = Fleet::new(257, 256).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let first = api.view().await?;
    assert_eq!((first.candidates.len(), first.unconfirmed), (0, 257));
    let stats = fleet.entry.routing_stats();
    assert_eq!(stats.probes + stats.deferred_probes, 257);
    assert_eq!(stats.failed_probes, stats.probes);
    assert!(stats.deferred_probes > 0);
    tokio::time::advance(Duration::from_millis(51)).await;
    let second = api.view().await?;
    assert_eq!((second.candidates.len(), second.unconfirmed), (1, 256));
    assert!(second.revision > first.revision);
    let id = second.candidates[0].instance.clone();
    assert_eq!(api.direct(id, "live".into()).await?, "job:live");
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn lone_responder_is_rechecked_early_but_never_assumed_live() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut fleet = Fleet::new(65, 65).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let (mut a, mut b) = fleet.paused.pop().unwrap();
    let first = tokio::select! {
        result = api.view() => result?,
        _ = tokio::io::copy_bidirectional(&mut a, &mut b) => panic!("closed"),
    };
    assert_eq!((first.candidates.len(), first.unconfirmed), (1, 64));
    tokio::time::advance(Duration::from_millis(51)).await;
    // Read the actual next request before applying latency. At the tail
    // of a second or third batch a 320ms reply would miss the 500ms round.
    let delayed = async {
        let mut bytes = [0; 8192];
        let count = a.read(&mut bytes).await.unwrap();
        assert!(count > 0);
        sleep(Duration::from_millis(320)).await;
        b.write_all(&bytes[..count]).await.unwrap();
        tokio::io::copy_bidirectional(&mut a, &mut b).await
    };
    let start = tokio::time::Instant::now();
    let next = tokio::select! {
        result = api.view() => result?,
        _ = delayed => panic!("closed during probe"),
    };
    assert!(start.elapsed() <= Duration::from_millis(510));
    assert!(first.same_members(&next), "{next:?}");
    // A past response buys a probe opportunity only. All links now stall.
    tokio::time::advance(Duration::from_millis(51)).await;
    let lost = api.view().await?;
    assert_eq!((lost.candidates.len(), lost.unconfirmed), (0, 65));
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn slow_but_live_peers_each_get_a_full_window() -> Result<()> {
    use std::collections::BTreeSet;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Even if the link delay exceeds a fair share, it is below the original
    // 500 ms window. Every stable grant must get a turn at the full window.
    let mut fleet = Fleet::new(65, 65).await?;
    let mut pumps = tokio::task::JoinSet::new();
    for (mut a, mut b) in fleet.paused.drain(..) {
        pumps.spawn(async move {
            let (mut rx, mut tx) = tokio::io::split(&mut a);
            let (mut replies, mut sink) = tokio::io::split(&mut b);
            let send = async {
                let mut buffer = [0; 8192];
                loop {
                    let n = rx.read(&mut buffer).await?;
                    if n == 0 {
                        return std::io::Result::Ok(());
                    }
                    sleep(Duration::from_millis(320)).await;
                    sink.write_all(&buffer[..n]).await?;
                }
            };
            tokio::try_join!(send, tokio::io::copy(&mut replies, &mut tx)).unwrap();
        });
    }
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let mut seen = BTreeSet::new();
    for _ in 0..9 {
        let start = tokio::time::Instant::now();
        let v = api.view().await?;
        assert!(start.elapsed() <= Duration::from_millis(510));
        assert_eq!(v.candidates.len() + v.unconfirmed, 65);
        seen.extend(v.candidates.into_iter().map(|item| item.instance));
        // Flush delayed cancels and expire the 50ms cache.
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    assert_eq!(seen.len(), 65);
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn simultaneous_cold_misses_share_a_round_without_caching_absence() -> Result<()> {
    let fleet = Fleet::new(2, 1).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let started = tokio::time::Instant::now();
    let results = futures_util::future::join_all(
        (0..8).map(|i| api.direct(InstanceId::from_host(format!("gone-{i}")), "stale".into())),
    )
    .await;
    for result in results {
        assert_eq!(
            result.unwrap_err().downcast_ref::<RouteError>(),
            Some(&RouteError::Unavailable)
        );
    }
    let elapsed = started.elapsed();
    let stats = fleet.entry.routing_stats();
    println!(
        "8 overlapping cold misses with one silent peer: {elapsed:?}, probes={}",
        stats.probes
    );
    assert!(elapsed <= Duration::from_millis(2010));
    assert_eq!(
        (stats.probes, stats.failed_probes, stats.joined_searches),
        (2, 1, 7)
    );
    // A call starting after the incomplete round must probe again immediately.
    assert!(
        api.direct(InstanceId::from_host("gone-9".into()), "stale".into())
            .await
            .is_err()
    );
    assert_eq!(fleet.entry.routing_stats().probes, 4);
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "exercise the capacity limit under CPU contention"]
async fn bounded_rounds_cover_a_stable_pool_under_pressure() -> Result<()> {
    use std::collections::BTreeSet;
    use std::time::Instant;
    let count = 4096;
    let fleet = Fleet::new(count, 0).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let mut active = BTreeSet::new();
    for n in [count, count / 2] {
        if n < count {
            fleet.entry.set_routing_members(2, members(n)).await?;
        }
        let started = Instant::now();
        // Union is a test oracle ONLY because membership is fixed inside
        // this loop. The API continues to return one current observation.
        let mut observed = BTreeSet::new();
        for pass in 1..=12 {
            let start = Instant::now();
            let before = fleet.entry.routing_stats();
            let view = api.view().await?;
            let after = fleet.entry.routing_stats();
            let sample: BTreeSet<_> = view.candidates.into_iter().map(|c| c.instance).collect();
            assert_eq!(sample.len() + view.unconfirmed, n);
            let found = sample.len();
            observed.extend(sample);
            println!(
                "{}",
                serde_json::json!({
                    "size":n, "round":pass, "confirmed":found, "unconfirmed":view.unconfirmed,
                    "observed":observed.len(), "elapsed_ms":start.elapsed().as_millis(),
                    "probes":after.probes - before.probes,
                    "deferred":after.deferred_probes - before.deferred_probes,
                    "timed_out_or_failed":after.failed_probes - before.failed_probes,
                })
            );
            if observed.len() == n {
                break;
            }
            sleep(Duration::from_millis(60)).await;
        }
        assert_eq!(observed.len(), n);
        let elapsed = started.elapsed();
        let probes = fleet.entry.routing_stats().probes;
        for id in &observed {
            assert_eq!(
                api.direct(id.clone(), "identity".into()).await?,
                id.as_str()
            );
        }
        assert_eq!(probes, fleet.entry.routing_stats().probes);
        if n < count {
            assert!(observed.is_subset(&active));
            let retired = active.difference(&observed).next().unwrap().clone();
            assert!(api.direct(retired, "stale".into()).await.is_err());
        }
        active = observed;
        println!(
            "{}",
            serde_json::json!({"size":n, "coverage_ms":elapsed.as_millis(), "exact_calls":n})
        );
    }
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), count + count / 2);
    Ok(())
}

// Virtual time separates a wake on a real publication from the slower
// reconciliation timer. Hold the same authenticated sessions throughout.
#[tokio::test(start_paused = true)]
async fn quiet_watch_joins_one_round_and_wakes_for_last_offer() -> Result<()> {
    let fleet = Fleet::new(3, 0).await?;
    let a = &fleet.entry;
    let h = client(a, "jobs");
    let api = ClientService::bind(&h);
    let before = api.view().await?;
    let ids = |s: &Snapshot| {
        s.candidates
            .iter()
            .map(|c| c.instance.clone())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let originals = ids(&before);
    assert_eq!(originals.len(), 3);
    let node = &fleet.providers[0];
    let epoch = a.status(node.id())?.epoch;
    // The first sample is fresh for the watch, not a reuse of view().
    tokio::time::advance(Duration::from_millis(51)).await;
    let baseline = a.routing_stats().probes + 3;
    let watches = futures_util::future::try_join_all((0..4).map(|_| api.watch(before.clone())));
    tokio::pin!(watches);
    for revision in 2..=7 {
        // A source may publish a fresh revision of the exact same list.
        a.set_routing_members(revision, members(3)).await?;
        assert!(
            timeout(Duration::from_millis(100), &mut watches)
                .await
                .is_err()
        );
    }
    assert_eq!(a.routing_stats().probes, baseline, "polled a stable pool");
    node.set_target(Target::default()).await?;
    let after = timeout(Duration::from_millis(180), watches).await??;
    assert_eq!(after.len(), 4);
    assert!(after.iter().all(|s| {
        s.revision > before.revision
            && s.unconfirmed == 0
            && ids(s).len() == 2
            && ids(s).is_subset(&originals)
            && s.same_members(&after[0])
    }));
    assert_eq!(a.routing_stats().probes, baseline + 2);
    let again = api.watch(after[0].clone());
    tokio::pin!(again);
    assert!(
        timeout(Duration::from_millis(100), &mut again)
            .await
            .is_err()
    );
    node.set_target(Target::from_ids(&["service", "gate"]))
        .await?;
    let fresh = timeout(Duration::from_millis(180), again).await??;
    assert_eq!(fresh.candidates.len(), 3);
    assert_eq!(ids(&fresh).intersection(&originals).count(), 2);
    assert_eq!(a.status(node.id())?.epoch, epoch);
    assert_eq!(a.routing_members().0, 7);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn withdrawn_unanswered_member_cannot_keep_a_locator() -> Result<()> {
    let mut fleet = Fleet::new(2, 1).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let (mut a, mut b) = fleet.paused.pop().unwrap();
    let first = tokio::select! {
        result = api.view() => result?,
        r = tokio::io::copy_bidirectional(&mut a, &mut b) => panic!("closed: {r:?}")
    };
    assert_eq!(first.candidates.len(), 2);
    tokio::time::advance(Duration::from_millis(51)).await;
    let before = fleet.entry.routing_stats();
    let next = api.view();
    tokio::pin!(next);
    assert!(
        timeout(Duration::from_millis(100), &mut next)
            .await
            .is_err()
    );
    assert_eq!(fleet.entry.routing_stats().probes, before.probes + 2);
    // The peer was reachable at sampling time. Withdraw its import
    // while the list is still waiting for its reply.
    fleet
        .entry
        .set_routing_members(2, members(2).split_off(1))
        .await?;
    let after = next.await?;
    let stats = fleet.entry.routing_stats();
    assert_eq!(stats.failed_probes, before.failed_probes + 1);
    assert_eq!(stats.retained_locators, before.retained_locators);
    assert_eq!((after.candidates.len(), after.unconfirmed), (1, 0));
    let retired = first
        .candidates
        .into_iter()
        .find(|c| c.instance != after.candidates[0].instance)
        .unwrap();
    let err = api
        .direct(retired.instance, "retired".into())
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<RouteError>(),
        Some(&RouteError::Unavailable)
    );
    assert_eq!(fleet.log.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn watch_reconciles_a_silent_link_then_recovers_without_a_catalog() -> Result<()> {
    let mut fleet = Fleet::new(2, 1).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let (mut a, mut b) = fleet.paused.pop().unwrap();
    let first = tokio::select! {
        result = api.view() => result?,
        r = tokio::io::copy_bidirectional(&mut a, &mut b) => panic!("closed: {r:?}")
    };
    assert_eq!(first.candidates.len(), 2);
    let started = tokio::time::Instant::now();
    let partial = timeout(Duration::from_millis(600), api.watch(first.clone())).await??;
    assert!((Duration::from_millis(500)..=Duration::from_millis(590)).contains(&started.elapsed()));
    assert_eq!((partial.candidates.len(), partial.unconfirmed), (1, 1));
    let recovered = tokio::select! {
        result = timeout(Duration::from_millis(200), api.watch(partial)) => result??,
        r = tokio::io::copy_bidirectional(&mut a, &mut b) => panic!("closed: {r:?}")
    };
    assert!(recovered.same_members(&first));
    assert_eq!(recovered.revision, first.revision + 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn staggered_watchers_reuse_the_latest_completed_probe() -> Result<()> {
    let fleet = Fleet::new(1, 0).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let before = api.view().await?;
    let first = api.watch(before.clone());
    tokio::pin!(first);
    assert!(
        timeout(Duration::from_millis(330), &mut first)
            .await
            .is_err()
    );
    assert_eq!(fleet.entry.routing_stats().probes, 2);
    // The second caller gets a fresh probe at 330 ms. The first caller
    // should then wait until 1330 ms instead of launching one at 1050 ms.
    let both = async { tokio::try_join!(first, api.watch(before.clone())) };
    tokio::pin!(both);
    assert!(
        timeout(Duration::from_millis(800), &mut both)
            .await
            .is_err()
    );
    assert_eq!(fleet.entry.routing_stats().probes, 3);
    assert!(
        timeout(Duration::from_millis(450), &mut both)
            .await
            .is_err()
    );
    assert_eq!(fleet.entry.routing_stats().probes, 4);
    fleet.providers[0].set_target(Target::default()).await?;
    let (a, b) = timeout(Duration::from_millis(180), both).await??;
    assert_eq!((a.candidates.len(), a.unconfirmed), (0, 0));
    assert!(a.revision > before.revision && a.same_members(&b));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn silent_loss_after_a_healthy_refresh_is_still_detected() -> Result<()> {
    let mut fleet = Fleet::new(2, 1).await?;
    let h = client(&fleet.entry, "jobs");
    let api = ClientService::bind(&h);
    let (mut a, mut b) = fleet.paused.pop().unwrap();
    let first = tokio::select! {
        result = api.view() => result?,
        r = tokio::io::copy_bidirectional(&mut a, &mut b) => panic!("closed: {r:?}")
    };
    assert_eq!(first.candidates.len(), 2);
    let wait = api.watch(first.clone());
    tokio::pin!(wait);
    tokio::select! {
        r = &mut wait => panic!("unexpected membership change: {r:?}"),
        r = tokio::io::copy_bidirectional(&mut a, &mut b) => panic!("closed: {r:?}"),
        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    assert_eq!(fleet.entry.routing_stats().probes, 4);
    let started = tokio::time::Instant::now();
    let partial = timeout(Duration::from_millis(1500), wait).await??;
    assert!(started.elapsed() >= Duration::from_millis(1400));
    assert_eq!((partial.candidates.len(), partial.unconfirmed), (1, 1));
    assert!(partial.revision > first.revision);
    Ok(())
}
