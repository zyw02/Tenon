#![cfg(feature = "scheduled")]
//! A host can translate the scheduling sections of the published S3 examples
//! without introducing JSON, Tokio or business types into aios-kernel.
//! This fixture runs one allow-listed async plugin. Packaging and signature
//! validation are intentionally outside this scheduling test.
use aios_kernel::{
    CallOptions, ChannelLimits, Concurrency, KernelBuilder, Manifest, QueueLimits, Replication,
    ScheduleError, Service, ServiceId, ServiceSchedule,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use tokio::sync::watch;

const PLUGIN: &str = include_str!("../../../docs/ctx-sdk/examples/plugin.json");
const REPLICATED: &str = include_str!("../../../docs/ctx-sdk/examples/replicated-plugin.json");
const PRODUCT: &str = include_str!("../../../docs/ctx-sdk/examples/product-scheduling.json");

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Access {
    #[default]
    Single,
    Unlimited,
    Limited(NonZeroUsize),
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Copies {
    #[default]
    Singleton,
    Stateless,
    Keyed,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Execution {
    #[default]
    Local,
    Async,
    Cpu,
    Blocking,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct PluginPolicy {
    concurrency: Access,
    replication: Copies,
    execution: Execution,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    min: NonZeroUsize,
    max: NonZeroUsize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Budget {
    max_in_flight: NonZeroUsize,
    queue_capacity: usize,
    queue_bytes: usize,
    timeout_ms: NonZeroUsize,
    replicas: Range,
    scaling: String,
    policy: Option<String>,
}

fn resolve(plugin: Value, product: Value) -> Result<ServiceSchedule, ScheduleError> {
    let invalid = ScheduleError::InvalidConfiguration;
    let p: PluginPolicy = serde_json::from_value(plugin).map_err(|_| invalid)?;
    let b: Budget = serde_json::from_value(product).map_err(|_| invalid)?;
    let Range { min, max } = b.replicas;
    if min > max || (b.scaling == "custom") != b.policy.is_some() {
        return Err(invalid);
    }
    let queue = QueueLimits::new(b.queue_capacity, b.queue_bytes)?;
    match b.scaling.as_str() {
        "fixed" if min != max => return Err(invalid),
        "fixed" | "adaptive" => (),
        "custom" => return Err(ScheduleError::Unsupported),
        _ => return Err(invalid),
    }
    if !matches!(p.execution, Execution::Async) {
        return Err(ScheduleError::Unsupported);
    }
    let concurrency = match p.concurrency {
        Access::Single => Concurrency::Single,
        Access::Unlimited => Concurrency::Unlimited,
        Access::Limited(n) => Concurrency::Limited(n),
    };
    let replication = match p.replication {
        Copies::Singleton if max.get() != 1 => return Err(invalid),
        Copies::Singleton => Replication::Singleton,
        Copies::Stateless => Replication::Stateless,
        Copies::Keyed => return Err(ScheduleError::Unsupported),
    };
    let schedule = ServiceSchedule::new(concurrency, replication, min, b.max_in_flight, queue)?
        .with_timeout(Duration::from_millis(b.timeout_ms.get() as u64));
    if min == max {
        Ok(schedule)
    } else {
        schedule.with_replica_range(min, max)
    }
}

struct Normalize;
impl Service for Normalize {
    const ID: ServiceId = ServiceId {
        name: "text.normalize",
        major: 1,
    };
    type Api = fn(&str) -> String;
}

fn product() -> Value {
    serde_json::from_str(PRODUCT).unwrap()
}

#[test]
fn typed_async_example_publishes_capabilities_but_leaves_the_budget_to_the_product() {
    let plugin: Value = serde_json::from_str(PLUGIN).unwrap();
    assert_eq!(plugin["provide"], Normalize::ID.name);
    assert_eq!(
        plugin["scheduling"],
        json!({"execution": "async", "concurrency": "unlimited", "replication": "singleton"})
    );
    // The example product allows eight replicas. Concurrency on a single
    // instance must never imply permission to replicate a stateful plugin.
    assert_eq!(
        resolve(plugin["scheduling"].clone(), product()).unwrap_err(),
        ScheduleError::InvalidConfiguration
    );
    let mut budget = product();
    budget["replicas"]["max"] = json!(1);
    budget["scaling"] = json!("fixed");
    for limit in [1, 3, 8] {
        budget["maxInFlight"] = json!(limit);
        let policy = resolve(plugin["scheduling"].clone(), budget.clone()).unwrap();
        assert_eq!(policy.replicas(), 1);
        assert_eq!(policy.initial_concurrency().get(), limit);
    }
}

#[test]
fn unclassified_service_inherits_a_product_channel_without_inferring_reentrancy() {
    let manifest = Manifest::new("text-normalizer").provide::<Normalize>(0);
    assert!(manifest.scheduling_declaration().is_none());
    let mut builder = KernelBuilder::new();
    builder.default_service_channel(ChannelLimits::new(
        8.try_into().unwrap(),
        QueueLimits::new(64, 1_048_576).unwrap(),
    ));
    builder
        .register(manifest, |ctx| {
            ctx.provide::<Normalize>(Box::new(|s| s.trim().to_owned()))
        })
        .unwrap();
    let kernel = builder.build();
    kernel
        .commit(kernel.prepare("app", &["text-normalizer"]).unwrap())
        .unwrap();
    let service = kernel.service::<Normalize>("app").unwrap();
    assert_eq!(service.call(|api, _| api("  AIOS  ")).unwrap(), "AIOS");
    assert_eq!(service.load().unwrap().unwrap().ready_replicas, 1);
}

#[test]
fn one_registration_supports_all_eight_handlers_and_shrinks_back() {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let plugin: Value = serde_json::from_str(REPLICATED).unwrap();
            let policy = resolve(plugin["scheduling"].clone(), product()).unwrap();
            assert_eq!(plugin["id"], "text-normalizer");
            assert_eq!(plugin["provide"], Normalize::ID.name);
            assert_eq!(plugin["contracts"]["provide"][0]["key"], Normalize::ID.name);
            let mut builder = KernelBuilder::new();
            let starts = Arc::new(AtomicUsize::default());
            let count = starts.clone();
            builder
                .register(
                    Manifest::new("text-normalizer")
                        .provide::<Normalize>(0)
                        .scheduled(policy),
                    move |ctx| {
                        count.fetch_add(1, SeqCst);
                        ctx.provide_factory::<Normalize>(None, |_| {
                            Ok(Box::new(|text| text.trim().to_owned()))
                        })
                    },
                )
                .unwrap();
            let kernel = builder.build();
            kernel
                .commit(kernel.prepare("app", &["text-normalizer"]).unwrap())
                .unwrap();
            let handle = kernel.service::<Normalize>("app").unwrap();
            let (go, gate) = watch::channel(false);
            let mut requests = vec![];
            for i in 0..8 {
                let mut gate = gate.clone();
                let text = format!(" USER-{i} ");
                let opts = CallOptions::default().with_payload_bytes(text.len());
                let mut call = Box::pin(handle.call_async_with(opts, move |api, ctx| {
                    Box::pin(async move {
                        gate.wait_for(|open| *open).await.unwrap();
                        (api(&text), ctx.replica())
                    })
                }));
                std::future::poll_fn(|cx| {
                    assert!(call.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                requests.push(call);
            }

            // The policy belongs to this example host, not to the component runtime.
            let load = handle.load().unwrap().unwrap();
            assert_eq!((load.ready_replicas, load.running, load.queued), (1, 1, 7));
            let b: Budget = serde_json::from_str(PRODUCT).unwrap();
            let target = (load.running + load.queued)
                .min(b.max_in_flight.get())
                .clamp(b.replicas.min.get(), b.replicas.max.get());
            handle
                .resize_replicas(target.try_into().unwrap())
                .await
                .unwrap();
            go.send(true).unwrap();
            let mut slots = std::collections::BTreeSet::new();
            for (i, call) in requests.into_iter().enumerate() {
                let (text, slot) = call.await.unwrap();
                assert_eq!(text, format!("USER-{i}"));
                assert!(slots.insert(slot));
            }
            handle.resize_replicas(b.replicas.min).await.unwrap();
            let load = handle.load().unwrap().unwrap();
            assert_eq!(
                (
                    load.ready_replicas,
                    load.running,
                    load.queued,
                    load.queued_bytes
                ),
                (1, 0, 0, 0)
            );
            assert_eq!(starts.load(SeqCst), 1);
        });
}

#[test]
fn unsupported_or_conflicting_policies_fail_before_registration() {
    use ScheduleError::{InvalidConfiguration, Unsupported};
    let rejection = |input, budget| resolve(input, budget).unwrap_err();
    assert_eq!(rejection(json!({}), product()), Unsupported);
    assert_eq!(
        rejection(json!({"execution":"async"}), product()),
        InvalidConfiguration
    );
    assert_eq!(
        rejection(
            json!({"replication":"keyed","execution":"async"}),
            product()
        ),
        Unsupported
    );
    assert_eq!(
        rejection(
            json!({"concurrency":{"limited":0},"execution":"async"}),
            product()
        ),
        InvalidConfiguration
    );
    let mut budget = product();
    budget["queueBytes"] = json!(0);
    assert_eq!(
        rejection(
            json!({"replication":"stateless","execution":"async"}),
            budget
        ),
        InvalidConfiguration
    );
    let mut fixed = product();
    fixed["scaling"] = json!("fixed");
    fixed["replicas"]["max"] = json!(1);
    assert!(
        resolve(
            json!({"execution":"async","concurrency":{"limited":4}}),
            fixed
        )
        .is_ok()
    );
}
