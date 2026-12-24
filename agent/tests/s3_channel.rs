#![cfg(feature = "scheduling")]
//! S3 single-instance channels: same budget on a native service and DSH exports.
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use aios_agent::adapter::dsh::admission::{self, NativeExecution};
use aios_agent::channel_policy::{PluginScheduling, ProductScheduling, SingleInstanceChannel};
use aios_kernel::{
    CallError, CallOptions, KernelBuilder, Manifest, ScheduleError, Service, ServiceId,
};
use serde_json::{Value, json};

fn limits(plugin: Value, host: Option<Value>) -> Result<SingleInstanceChannel, ScheduleError> {
    let p: PluginScheduling = serde_json::from_value(plugin).unwrap();
    let b: Option<ProductScheduling> = host.map(|b| serde_json::from_value(b).unwrap());
    SingleInstanceChannel::resolve(p, b.as_ref())
}

fn budget(n: usize) -> Value {
    json!({"maxInFlight":n,"queueCapacity":2,"queueBytes":12,"timeoutMs":5_000,
        "replicas":{"min":1,"max":1},"scaling":"fixed"})
}

fn poll<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}

struct Echo;
impl Service for Echo {
    const ID: ServiceId = ServiceId {
        name: "test.echo",
        major: 1,
    };
    type Api = u32;
}

#[test]
fn a_reentrant_instance_uses_available_parallelism_and_an_undeclared_one_stays_serial() {
    let cpu = std::thread::available_parallelism().unwrap_or(std::num::NonZeroUsize::MIN);
    let reentrant = limits(json!({"execution":"async","concurrency":"unlimited"}), None).unwrap();
    assert_eq!(reentrant.limit(), cpu);
    let rule = limits(json!({}), None).unwrap();
    assert_eq!(rule.limit().get(), 1);
    for wait in [false, true] {
        let mut b = if wait {
            KernelBuilder::with_service_channels()
        } else {
            KernelBuilder::new()
        };
        b.register(
            Manifest::new("p")
                .provide::<Echo>(0)
                .scheduled(rule.schedule()),
            |ctx| ctx.provide::<Echo>(Box::new(7)),
        )
        .unwrap();
        let k = b.build();
        k.commit(k.prepare("a", &["p"]).unwrap()).unwrap();
        let h = k.service::<Echo>("a").unwrap();
        let mut active = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
        assert!(poll(active.as_mut()).is_pending());
        assert_eq!(
            h.call(|_, _| ()),
            Err(CallError::Scheduling(ScheduleError::Busy))
        );
        let mut again = Box::pin(h.call_async(|_, _| Box::pin(async {})));
        if wait {
            assert!(poll(again.as_mut()).is_pending());
            assert_eq!(h.load().unwrap().unwrap().backpressured, 1);
        } else {
            assert_eq!(
                poll(again.as_mut()),
                Poll::Ready(Err(CallError::Scheduling(ScheduleError::Busy)))
            );
        }
        assert_eq!(h.load().unwrap().unwrap().queued, 0);
        drop(active);
        if wait {
            assert_eq!(poll(again.as_mut()), Poll::Ready(Ok(())));
            assert_eq!(h.load().unwrap().unwrap().backpressured, 0);
        }
        assert_eq!(h.call(|v, _| *v), Ok(7));
    }
}

#[test]
fn only_the_stricter_grant_applies_and_all_service_aliases_share_it() {
    for (plugin, host, cap) in [
        (json!({}), 16, 1),
        (
            json!({"execution":"async","concurrency":{"limited":8}}),
            16,
            8,
        ),
        (
            json!({"execution":"async","concurrency":{"limited":8}}),
            4,
            4,
        ),
        (json!({"execution":"async","concurrency":"unlimited"}), 4, 4),
    ] {
        let rule = limits(plugin, Some(budget(host))).unwrap();
        assert_eq!(rule.limit().get(), cap);
        let mut b = KernelBuilder::new();
        b.register(
            Manifest::new("p")
                .provide::<Echo>(0)
                .provides_named::<Echo>("alias", 0)
                .scheduled(rule.schedule()),
            |ctx| {
                ctx.provide::<Echo>(Box::new(42))?;
                ctx.publish_named::<Echo>("alias", Box::new(1))
            },
        )
        .unwrap();
        let k = b.build();
        k.commit(k.prepare("a", &["p"]).unwrap()).unwrap();
        let h = k.service::<Echo>("a").unwrap();
        let alias = k.service_named::<Echo>("a", "alias").unwrap();
        let mut active = Vec::new();
        for _ in 0..cap {
            let mut hold = Box::pin(h.call_async::<()>(|_, _| Box::pin(pending())));
            assert!(poll(hold.as_mut()).is_pending());
            active.push(hold);
        }
        assert_eq!(alias.load().unwrap().unwrap().running, cap);
        assert_eq!(
            alias.call(|_, _| ()),
            Err(CallError::Scheduling(ScheduleError::Busy))
        );
        let enqueue = |size| {
            Box::pin(
                alias.call_async_with(CallOptions::default().with_payload_bytes(size), |v, _| {
                    Box::pin(async { *v })
                }),
            )
        };
        let mut next = enqueue(11);
        assert!(poll(next.as_mut()).is_pending());
        let full = Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)));
        assert_eq!(poll(enqueue(2).as_mut()), full);
        let mut cancelled = enqueue(1);
        assert!(poll(cancelled.as_mut()).is_pending());
        assert_eq!(poll(enqueue(0).as_mut()), full);
        assert_eq!(h.load().unwrap().unwrap().queued_bytes, 12);
        drop(cancelled);
        assert_eq!(h.load().unwrap().unwrap().queued_bytes, 11);
        drop(active);
        assert_eq!(poll(next.as_mut()), Poll::Ready(Ok(1)));
        let state = alias.load().unwrap().unwrap();
        assert_eq!((state.running, state.queued, state.queued_bytes), (0, 0, 0));
    }
}

#[test]
fn incompatible_or_unavailable_modes_do_not_fall_back_silently() {
    let invalid = ScheduleError::InvalidConfiguration;
    assert_eq!(
        limits(json!({"concurrency":"unlimited"}), Some(budget(4))).unwrap_err(),
        invalid
    );
    for decl in [
        json!({"replication":"keyed"}),
        json!({"replication":"stateless"}),
        json!({"execution":"cpu"}),
        json!({"execution":"blocking"}),
    ] {
        assert_eq!(
            limits(decl, Some(budget(4))).unwrap_err(),
            ScheduleError::Unsupported
        );
    }
    let mut b = budget(8);
    b["queueBytes"] = 0.into();
    assert_eq!(limits(json!({}), Some(b)).unwrap_err(), invalid);
    for bad in [
        json!({"concurrency":{"limited":0}}),
        json!({"unknown":2}),
        json!({"concurrency":"8"}),
    ] {
        assert!(serde_json::from_value::<PluginScheduling>(bad).is_err());
    }
    assert!(serde_json::from_value::<ProductScheduling>(budget(0)).is_err());
}

#[test]
#[ignore = "requires Node 24 and DSH 0.3.0-rc.4"]
fn official_dsh_read_and_catalog_share_a_channel_and_release_after_cancellation() {
    use aios_agent::adapter::{Capability, WorkerChannel, WorkerCommand, dsh};
    use aios_agent::{Tool, ToolCall, ToolCatalog};
    use std::time::Duration;

    let mut b = KernelBuilder::new();
    let mut worker = WorkerChannel {
        max_in_flight: 4.try_into().unwrap(),
        ..Default::default()
    };
    worker
        .plugin_limits
        .insert("files".into(), 4.try_into().unwrap());
    let agent = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    dsh::register_runtime_with_channel(
        &mut b,
        "dsh",
        WorkerCommand {
            program: std::env::var("AIOS_NODE").unwrap().into(),
            args: vec![
                agent.join("adapters/dsh-runtime.mjs").display().to_string(),
                std::env::var("AIOS_DSH_ROOT").unwrap(),
            ],
            env: vec![],
            timeout: Duration::from_secs(6),
        },
        worker,
    )
    .unwrap();
    dsh::register_plugin_with_channel(&mut b,dsh::DshPlugin{
        component:"files",module:"@deepseek-ai/dsh-tool-fs".into(),
        config:json!({"read":true,"write":false,"readImage":false,"edit":false,"applyPatch":false}),
        dependencies:["@deepseek-ai/dsh-fs-local","@deepseek-ai/dsh-working-directory"].into_iter()
          .map(|m|dsh::DshDependency{module:m.into(),config:json!({})}).collect(),
        capabilities:[Capability::Tool].into(),delegate_external_tools:Default::default(),
        expose_tools:Some(["read".into()].into())
    },limits(json!({}),Some(budget(4))).unwrap()).unwrap();
    let k = b.build();
    k.commit(k.prepare("a", &["dsh", "files"]).unwrap())
        .unwrap();
    let tool = k.service_named::<Tool>("a", "files").unwrap();
    let catalog = k.service_named::<ToolCatalog>("a", "files").unwrap();
    let native = Arc::new(k.service_named::<NativeExecution>("a", "files").unwrap());
    let mut held = Box::pin(catalog.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(poll(held.as_mut()).is_pending());
    assert_eq!(
        tool.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    let mut queued = Box::pin(
        tool.call_async_with::<()>(CallOptions::default().with_payload_bytes(5), |_, _| {
            panic!("withdrawn work reached DSH")
        }),
    );
    assert!(poll(queued.as_mut()).is_pending());
    assert_eq!(catalog.load().unwrap().unwrap().queued_bytes, 5);
    drop(queued);
    let mut admission = Box::pin(admission::acquire(
        native.clone(),
        CallOptions::default().with_payload_bytes(7),
    ));
    assert!(poll(admission.as_mut()).is_pending());
    assert_eq!(tool.load().unwrap().unwrap().queued_bytes, 7);
    drop(held);
    let Poll::Ready(Ok(lease)) = poll(admission.as_mut()) else {
        panic!("native DSH was not admitted");
    };
    assert_eq!(
        tool.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    assert_eq!(catalog.load().unwrap().unwrap().running, 1);
    drop(lease);
    let outcome = tool
        .call(|p, _| {
            p.execute(
                ToolCall {
                    name: "read".into(),
                    id: "one".into(),
                    arguments: json!({"file_path":agent.join("Cargo.toml"),"offset":1,"limit":1}),
                },
                &|| false,
            )
        })
        .unwrap()
        .unwrap();
    assert!(!outcome.failed);
    assert_eq!(outcome.data["lines"][0]["text"], "[package]");
    let state = catalog.load().unwrap().unwrap();
    assert_eq!(
        (
            state.running,
            state.queued,
            state.queued_bytes,
            state.cancelled
        ),
        (0, 0, 0, 1)
    );
    k.close_scope("a");
    assert_eq!(
        k.collect_scope_retired("a", Duration::from_secs(5))
            .unwrap()
            .pending,
        0
    );
    assert!(tool.call(|_, _| ()).is_err());
}

#[test]
fn native_work_stays_charged_until_quiescent_even_after_deadline() {
    let mut b = KernelBuilder::new();
    let rule = limits(json!({}), Some(budget(1))).unwrap();
    admission::register(&mut b, "files", rule).unwrap();
    admission::register(&mut b, "other", rule).unwrap();
    let k = b.build();
    k.commit(k.prepare("a", &["files", "other"]).unwrap())
        .unwrap();
    let h = Arc::new(k.service_named::<NativeExecution>("a", "files").unwrap());
    let other = k.service_named::<NativeExecution>("a", "other").unwrap();
    let mut first = Box::pin(admission::acquire(
        h.clone(),
        CallOptions::default().with_deadline(Instant::now() + Duration::from_millis(50)),
    ));
    let Poll::Ready(Ok(active)) = poll(first.as_mut()) else {
        panic!("grant failed");
    };
    let mut second = Box::pin(admission::acquire(
        h.clone(),
        CallOptions::default().with_payload_bytes(12),
    ));
    assert!(poll(second.as_mut()).is_pending());
    let mut over = Box::pin(admission::acquire(
        h.clone(),
        CallOptions::default().with_payload_bytes(1),
    ));
    assert!(matches!(
        poll(over.as_mut()),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull)))
    ));
    assert_eq!(other.call(|_, _| 42), Ok(42));
    std::thread::sleep(Duration::from_millis(70));
    assert!(poll(second.as_mut()).is_pending());
    let load = h.load().unwrap().unwrap();
    assert_eq!((load.running, load.queued, load.queued_bytes), (1, 1, 12));
    drop(second);
    assert_eq!(h.load().unwrap().unwrap().queued_bytes, 0);
    k.close_scope("a");
    assert!(h.call(|_, _| ()).is_err());
    assert!(
        k.collect_scope_retired("a", Duration::ZERO)
            .unwrap()
            .pending
            > 0
    );
    drop(active);
    assert_eq!(
        k.collect_scope_retired("a", Duration::from_secs(2))
            .unwrap()
            .pending,
        0
    );
}

#[test]
fn expired_native_request_cannot_execute_after_a_slot_becomes_available() {
    let mut b = KernelBuilder::new();
    admission::register(&mut b, "files", limits(json!({}), Some(budget(1))).unwrap()).unwrap();
    let k = b.build();
    k.commit(k.prepare("a", &["files"]).unwrap()).unwrap();
    let h = Arc::new(k.service_named::<NativeExecution>("a", "files").unwrap());
    let mut first = Box::pin(admission::acquire(h.clone(), CallOptions::default()));
    let Poll::Ready(Ok(active)) = poll(first.as_mut()) else {
        panic!("grant failed");
    };
    let mut second = Box::pin(admission::acquire(
        h.clone(),
        CallOptions::default()
            .with_payload_bytes(12)
            .with_deadline(Instant::now() + Duration::from_millis(50)),
    ));
    assert!(poll(second.as_mut()).is_pending());
    std::thread::sleep(Duration::from_millis(70));
    assert!(matches!(
        poll(second.as_mut()),
        Poll::Ready(Err(CallError::Scheduling(ScheduleError::DeadlineExceeded)))
    ));
    drop(active);
    let state = h.load().unwrap().unwrap();
    assert_eq!(
        (
            state.running,
            state.queued,
            state.queued_bytes,
            state.admitted
        ),
        (0, 0, 0, 1)
    );
}

#[test]
fn thousand_submissions_never_allocate_unbounded_waiters() {
    let mut b = KernelBuilder::new();
    let mut product = budget(4);
    product["queueCapacity"] = 32.into();
    product["queueBytes"] = 320.into();
    let rule = limits(
        json!({"execution":"async","concurrency":"unlimited"}),
        Some(product),
    )
    .unwrap();
    admission::register(&mut b, "files", rule).unwrap();
    let k = b.build();
    k.commit(k.prepare("a", &["files"]).unwrap()).unwrap();
    let h = Arc::new(k.service_named::<NativeExecution>("a", "files").unwrap());
    let mut active = vec![];
    let mut queued = vec![];
    let mut rejected = 0;
    // Withhold all completions to make the overload and the exact split reproducible.
    for i in 0..1_000 {
        let options = CallOptions::default()
            .with_flow(i % 8 + 1)
            .with_payload_bytes(10);
        let mut call = Box::pin(admission::acquire(h.clone(), options));
        match poll(call.as_mut()) {
            Poll::Pending => queued.push(call),
            Poll::Ready(Ok(slot)) => active.push(slot),
            Poll::Ready(Err(CallError::Scheduling(ScheduleError::QueueFull))) => rejected += 1,
            Poll::Ready(Err(err)) => panic!("unexpected {err}"),
        }
    }
    assert_eq!((active.len(), queued.len(), rejected), (4, 32, 964));
    let full = h.load().unwrap().unwrap();
    assert_eq!((full.running, full.queued, full.queued_bytes), (4, 32, 320));
    assert_eq!(full.rejected, 964);
    drop(queued);
    drop(active);
    assert_eq!(h.call(|_, _| 7), Ok(7));
    let idle = h.load().unwrap().unwrap();
    assert_eq!((idle.running, idle.queued, idle.queued_bytes), (0, 0, 0));
}
