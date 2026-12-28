//! A product fixture, deliberately outside Bridge. Each replica runs this
//! test executable in its own OS process. Only operator commands use stdio.
//! All service calls use the typed plugin API over mutually authenticated TLS.
use super::*;
use bridge::{
    Tls,
    routing::{Network, NodeRecord, SourceState},
};
use std::{fs, path::PathBuf};
use tokio::{net::TcpListener, process::Command};
struct Certificates(PathBuf);
impl Drop for Certificates {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_demand_mtls_reuses_a_busy_link_and_reopens_after_idle() -> Result<()> {
    let pool = profile("calls", "shared")?;
    let mut a = NodeBuilder::new("c1", "front");
    let mut b = NodeBuilder::new("w1", "back");
    a.routing_capacity(2)?;
    a.kernel().service_channel(
        "client",
        host::ChannelLimits::new(8.try_into()?, host::QueueLimits::NONE),
    );
    b.routing_capacity(1)?;
    plugin(&mut a, "client", "calls", "calls")?;
    pool.consume(&mut a, "proxy", &["client"], &[])?;
    let log = Log::default();
    let remote = log.clone();
    host::register(
        b.kernel(),
        Manifest::new("backend").provide::<ExecutorService>(1),
        move |ctx| ctx.provide::<ExecutorService>(Execute("worker", remote.clone())),
    )?;
    let _gate = pool.provide(&mut b, "gate", &[])?;
    let a = a.start(Target::from_ids(&["client", "proxy"])).await?;
    let b = b.start(Target::from_ids(&["backend", "gate"])).await?;
    let certs = Certificates(
        std::env::temp_dir().join(format!("routing-demand-{:016x}", {
            let mut random = [0u8; 8];
            getrandom::getrandom(&mut random)?;
            u64::from_ne_bytes(random)
        })),
    );
    let issued = Command::new("sh")
        .arg("verification/identities.sh")
        .arg(&certs.0)
        .args(["c1", "w1", "w2"])
        .output()
        .await?;
    assert!(issued.status.success());
    let leaf = |id: &str| fs::read(certs.0.join(id).join(format!("{id}.der")));
    let identity = |id: &str| -> Result<Tls> {
        let root = certs.0.join(id);
        Tls::new(
            fs::read(root.join("ca.der"))?,
            vec![leaf(id)?],
            fs::read(root.join(format!("{id}.key.der")))?,
        )
    };
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let address = socket.local_addr()?.to_string();
    let mut listener = Network::new(&b, identity("w1")?, Some(socket))?;
    let mut dialer = Network::new(&a, identity("c1")?, None)?;
    listener
        .apply(
            1,
            vec![
                Member::new("c1", "front", "c-v1")
                    .export("calls")
                    .accept_tls(leaf("c1")?),
            ],
        )
        .await?;
    let idle = Duration::from_millis(350);
    let member = Member::new("w1", "back", "w-v1")
        .import("calls")
        .dial_tls_on_demand(&address, "w1.test", leaf("w1")?, idle)?;
    assert!(
        dialer
            .apply(1, vec![member.clone().export("calls")])
            .await
            .is_err()
    );
    dialer.apply(1, vec![member.clone()]).await?;
    sleep(Duration::from_millis(120)).await;
    assert_eq!(a.status("w1")?.epoch, 0);
    assert!(!a.status("w1")?.connected);
    let handle = client(&a, "calls");
    let api = ClientService::bind(&handle);
    let id = api.view().await?.candidates.remove(0).instance;
    let initial = a.status("w1")?.epoch;
    let busy = api.direct(id.clone(), "hold".into());
    tokio::pin!(busy);
    timeout(Duration::from_secs(4), async {
        tokio::select! {
            _=log.started.notified()=>{},
            _=&mut busy=>panic!("call was not held"),
        }
    })
    .await?;
    dialer.apply(2, vec![member.clone()]).await?;
    sleep(idle * 2).await;
    assert!(a.status("w1")?.ready);
    assert_eq!(a.status("w1")?.epoch, initial);
    log.finish.notify_one();
    assert_eq!(busy.await?, "worker:hold");
    // A pending watch is demand, but dropping it must not pin the dialer.
    let stable = api.view().await?;
    let before = a.routing_stats().probes;
    assert!(timeout(idle * 2, api.watch(stable)).await.is_err());
    assert_eq!(a.status("w1")?.epoch, initial);
    assert!(a.status("w1")?.ready);
    assert!(a.routing_stats().probes <= before + 1);
    let mut status = a.watch("w1")?;
    timeout(Duration::from_secs(5), status.wait_for(|s| !s.connected)).await??;
    // Only w1 may wake for this ID, even when a new member in the same pool
    // accepts TCP connections but never finishes its TLS handshake.
    let unrelated = TcpListener::bind("127.0.0.1:0").await?;
    let sibling = Member::new("w2", "back", "w2-v1")
        .import("calls")
        .dial_tls_on_demand(
            &unrelated.local_addr()?.to_string(),
            "w2.test",
            leaf("w2")?,
            idle,
        )?;
    dialer.apply(3, vec![member, sibling]).await?;
    assert_eq!(api.direct(id, "awake".into()).await?, "worker:awake");
    assert_ne!(a.status("w1")?.epoch, initial);
    assert!(
        timeout(Duration::from_millis(100), unrelated.accept())
            .await
            .is_err()
    );
    assert_eq!(a.status("w2")?.epoch, 0);
    dialer.apply(4, vec![]).await?;
    assert!(a.status("w1").is_err());
    let empty = api.view().await?;
    assert!(empty.complete());

    // A real TCP listener accepts connections at the OS level but no
    // application reads the handshake. One slow endpoint must not cost a
    // fresh wake-up window for every concurrent observer.
    let stalled = TcpListener::bind("127.0.0.1:0").await?;
    let blocked = Member::new("w1", "back", "w-v2")
        .import("calls")
        .dial_tls_on_demand(
            &stalled.local_addr()?.to_string(),
            "w1.test",
            leaf("w1")?,
            idle,
        )?;
    dialer.apply(5, vec![blocked]).await?;
    let started = std::time::Instant::now();
    let results = futures_util::future::join_all((0..8).map(|_| api.view())).await;
    let elapsed = started.elapsed();
    for result in results {
        let view = result?;
        assert!(view.candidates.is_empty());
        assert_eq!(view.unconfirmed, 0); // no authenticated grant yet
        assert!(!view.complete());
        assert_eq!(view.observation.unwrap().coverage.connecting, 1);
    }
    timeout(Duration::from_secs(1), stalled.accept()).await??;
    println!("8 simultaneous views during a stalled TLS handshake: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2));
    assert_eq!(log.calls.load(Ordering::SeqCst), 2);
    dialer.apply(6, vec![]).await?;
    let again = timeout(Duration::from_millis(500), api.watch(empty.clone())).await??;
    assert!(again.complete() && again.same_members(&empty));
    assert!(again.revision > empty.revision);
    assert!(again.observation.unwrap().resynced);
    dialer.close().await?;
    listener.close().await?;
    Ok(())
}

use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, num::NonZeroUsize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[path = "application.rs"]
mod application;
use application::*;
#[path = "ingress.rs"]
mod ingress;
#[path = "inventory.rs"]
mod inventory;
#[cfg(target_os = "linux")]
#[path = "usage.rs"]
mod usage;

const INDEX: [(Id, Id); 2] = [("red.index", "red.map"), ("blue.index", "blue.map")];
const REPLACEMENT: Id = "red.next";

struct Runtime {
    node: Node,
    gates: Vec<Drain>,
    counters: Arc<Counters>,
    waiting: Arc<AtomicUsize>,
    shared: Arc<AtomicUsize>,
}

fn ingress_target(red: Id, discovery: Option<Id>) -> Target {
    let mut roots = vec![
        "red.router",
        "blue.router",
        "red.map",
        "blue.map",
        red,
        "blue.entry",
    ];
    roots.extend(discovery);
    Target::from_ids(&roots)
}

async fn replica(id: &str, identity: &str) -> Result<Runtime> {
    let front = id.starts_with('c');
    let index = id == "p1";
    // Scheduling is a deployment choice. Test the existing per-provider
    // request channel without pacing clients or extending any deadline.
    let entry_width = std::env::var("ROUTING_ENTRY_WIDTH")?.parse::<NonZeroUsize>()?;
    let index_width = std::env::var("ROUTING_INDEX_WIDTH")
        .ok()
        .map(|n| n.parse::<NonZeroUsize>())
        .transpose()?;
    let mut builder = NodeBuilder::new(id, if front { "frontend" } else { "services" });
    builder.routing_capacity(8)?;
    inventory::register(builder.kernel(), id, identity)?;
    builder.limits(bridge::Limits {
        heartbeat: Duration::from_secs(1),
        idle: Duration::from_secs(8),
        timeout: Duration::from_secs(60),
        pending: 4096,
        buffered_bytes: 32 << 20,
        ..Default::default()
    });
    let channel = |width| -> Result<_> {
        Ok(host::ChannelLimits::new(
            NonZeroUsize::new(width).unwrap(),
            host::QueueLimits::new(4096, 32 << 20)?,
        )
        .with_timeout(Duration::from_secs(60)))
    };
    let mut gates = vec![];
    let mut target = vec![host::ComponentSelection::new(inventory::WATCH)];
    let counters = Arc::new(Counters::default());
    let waiting = Arc::new(AtomicUsize::new(0));
    let shared = Arc::new(AtomicUsize::new(0));
    for ((name, router, entry), (mapping, lookup)) in TENANTS.into_iter().zip(INDEX) {
        let work = Pool::<JournalService>::new(name, name, &["echo", "append", "since"])?
            .named_service(name)?;
        let pins = Pool::<IndexService>::new(mapping, name, &["remember", "lookup"])?
            .named_service(name)?;
        if index {
            builder.kernel().service_channel(entry, channel(128)?);
            host::register(
                builder.kernel(),
                Manifest::new(entry).provide_named::<IndexService>(name, 0),
                move |ctx| ctx.provide_named::<IndexService>(name, Pins::default()),
            )?;
            gates.push(pins.provide(&mut builder, lookup, &[])?);
            target.push(host::ComponentSelection::new(entry));
            target.push(pins.provider_selection(lookup));
        } else if !front {
            if id == "w5" && name == "blue" {
                continue;
            }
            let source = id.to_owned();
            let count = counters.clone();
            builder.kernel().service_channel(entry, channel(8)?);
            host::register(
                builder.kernel(),
                Manifest::new(entry).provide_named::<JournalService>(name, 0),
                move |ctx| {
                    ctx.provide_named::<JournalService>(
                        name,
                        Worker {
                            id: source.clone(),
                            counters: count.clone(),
                            tasks: Default::default(),
                        },
                    )
                },
            )?;
            gates.push(work.provide(&mut builder, router, &[])?);
            target.push(host::ComponentSelection::new(entry));
            target.push(work.provider_selection(router));
        } else {
            let mut callers = vec![entry];
            if name == "red" {
                callers.push(REPLACEMENT);
            }
            work.consume(&mut builder, router, &callers, &[])?;
            // The same index handles every entry replica's requests. Bound
            // that dependency separately, without restricting direct calls.
            if let Some(limit) = index_width {
                builder
                    .kernel()
                    .service_channel(lookup, channel(limit.get())?);
            }
            pins.consume(&mut builder, lookup, &callers, &[])?;
            for caller in callers {
                let waiting = waiting.clone();
                let shared = shared.clone();
                builder
                    .kernel()
                    .service_channel(caller, channel(entry_width.get())?);
                host::register(
                    builder.kernel(),
                    Manifest::new(caller)
                        .inject_named::<DiscoveryService>(name, 0)
                        .inject_named::<JournalService>(name, 0)
                        .inject_named::<DiscoveryService>(mapping, 0)
                        .inject_named::<IndexService>(mapping, 0)
                        .provide_named::<SessionService>(name, 0),
                    move |ctx| {
                        ctx.provide_named::<SessionService>(
                            name,
                            Front {
                                pool: name,
                                index: mapping,
                                next: AtomicUsize::new(0),
                                least_busy: caller == REPLACEMENT,
                                waiting: waiting.clone(),
                                shared: shared.clone(),
                                work_view: Observation::default(),
                                index_view: Observation::default(),
                            },
                        )
                    },
                )?;
            }
        }
    }
    let plan = if front {
        ingress_target("red.entry", Some(inventory::WATCH))
    } else {
        Target::new(&target)
    };
    Ok(Runtime {
        node: builder.start(plan).await?,
        gates,
        counters,
        waiting,
        shared,
    })
}

// Local trust policy for this deployment only. A discovery record cannot
// choose its pin, server name, scope, grants, or a free-form dialing target.
fn approve(local: &str, cert: &std::path::Path, row: &NodeRecord) -> Result<Option<Member>> {
    let front = local.starts_with('c');
    let peer = row.id.as_str();
    let accepts = if front {
        WORKERS.contains(&peer) || peer == "p1"
    } else {
        CONTROLLERS.contains(&peer)
    };
    if !accepts {
        return Ok(None);
    }
    let (uid, identity) = row
        .incarnation
        .split_once(':')
        .ok_or("missing node identity")?;
    if uid.len() != 64
        || !uid.bytes().all(|b| b.is_ascii_hexdigit())
        || !(identity == peer
            || (["w1", "w2", "w3"].contains(&peer) && identity == format!("{peer}r")))
    {
        return Err("untrusted workload identity".into());
    }
    let leaf = fs::read(cert.join(format!("{identity}.der")))?;
    let mut member = if front {
        let port = if peer == "p1" {
            7499
        } else {
            7400 + peer[1..].parse::<u16>()?
        };
        let address = format!("faults:{port}");
        if row.address.as_ref() != Some(&address) {
            return Err("untrusted workload address".into());
        }
        Member::new(peer, "services", &row.incarnation).dial_tls(
            &address,
            &format!("{identity}.test"),
            leaf,
        )
    } else {
        Member::new(peer, "frontend", &row.incarnation).accept_tls(leaf)
    };
    for ((name, ..), (index, ..)) in TENANTS.into_iter().zip(INDEX) {
        if (peer == "w5" || local == "w5") && name == "blue" {
            continue;
        }
        let alias = if peer == "p1" || local == "p1" {
            index
        } else {
            name
        };
        member = if front {
            member.import(alias)
        } else {
            member.export(alias)
        };
    }
    Ok(Some(member))
}

#[derive(Deserialize)]
enum Control {
    Discovery(Option<String>),
    Use(String, Query),
    StartWatch,
    FinishWatch,
    Drain,
    AwaitWrite,
    ContinueWrite,
    Replace,
    Stats,
    End,
}

async fn replace_front(node: &Node) -> Result<Value> {
    let epochs = || {
        node.routing_members()
            .1
            .into_iter()
            .map(|m| {
                let status = node.status(&m.id).unwrap();
                (m.id, status.epoch)
            })
            .collect::<BTreeMap<_, _>>()
    };
    let before = epochs();
    let handle = |name| {
        node.kernel()
            .service_named::<SessionService>(node.scope(), name)
            .unwrap()
    };
    let old = handle("red");
    let blue = handle("blue");
    let view = SessionService::bind(&old).issue(Query::Pool).await?;
    node.set_target(ingress_target(REPLACEMENT, Some(inventory::WATCH)))
        .await?;
    assert!(SessionService::bind(&old).issue(Query::Pool).await.is_err());
    SessionService::bind(&blue).issue(Query::Pool).await?;
    let next = SessionService::bind(&handle("red"))
        .issue(Query::Pool)
        .await?;
    assert!(serde_json::from_value::<Snapshot>(view)?.same_members(&serde_json::from_value(next)?));
    assert_eq!(before, epochs());
    Ok(json!({"unchanged_links":before.len()}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "one replica in the private Docker acceptance test"]
async fn application_node() -> Result<()> {
    let id = std::env::var("ROUTING_REPLICA")?;
    let front = id.starts_with('c');
    let credential = std::env::var("ROUTING_IDENTITY")?;
    let Runtime {
        node,
        gates,
        counters,
        waiting,
        shared,
    } = replica(&id, &credential).await?;
    let cert = PathBuf::from("/certs").join(&id);
    let leaf = |name: &str| fs::read(cert.join(format!("{name}.der")));
    let tls = Tls::new(
        leaf("ca")?,
        vec![leaf(&credential)?],
        leaf(&format!("{credential}.key"))?,
    )?;
    let socket = TcpListener::bind("0.0.0.0:7443").await?;
    let network = Network::new(&node, tls, Some(socket))?;
    let source = network.follow(
        inventory::SOURCE,
        &[inventory::WATCH, inventory::LIST],
        move |row| approve(&id, &cert, row),
    )?;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let app = if front {
        Some(ingress::serve(node.clone(), counters.clone()).await?)
    } else {
        None
    };
    let mut watch = None;
    println!("\n@true");
    while let Some(line) = lines.next_line().await? {
        let reply = match serde_json::from_str(&line)? {
            Control::Discovery(which) => {
                assert!(front);
                let selection = match which.as_deref() {
                    Some("watch") => Some(inventory::WATCH),
                    Some("list") => Some(inventory::LIST),
                    None => None,
                    _ => return Err("unknown test source".into()),
                };
                let handle = node
                    .kernel()
                    .service_named::<SessionService>(node.scope(), "red")
                    .unwrap();
                node.set_target(ingress_target("red.entry", selection))
                    .await?;
                json!(handle.is_current())
            }
            Control::Use(name, query @ Query::Watch(_)) => {
                timeout(
                    Duration::from_secs(12),
                    ingress::invoke(&node, &name, query),
                )
                .await??
            }
            Control::Use(name, query) => ingress::invoke(&node, &name, query).await?,
            Control::StartWatch => {
                assert!(watch.is_none());
                let copy = node.clone();
                let view: Snapshot =
                    serde_json::from_value(ingress::invoke(&node, "red", Query::Pool).await?)?;
                let initial = json!(view);
                watch = Some(tokio::spawn(async move {
                    ingress::invoke(&copy, "red", Query::Watch(view)).await
                }));
                initial
            }
            Control::FinishWatch => {
                timeout(Duration::from_secs(12), watch.take().unwrap()).await???
            }
            Control::Replace => replace_front(&node).await?,
            Control::Stats => {
                let (provider, revision, applied) = match source.state() {
                    SourceState::Waiting => ("waiting", 0, 0),
                    SourceState::Rejected => ("rejected", 0, 0),
                    SourceState::Applied {
                        provider,
                        revision,
                        applied,
                    } => (provider, revision, applied),
                };
                let routes = node.routing_stats();
                let mut entries = BTreeMap::new();
                let mut record = |name, load: kernel::Load, waits: kernel::QueueWait| {
                    entries.insert(
                        name,
                        json!({
                            "width": load.concurrency_limit,
                            "queued": waits.handoffs,
                            "peak_wait_us": waits.longest.as_micros(),
                        }),
                    );
                };
                if front {
                    for ((name, ..), (index, ..)) in TENANTS.into_iter().zip(INDEX) {
                        if let Some(handle) = node
                            .kernel()
                            .service_named::<SessionService>(node.scope(), name)
                            && let Some((load, waits)) = handle.load_with_queue_wait()?
                        {
                            record(name, load, waits);
                        }
                        if let Some(handle) = node
                            .kernel()
                            .service_named::<IndexService>(node.scope(), index)
                            && let Some((load, waits)) = handle.load_with_queue_wait()?
                        {
                            record(index, load, waits);
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                let usage = (usage::cpu_ticks(), usage::peak_kib());
                #[cfg(not(target_os = "linux"))]
                let usage = (0_u64, 0_usize);
                let clock = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis() as u64;
                json!({"utc_ms":clock, "cpu_ticks":usage.0, "peak_kib":usage.1,
                    "entries":entries,
                    "received":counters.received.load(Ordering::Relaxed),
                    "answered":counters.answered.load(Ordering::Relaxed),
                    "echoes":counters.echoes.load(Ordering::Relaxed),
                    "attempts":counters.attempts.load(Ordering::SeqCst),
                    "committed":counters.committed.load(Ordering::SeqCst),
                    "cancelled":counters.cancelled.load(Ordering::SeqCst),
                    "waited":waiting.load(Ordering::Relaxed),
                    "shared":shared.load(Ordering::Relaxed),
                    "probes":routes.probes,"samples":routes.sample_hits,"retained":routes.retained_locators,
                    "failed_probes":routes.failed_probes,"hits":routes.locator_hits,"misses":routes.locator_misses,
                    "revision": revision, "discovery": provider, "applied":applied,
                    "local_revision":node.routing_members().0, "member_count":node.routing_members().1.len(),
                    "ready":node.routing_members().1.iter().filter(|m| node.status(&m.id).is_ok_and(|s|s.ready)).count()})
            }
            Control::AwaitWrite => {
                json!(
                    timeout(Duration::from_secs(15), counters.delayed.notified())
                        .await
                        .is_ok()
                )
            }
            Control::ContinueWrite => {
                counters.resume.notify_one();
                json!(true)
            }
            Control::Drain => {
                for gate in &gates {
                    gate.begin();
                }
                json!(true)
            }
            Control::End => break,
        };
        println!("@{reply}");
    }
    if let Some(listener) = app {
        listener.abort();
    }
    source.close().await?;
    node.set_target(Target::default()).await?;
    Ok(())
}
