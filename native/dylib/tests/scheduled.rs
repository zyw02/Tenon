#![cfg(feature = "services")]
#![recursion_limit = "256"]

mod support;
include!("fixtures/scheduled_service.rs");

use plugin_dylib_host::{Host, services::Contracts};
use plugin_sdk::host::{self, ChannelLimits, Kernel, QueueLimits, Target};
use plugin_sdk::{Event, Topic};
use std::{
    collections::BTreeSet,
    num::NonZeroUsize,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use support::*;
use tokio::{sync::Semaphore, task::JoinSet};

const CALLS: usize = 1000;

struct Block(Option<Arc<Semaphore>>);
impl Gate for Block {
    async fn listeners(&self, ctx: &Ctx<'_, Call>) -> Result<usize> {
        Ok(ctx.events().dispatch::<Pulse>()?.len())
    }
    async fn wait(&self, _: u64) -> Result<()> {
        if let Some(gate) = &self.0 {
            gate.acquire().await?.forget();
        } else {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        Ok(())
    }
}

fn n(value: usize) -> NonZeroUsize {
    value.try_into().unwrap()
}

fn image(lab: &Lab, version: &str, mode: Option<&str>) -> PathBuf {
    let (file, mut cmd) = lab.compiler("scheduled.rs", version);
    if let Some(mode) = mode {
        cmd.args(["--cfg", mode]);
        if mode == "replicated" {
            cmd.args(["--cfg", "hooked"]);
        }
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    file
}

fn setup(
    mode: Replication,
    gate: Option<Arc<Semaphore>>,
    slots: usize,
    replicas: (usize, usize),
    capacity: usize,
) -> (Kernel, Host, plugin_dylib_host::services::Registered) {
    let mut contracts = Contracts::new();
    contracts.add::<SlotsService>().unwrap();
    contracts.add::<StatusService>().unwrap();
    contracts.add::<GateService>().unwrap();
    contracts.add_event::<Pulse>().unwrap();
    let mut spec = serde_json::json!({
        "name": "scheduled",
        "provide": [shape::<SlotsService>(), shape::<StatusService>()],
        "inject": [shape::<GateService>()],
        "optional": [],
        "scheduling": { "execution": "async", "concurrency": {"limited":8}, "replication":
            match mode { Replication::Singleton => "singleton", Replication::Stateless => "stateless", Replication::Keyed => "keyed" }
        }
    });
    if mode == Replication::Stateless {
        spec["observes"] = serde_json::json!([{
            "topic": Pulse::ID.name,
            "version": "1.0",
            "mode": "emit",
            "signature": Pulse::SIGNATURE
        }]);
    }
    let h = Host::new(BUDGET, 10, WAIT)
        .unwrap()
        .with_shared_runtime(n(1));
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("resident-gate")
            .provide::<GateService>(0)
            .emits::<Pulse>()
            .scheduling(Scheduling {
                concurrency: Concurrency::Unlimited,
                execution: Execution::Async,
                ..Default::default()
            }),
        move |ctx| ctx.provide::<GateService>(Block(gate.clone())),
    )
    .unwrap();
    b.service_channel(
        "resident-gate",
        ChannelLimits::new(n(64), QueueLimits::NONE),
    );
    b.service_channel(
        "scheduled",
        ChannelLimits::new(
            n(slots),
            QueueLimits::new(capacity, if capacity == 0 { 0 } else { 1 << 20 }).unwrap(),
        )
        .with_replicas(n(replicas.0), n(replicas.1))
        .unwrap(),
    );
    let plugin = contracts
        .resolve("scheduled", serde_json::from_value(spec).unwrap())
        .unwrap();
    let registration = plugin.register(&mut b, &h).unwrap();
    (b.build(), h, registration)
}

fn shape<S: plugin_sdk::channel::LocalService>() -> serde_json::Value {
    serde_json::json!({
        "key": S::ID.name,
        "version": format!("{}.{}", S::ID.major, S::MINOR),
        "methods": S::ARITIES.iter().copied().collect::<std::collections::BTreeMap<_, _>>(),
        "signatures": S::SIGNATURES.iter().copied().collect::<std::collections::BTreeMap<_, _>>()
    })
}
fn target(deployment: &plugin_dylib_host::services::Deployment) -> Target {
    Target::new(&[
        host::ComponentSelection::new("resident-gate"),
        deployment.selection(),
    ])
}

fn approved(file: &std::path::Path, config: &str) -> plugin_dylib_host::Artifact {
    // SAFETY: fixed in-tree Rust fixture with no image TLS, raw tasks or syscalls.
    unsafe { artifact(file, config).allow_shared() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_image_uses_concurrent_kernel_admission_and_releases_cancelled_calls() {
    let lab = Lab::new();
    let file = image(&lab, "concurrent", None);
    let gate = Arc::new(Semaphore::new(0));
    let (k, h, plugin) = setup(Replication::Singleton, Some(gate.clone()), 8, (1, 1), 4);
    let selected = plugin.select(SCOPE, approved(&file, ""));
    k.set_target(SCOPE, target(&selected)).unwrap();
    let service = Arc::new(k.service::<SlotsService>(SCOPE).unwrap());
    let mut pending = Vec::new();
    for task in 0..12 {
        let s = service.clone();
        pending.push(tokio::spawn(async move {
            SlotsService::bind(&s).run(task).await
        }));
    }
    let follower = k.service::<GateService>(SCOPE).unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if follower.load().unwrap().unwrap().running == 8
                && service.load().unwrap().unwrap().queued == 4
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(h.report().live.len(), 1);
    let extra = SlotsService::bind(&service);
    let mut blocked = Box::pin(extra.run(99));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(blocked.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    let load = service.load().unwrap().unwrap();
    assert_eq!(
        (load.running, load.queued, load.backpressured, load.rejected),
        (8, 4, 1, 0)
    );
    drop(blocked);
    assert_eq!(service.load().unwrap().unwrap().backpressured, 0);
    pending[0].abort();
    assert!(pending.remove(0).await.unwrap_err().is_cancelled());
    gate.add_permits(11);
    for result in pending {
        result.await.unwrap().unwrap();
    }
    assert_eq!(service.load().unwrap().unwrap().running, 0);
    unload(&k, &h);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_factory_receives_the_selected_replica_index_and_failure_is_atomic() {
    let lab = Lab::new();
    let file = lab.build("typed_factory.rs", "indices");
    for config in ["", "reject-third"] {
        let (k, h, plugin) = setup(Replication::Stateless, None, 24, (1, 3), 128);
        let selected = plugin.select(SCOPE, approved(&file, config));
        k.set_target(SCOPE, target(&selected)).unwrap();
        let service = Arc::new(k.service::<SlotsService>(SCOPE).unwrap());
        let result = service.resize_replicas(n(3)).await;
        let count = if config.is_empty() {
            result.unwrap();
            3
        } else {
            assert!(result.is_err());
            1
        };
        assert_eq!(service.load().unwrap().unwrap().ready_replicas, count);
        assert_eq!(h.report().live.len(), count);
        let mut tasks = JoinSet::new();
        for task in 0..64 {
            let service = service.clone();
            tasks.spawn(async move { SlotsService::bind(&service).run(task).await.unwrap() });
        }
        let mut slots = BTreeSet::new();
        while let Some(result) = tasks.join_next().await {
            slots.insert(result.unwrap());
        }
        assert_eq!(slots, (0..count).map(|n| n.to_string()).collect());
        if count == 3 {
            service.resize_replicas(n(1)).await.unwrap();
            assert_eq!(h.report().live.len(), 1);
        }
        unload(&k, &h);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replica_pool_routes_expands_drains_and_rolls_back_as_one_activation() {
    let lab = Lab::new();
    let old = image(&lab, "old", Some("replicated"));
    let new = image(&lab, "new", Some("replicated"));
    let (k, h, plugin) = setup(Replication::Stateless, None, 24, (1, 3), 128);
    let selected = plugin.select(SCOPE, approved(&old, ""));
    k.set_target(SCOPE, target(&selected)).unwrap();
    let service = Arc::new(k.service::<SlotsService>(SCOPE).unwrap());
    let status = Arc::new(k.service::<StatusService>(SCOPE).unwrap());
    service.resize_replicas(n(3)).await.unwrap();
    assert_eq!(service.load().unwrap().unwrap().ready_replicas, 3);
    assert_eq!(h.report().live.len(), 3);
    let listeners = k.service::<GateService>(SCOPE).unwrap();
    assert_eq!(GateService::bind(&listeners).listeners().await.unwrap(), 1);

    let mut tasks = JoinSet::new();
    for task in 0..96 {
        let service = service.clone();
        tasks.spawn(async move { SlotsService::bind(&service).run(task).await.unwrap() });
    }
    let mut identities = BTreeSet::new();
    while let Some(value) = tasks.join_next().await {
        identities.insert(value.unwrap().split_once(':').unwrap().1.to_owned());
    }
    assert_eq!(identities.len(), 3);
    assert!(identities.contains(&StatusService::bind(&status).instance().await.unwrap()));

    let rejected = plugin.select(SCOPE, approved(&new, "reject"));
    assert!(k.set_target(SCOPE, target(&rejected)).is_err());
    assert_eq!(service.load().unwrap().unwrap().ready_replicas, 3);
    assert_eq!(h.report().live.len(), 3);
    assert!(
        SlotsService::bind(&service)
            .run(9)
            .await
            .unwrap()
            .starts_with("9:old:")
    );
    service.resize_replicas(n(1)).await.unwrap();
    assert_eq!(h.report().live.len(), 1);
    assert_eq!(GateService::bind(&listeners).listeners().await.unwrap(), 1);

    let replaced = plugin.select(SCOPE, approved(&new, ""));
    k.set_target(SCOPE, target(&replaced)).unwrap();
    assert!(SlotsService::bind(&service).run(10).await.is_err());
    let live = k.service::<SlotsService>(SCOPE).unwrap();
    assert!(
        SlotsService::bind(&live)
            .run(10)
            .await
            .unwrap()
            .starts_with("10:new:")
    );
    collect(&k);
    assert_eq!(h.report().live.len(), 1);
    unload(&k, &h);
}

#[tokio::test]
async fn keyed_calls_across_two_service_exports_see_the_same_replica() {
    let lab = Lab::new();
    let file = image(&lab, "keyed", Some("keyed"));
    let (k, h, plugin) = setup(Replication::Keyed, None, 16, (2, 2), 8);
    let selected = plugin.select(SCOPE, approved(&file, ""));
    k.set_target(SCOPE, target(&selected)).unwrap();
    let service = k.service::<SlotsService>(SCOPE).unwrap();
    let status = k.service::<StatusService>(SCOPE).unwrap();
    assert!(matches!(
        StatusService::bind(&status)
            .instance()
            .await
            .unwrap_err()
            .downcast_ref::<CallError>(),
        Some(CallError::Scheduling(ScheduleError::RouteRequired))
    ));
    let route = service.open_route().unwrap();
    let options = host::CallOptions::default().with_route(&route);
    let value = SlotsService::bind_with(&service, options)
        .run(1)
        .await
        .unwrap();
    let identity = value.strip_prefix("1:").unwrap();
    assert_eq!(
        StatusService::bind_with(&status, options)
            .instance()
            .await
            .unwrap(),
        identity
    );
    drop(route);
    unload(&k, &h);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_image_and_workload_compare_serial_and_eight_admitted_calls() {
    let lab = Lab::new();
    let file = image(&lab, "ab", None);
    for limit in [1, 8] {
        let (k, h, plugin) = setup(Replication::Singleton, None, limit, (1, 1), CALLS);
        let selected = plugin.select(SCOPE, approved(&file, ""));
        k.set_target(SCOPE, target(&selected)).unwrap();
        let hdl = Arc::new(k.service::<SlotsService>(SCOPE).unwrap());
        let mut tasks = JoinSet::new();
        let start = Instant::now();
        for task in 0..CALLS as u64 {
            let hdl = hdl.clone();
            tasks.spawn(async move {
                let reply = SlotsService::bind(&hdl).run(task).await.unwrap();
                assert!(reply.starts_with(&format!("{task}:ab:")));
                start.elapsed()
            });
        }
        let mut elapsed = tokio::time::timeout(Duration::from_secs(15), async {
            let mut elapsed = Vec::new();
            while let Some(r) = tasks.join_next().await {
                elapsed.push(r.unwrap());
            }
            elapsed
        })
        .await
        .unwrap();
        elapsed.sort_unstable();
        assert_eq!(elapsed.len(), CALLS);
        let load = hdl.load().unwrap().unwrap();
        assert_eq!(load.peak_running, limit);
        assert_eq!(h.report().live.len(), 1);
        println!(
            "limit={limit} calls={} p95_ms={:.3} last_ms={:.3} peak={}",
            elapsed.len(),
            elapsed[949].as_secs_f64() * 1000.,
            elapsed[999].as_secs_f64() * 1000.,
            load.peak_running
        );
        unload(&k, &h);
    }
}

#[path = "measure/burst.rs"]
mod burst;
