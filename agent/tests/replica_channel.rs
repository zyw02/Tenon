#![cfg(feature = "scheduling")]
use aios_agent::adapter::{Capability, WorkerChannel, WorkerCommand, dsh};
use aios_agent::channel_policy::{PluginScheduling, ProductScheduling, ReplicaChannel};
use aios_agent::{Tool, ToolCall, ToolCatalog};
use aios_kernel::{CallError, CallOptions, KernelBuilder, ScheduleError};
use serde_json::{Value, json};
use std::time::Duration;

fn resolve(kind: &str, mode: &str, range: (usize, usize)) -> Result<ReplicaChannel, ScheduleError> {
    let plugin: PluginScheduling = serde_json::from_value(json!({
        "replication":kind,"execution":"async","concurrency":"single"
    }))
    .unwrap();
    let product: ProductScheduling = serde_json::from_value(json!({
        "maxInFlight":2,"queueCapacity":4,"queueBytes":1024,"timeoutMs":5000,
        "replicas":{"min":range.0,"max":range.1},"scaling":mode
    }))
    .unwrap();
    ReplicaChannel::resolve(plugin, &product)
}

fn files() -> dsh::DshPlugin {
    dsh::DshPlugin {
        component: "files",
        module: "@deepseek-ai/dsh-tool-fs".into(),
        config: json!({"read":true,"write":false,"readImage":false,"edit":false,"applyPatch":false}),
        dependencies: [
            "@deepseek-ai/dsh-fs-local",
            "@deepseek-ai/dsh-working-directory",
        ]
        .into_iter()
        .map(|m| dsh::DshDependency {
            module: m.into(),
            config: json!({}),
        })
        .collect(),
        capabilities: [Capability::Tool].into(),
        delegate_external_tools: Default::default(),
        expose_tools: Some(["read".into()].into()),
    }
}

#[test]
fn fixed_replica_resolver_cannot_claim_an_unimplemented_external_controller() {
    for kind in ["stateless", "keyed"] {
        assert_eq!(
            resolve(kind, "fixed", (2, 2))
                .unwrap()
                .schedule()
                .replicas(),
            2
        );
        assert_eq!(
            resolve(kind, "fixed", (1, 2)).unwrap_err(),
            ScheduleError::InvalidConfiguration
        );
        assert_eq!(
            resolve(kind, "adaptive", (1, 2)).unwrap_err(),
            ScheduleError::Unsupported
        );
    }
    assert_eq!(
        resolve("singleton", "fixed", (2, 2)).unwrap_err(),
        ScheduleError::Unsupported
    );
    let mut mixed = files();
    mixed.capabilities.insert(Capability::BeforeTool);
    let e = dsh::register_tool_replicas(
        &mut KernelBuilder::new(),
        mixed,
        resolve("keyed", "fixed", (2, 2)).unwrap(),
    )
    .unwrap_err();
    assert_eq!(e.to_string(), "unsupported");
}

#[test]
#[ignore = "requires Node 24 and DSH 0.3.0-rc.4"]
fn official_dsh_tool_reaches_two_distinct_mounts_in_one_worker_and_releases_both() {
    let agent = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let trace = std::env::temp_dir().join(format!(
        "aios-mounts-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::File::create_new(&trace).unwrap();
    let mut builder = KernelBuilder::new();
    let mut channel = WorkerChannel {
        max_in_flight: 2.try_into().unwrap(),
        ..Default::default()
    };
    channel
        .plugin_limits
        .insert("files".into(), 2.try_into().unwrap());
    dsh::register_runtime_with_channel(
        &mut builder,
        "dsh",
        WorkerCommand {
            program: std::env::var("AIOS_NODE").unwrap().into(),
            args: vec![
                "--import".into(),
                agent
                    .join("tests/fixtures/trace-dsh-mounts.mjs")
                    .display()
                    .to_string(),
                agent.join("adapters/dsh-runtime.mjs").display().to_string(),
                std::env::var("AIOS_DSH_ROOT").unwrap(),
            ],
            env: vec![("AIOS_MOUNT_LOG".into(), trace.display().to_string())],
            timeout: Duration::from_secs(8),
        },
        channel,
    )
    .unwrap();
    dsh::register_tool_replicas(
        &mut builder,
        files(),
        resolve("keyed", "fixed", (2, 2)).unwrap(),
    )
    .unwrap();
    let k = builder.build();
    k.commit(k.prepare("a", &["dsh", "files"]).unwrap())
        .unwrap();
    let tool = k.service_named::<Tool>("a", "files").unwrap();
    let catalog = k.service_named::<ToolCatalog>("a", "files").unwrap();
    assert_eq!(
        tool.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::RouteRequired))
    );
    let a = tool.open_route().unwrap();
    let b = catalog.open_route().unwrap();
    for (i, grant) in [&a, &b, &a, &b].into_iter().enumerate() {
        let opts = CallOptions::default().with_route(grant);
        tool.call_with(opts, |p, ctx| {
            assert_eq!(ctx.replica(), i % 2);
            assert_eq!(ctx.route_id(), Some(grant.id()));
            assert_eq!(
                catalog.call_with(opts, |_, _| ()),
                Err(CallError::Scheduling(ScheduleError::Busy))
            );
            let result = p.execute(
                ToolCall {
                    id: format!("read-{i}"),
                    name: "read".into(),
                    arguments: json!({"file_path": agent.join("Cargo.toml"), "offset":1, "limit":1}),
                },
                &|| false,
            ).unwrap();
            assert!(!result.failed);
            assert_eq!(result.data["lines"][0]["text"], "[package]");
        })
        .unwrap();
    }
    // Synchronize only Rust admission, before the original TS method runs.
    // Both mounts must have a real permit at the same time. Do not assume
    // that Node executes JS on two physical threads, or force a reply order.
    std::thread::scope(|threads| {
        let (arrived, held) = std::sync::mpsc::channel();
        let mut starts = Vec::new();
        for (n, grant) in [&a, &b].into_iter().enumerate() {
            let (start, ready) = std::sync::mpsc::channel::<()>();
            starts.push(start);
            let arrived = arrived.clone();
            let tool = &tool;
            threads.spawn(move || {
                tool.call_with(CallOptions::default().with_route(grant), |p, ctx| {
                    assert_eq!(ctx.replica(), n);
                    arrived.send(n).unwrap();
                    ready.recv_timeout(Duration::from_secs(5)).unwrap();
                    let result = p.execute(
                        ToolCall {
                            id: format!("parallel-read-{n}"),
                            name: "read".into(),
                            arguments: json!({"file_path": agent.join("Cargo.toml"), "offset":n+1, "limit":1}),
                        },
                        &|| false,
                    ).unwrap();
                    assert!(!result.failed);
                    assert_eq!(result.data["lines"][0]["text"], ["[package]", "name = \"aios-agent\""][n]);
                }).unwrap();
            });
        }
        drop(arrived);
        for _ in 0..2 {
            held.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        assert_eq!(catalog.load().unwrap().unwrap().running, 2);
        for start in starts {
            start.send(()).unwrap();
        }
    });
    assert_eq!(tool.load().unwrap().unwrap().running, 0);
    drop((a, b));
    k.close_scope("a");
    let report = k
        .collect_scope_retired("a", Duration::from_secs(5))
        .unwrap();
    assert_eq!(report.pending, 0);
    let frames: Vec<Value> = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    std::fs::remove_file(trace).unwrap();
    assert_eq!(frames.len(), 8, "{frames:?}");
    assert!(frames.iter().all(|row| row[0] == frames[0][0]));
    let ids: Vec<_> = frames.iter().map(|row| row[2].as_u64().unwrap()).collect();
    assert_ne!(ids[0], ids[1]);
    assert_eq!(ids[..4], [ids[0], ids[1], ids[0], ids[1]]);
    assert!(ids[4..6] == ids[..2] || ids[4..6] == [ids[1], ids[0]]);
    assert_eq!(ids[6..], [ids[1], ids[0]]);
    assert!(frames[..6].iter().all(|row| row[1] == "plugin.call"));
    assert!(frames[6..].iter().all(|row| row[1] == "plugin.unmount"));
    eprintln!("mount trace {frames:?}");
}

#[cfg(feature = "joint-scheduling")]
#[test]
#[ignore = "requires Node 24 and DSH 0.3.0-rc.4"]
fn dsh_mounts_and_rust_share_local_capacity_while_retaining_independent_ownership() {
    use aios_kernel::{ExecutionLanes, Manifest, Service, ServiceId, ServiceSchedule};
    use std::future::{Future, pending};
    use std::num::NonZeroUsize;
    use std::task::{Context, Poll, Waker};

    struct Native;
    impl Service for Native {
        const ID: ServiceId = ServiceId {
            name: "test.native",
            major: 1,
        };
        type Api = ();
    }

    let agent = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut builder = KernelBuilder::new();
    let mut channel = WorkerChannel {
        max_in_flight: 2.try_into().unwrap(),
        ..Default::default()
    };
    channel
        .plugin_limits
        .insert("files".into(), 2.try_into().unwrap());
    dsh::register_runtime_with_channel(
        &mut builder,
        "dsh",
        WorkerCommand {
            program: std::env::var("AIOS_NODE").unwrap().into(),
            args: vec![
                agent.join("adapters/dsh-runtime.mjs").display().to_string(),
                std::env::var("AIOS_DSH_ROOT").unwrap(),
            ],
            env: vec![],
            timeout: Duration::from_secs(8),
        },
        channel,
    )
    .unwrap();
    dsh::register_tool_replicas(
        &mut builder,
        files(),
        resolve("stateless", "fixed", (2, 2)).unwrap(),
    )
    .unwrap();
    builder
        .register(
            Manifest::new("native")
                .provide::<Native>(0)
                .scheduled(ServiceSchedule::default()),
            |ctx| ctx.provide::<Native>(Box::new(())),
        )
        .unwrap();
    let lanes = ExecutionLanes::new([NonZeroUsize::MIN]).unwrap();
    builder.service_lanes("native", &lanes, &[0]).unwrap();
    builder.service_lanes("files", &lanes, &[0, 0]).unwrap();
    let k = builder.build();
    k.commit(k.prepare("a", &["native", "dsh", "files"]).unwrap())
        .unwrap();
    let native = k.service::<Native>("a").unwrap();
    let files = k.service_named::<Tool>("a", "files").unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let mut held = Box::pin(native.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(held.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        files.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    let mut read = Box::pin(files.call_async(|tool, _| {
        Box::pin(async {
            let output = tool.execute(
            ToolCall {
                id: "shared-read".into(),
                name: "read".into(),
                arguments: json!({"file_path":agent.join("Cargo.toml"),"offset":1,"limit":1}),
            },
            &|| false,
        ).unwrap();
            assert!(!output.failed);
            output.data["lines"][0]["text"].as_str().unwrap().to_owned()
        })
    }));
    assert!(read.as_mut().poll(&mut cx).is_pending());
    assert_eq!(files.load().unwrap().unwrap().queued, 1);
    assert_eq!(files.load().unwrap().unwrap().running, 0);
    drop(held);
    // The grant is owned by the pending TS call before it reaches Node.
    assert_eq!(lanes.in_flight(0), Some(1));
    assert_eq!(
        native.call(|_, _| ()),
        Err(CallError::Scheduling(ScheduleError::Busy))
    );
    assert_eq!(
        read.as_mut().poll(&mut cx),
        Poll::Ready(Ok("[package]".into()))
    );
    assert_eq!(lanes.in_flight(0), Some(0));
    native.call(|_, _| ()).unwrap();
    k.close_scope("a");
    assert_eq!(
        k.collect_scope_retired("a", Duration::from_secs(5))
            .unwrap()
            .pending,
        0
    );
    assert_eq!(lanes.in_flight(0), Some(0));
}

#[test]
#[ignore = "requires Node 24 and DSH 0.3.0-rc.4"]
fn unmodified_dsh_registration_shares_the_automatic_provider_channel() {
    let agent = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut builder = KernelBuilder::with_service_channels();
    dsh::register_runtime(
        &mut builder,
        "dsh",
        WorkerCommand {
            program: std::env::var("AIOS_NODE").unwrap().into(),
            args: vec![
                agent.join("adapters/dsh-runtime.mjs").display().to_string(),
                std::env::var("AIOS_DSH_ROOT").unwrap(),
            ],
            env: Vec::new(),
            timeout: Duration::from_secs(8),
        },
    )
    .unwrap();
    // No S3 settings, no scheduled manifest, no calls to task_scope.
    dsh::register_plugin(&mut builder, files()).unwrap();
    let k = builder.build();
    k.commit(k.prepare("a", &["dsh", "files"]).unwrap())
        .unwrap();
    let tool = k.service_named::<Tool>("a", "files").unwrap();
    let catalog = k.service_named::<ToolCatalog>("a", "files").unwrap();
    let read = |id: &str| {
        tool.call(|p, _| {
            assert_eq!(
                catalog.call(|_, _| ()),
                Err(CallError::Scheduling(ScheduleError::Busy))
            );
            assert_eq!(catalog.load().unwrap().unwrap().running, 1);
            let result = p.execute(
            ToolCall {
                id: id.into(), name: "read".into(),
                arguments: json!({"file_path": agent.join("Cargo.toml"), "offset":1, "limit":1}),
            },
            &|| false,
        ).unwrap();
            assert!(!result.failed);
            assert_eq!(result.data["lines"][0]["text"], "[package]");
        })
        .unwrap()
    };
    read("first");
    catalog.call(|_, _| ()).unwrap();
    read("next");
    assert_eq!(tool.load().unwrap().unwrap().peak_running, 1);
    k.close_scope("a");
    assert_eq!(
        k.collect_scope_retired("a", Duration::from_secs(5))
            .unwrap()
            .pending,
        0
    );
}
