//! No alternate source or product-specific imports for the resident build.
//! The lab's dynamic tests compile the very same plugin entry files as .so.
#[path = "../basic/browser.rs"]
mod browser;
#[path = "../unit-b/src/lib.rs"]
mod directory;
#[path = "../basic/echo.rs"]
mod echo;
#[path = "../unit-flow/src/lib.rs"]
mod flow;
#[path = "../basic/listener.rs"]
mod listener;
#[path = "../unit-a/src/lib.rs"]
mod reports;
#[path = "../basic/scoped_reader.rs"]
mod scoped_reader;

use plugin_contracts::FlowService;
use plugin_sdk::host;
mod addons_consumer;
mod addons_provider;
mod async_feature;
#[path = "../basic/children.rs"]
mod children;
mod group_consumer;
mod group_provider;
mod late_init;
mod listeners;
mod provision;
#[path = "../basic/replicas.rs"]
mod replicas;

#[tokio::test]
async fn the_replica_factory_is_the_same_on_both_backends() {
    use replicas::WorkerService;
    let mut b = host::builder();
    let n = std::num::NonZeroUsize::new(3).unwrap();
    b.service_channel(
        "workers",
        host::ChannelLimits::new(n, host::QueueLimits::NONE)
            .with_replicas(n, n)
            .unwrap(),
    );
    replicas::register(&mut b).unwrap();
    let k = b.build();
    k.set_target_async("test", host::Target::from_ids(&["workers"]))
        .await
        .unwrap();
    let service = k.service::<WorkerService>("test").unwrap();
    let mut indices = std::collections::BTreeSet::new();
    for _ in 0..12 {
        indices.insert(WorkerService::bind(&service).index().await.unwrap());
    }
    assert_eq!(indices, [0, 1, 2].into_iter().collect());
}

#[tokio::test]
async fn a_granted_slot_can_activate_a_separate_component() {
    use children::ManagerService;
    use echo::api::EchoService;
    let mut b = host::builder();
    children::register(&mut b).unwrap();
    host::register(
        &mut b,
        plugin_sdk::Manifest::new("memory").provide::<EchoService>(0),
        echo::apply,
    )
    .unwrap();
    let k = b.build();
    let target = host::Target::from_ids(&["parent"])
        .allow_child("parent", host::ComponentSelection::new("memory"));
    k.set_target_async("test", target).await.unwrap();
    let handle = k.service::<ManagerService>("test").unwrap();
    let manager = ManagerService::bind(&handle);
    for enabled in [true, true, false, true, false] {
        assert!(manager.switch(enabled).await.unwrap());
        assert_eq!(k.service::<EchoService>("test").is_some(), enabled);
        assert_eq!(k.collect_retired_async().await.pending, 0);
    }
}

#[tokio::test]
async fn same_listener_lifecycle_and_mailbox_on_both_backends() {
    use listeners::SignalProbeService;
    let mut b = host::builder();
    listeners::register(&mut b).unwrap();
    let k = b.build();
    for _ in 0..2 {
        k.set_target_async("test", host::Target::from_ids(&["signals"]))
            .await
            .unwrap();
        let handle = k.service::<SignalProbeService>("test").unwrap();
        let c = SignalProbeService::bind(&handle);
        for (index, expected) in ["G", "GO", "", "PG", "", "G", "mailbox"].iter().enumerate() {
            assert_eq!(c.run(index as u64 + 1).await.unwrap(), *expected);
        }
        k.set_target_async("test", host::Target::default())
            .await
            .unwrap();
        assert_eq!(k.collect_retired_async().await.pending, 0);
    }
}

#[tokio::test]
async fn declared_dependency_is_visible_during_initialization() {
    use late_init::{Memory, MemoryService, SummaryService};
    struct Store;
    impl Memory for Store {
        async fn search(&self, query: String) -> plugin_sdk::Result<String> {
            Ok(if query == "project" { "AIOS" } else { "1.0" }.into())
        }
    }
    let mut b = host::builder();
    late_init::register(&mut b).unwrap();
    host::register(
        &mut b,
        plugin_sdk::Manifest::new("memory").provide::<MemoryService>(0),
        |c| c.provide::<MemoryService>(Store),
    )
    .unwrap();
    let k = b.build();
    k.set_target_async("test", host::Target::from_ids(&["summary", "memory"]))
        .await
        .unwrap();
    let h = k.service::<SummaryService>("test").unwrap();
    assert_eq!(SummaryService::bind(&h).read().await.unwrap(), "AIOS@1.0");
    k.set_target_async("test", host::Target::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn policies_and_aliases_have_the_same_behavior_on_the_resident_backend() {
    use addons_consumer::RenderService;
    use addons_provider::AlarmsService;
    let mut b = host::builder();
    b.async_task_executor(|future| {
        tokio::spawn(future);
    });
    addons_provider::register(&mut b).unwrap();
    addons_consumer::register(&mut b).unwrap();
    let k = b.build();
    k.set_target_async("test", host::Target::from_ids(&["formatters", "renderer"]))
        .await
        .unwrap();
    let service = k.service::<RenderService>("test").unwrap();
    let client = RenderService::bind(&service);
    for (key, expected) in [
        ("read", "renderer:outer/inner"),
        ("alias", "formatters:outer/inner"),
        ("raw", "formatters:outer"),
        ("wait", "awake"),
        ("scoped", "42"),
        ("expired", "expired"),
        ("edit", "17/18"),
        ("edit", "18/19"),
    ] {
        assert_eq!(client.output(key.to_owned()).await.unwrap(), expected);
    }
    let handle = k.service::<AlarmsService>("test").unwrap();
    let alarms = AlarmsService::bind(&handle);
    assert_eq!(alarms.edit("arm".into()).await.unwrap(), "armed");
    for _ in 0..40 {
        if alarms.edit("status".into()).await.unwrap() == "1/true/5/7" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(alarms.edit("stop".into()).await.unwrap(), "1/true/5/7");
    assert_eq!(alarms.edit("revoke".into()).await.unwrap(), "revoked");
    assert!(client.output("alias".into()).await.is_err());
    assert_eq!(
        client.output("raw".into()).await.unwrap(),
        "formatters:outer"
    );
    k.set_target_async("test", host::Target::default())
        .await
        .unwrap();
    k.wait_retired_work(&k.registry("test").unwrap())
        .await
        .unwrap();
    let report = k.collect_retired_async().await;
    assert_eq!(report.pending, 0);
    assert!(
        report
            .cleaned
            .iter()
            .all(|r| r.failures.is_empty() && r.task_failures.is_empty()),
        "{report:?}"
    );
}

#[tokio::test]
async fn service_provisions_share_the_same_lifecycle() {
    use provision::{ActivationService, PendingValueService};
    let mut b = host::builder();
    provision::register(&mut b).unwrap();
    let k = b.build();
    k.set_target_async("test", host::Target::from_ids(&["switch"]))
        .await
        .unwrap();
    for (action, status, number) in [
        ("state", "Reserved/Registered", None),
        ("enable", "Reserved/Ready", None),
        ("publish", "Ready/Ready", Some(42)),
        ("replace", "Ready/Ready", Some(53)),
        ("disable", "Ready/Registered", Some(53)),
        ("unset", "Reserved/Registered", None),
        ("publish", "Ready/Registered", Some(42)),
        ("dispose", "Disposed/Registered", None),
    ] {
        let h = k.service::<ActivationService>("test").unwrap();
        assert_eq!(
            ActivationService::bind(&h)
                .edit(action.into())
                .await
                .unwrap(),
            status
        );
        let value = match k.service::<PendingValueService>("test") {
            None => None,
            Some(h) => Some(PendingValueService::bind(&h).read().await.unwrap()),
        };
        assert_eq!(value, number);
    }
    k.set_target_async("test", host::Target::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn named_groups_preserve_order_and_do_not_grant_individual_access() {
    use group_consumer::PipelineService;
    use group_provider::api::FormatService;
    let mut b = host::builder();
    group_provider::register(&mut b).unwrap();
    group_consumer::register(&mut b).unwrap();
    let k = b.build();
    for (order, expected) in [
        (vec![Some("b"), Some("a")], "A/BA"),
        (vec![Some("a"), Some("b")], "A/AB"),
        (vec![], "A/"),
    ] {
        let items = [
            host::ComponentSelection::new("formats"),
            host::ComponentSelection::new("pipeline").bind_group::<FormatService>("steps", &order),
        ];
        k.set_target_async("test", host::Target::new(&items))
            .await
            .unwrap();
        let h = k.service::<PipelineService>("test").unwrap();
        assert_eq!(PipelineService::bind(&h).render().await.unwrap(), expected);
    }
    k.set_target_async("test", host::Target::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn portable_async_initialization_and_configured_children() {
    use async_feature::StartupService;
    let mut builder = host::builder();
    async_feature::register(&mut builder).unwrap();
    let k = builder.build();
    k.set_target_async("test", host::Target::from_ids(&["startup"]))
        .await
        .unwrap();
    for (op, expected) in [
        ("status", "Pending/1/10/1/0"),
        ("resolve", "60"),
        ("reject", "Pending/1/10/1/0"),
        ("update", "Pending/2/20/1/1"),
        ("restart", "Pending/3/30/2/1"),
        ("mount", "Disposed"),
        ("effects", "1"),
    ] {
        let handle = k.service::<StartupService>("test").unwrap();
        assert_eq!(
            StartupService::bind(&handle)
                .probe(op.into())
                .await
                .unwrap(),
            expected,
            "{op}"
        );
    }
    k.set_target_async("test", host::Target::from_ids(&[]))
        .await
        .unwrap();
    assert_eq!(k.collect_retired_async().await.pending, 0);
}

#[tokio::test]
async fn same_reader_keeps_running_while_recall_is_reconfigured() {
    use scoped_reader::{
        ReaderService,
        memory_api::{Memory, MemoryService},
    };
    struct Store;
    impl Memory for Store {
        async fn search(&self, query: String) -> plugin_sdk::Result<String> {
            assert_eq!(query, "project");
            Ok("AIOS".into())
        }
    }
    let mut b = host::builder();
    scoped_reader::register(&mut b).unwrap();
    host::register(
        &mut b,
        plugin_sdk::Manifest::new("memory").provide::<MemoryService>(0),
        |c| c.provide::<MemoryService>(Store),
    )
    .unwrap();
    let k = b.build();
    for (selected, expected) in [
        (false, "basic"),
        (true, "AIOS"),
        (false, "basic"),
        (true, "AIOS"),
    ] {
        let ids: &[&'static str] = if selected {
            &["reader", "memory"]
        } else {
            &["reader"]
        };
        k.set_target("test", host::Target::from_ids(ids)).unwrap();
        let service = k.service::<ReaderService>("test").unwrap();
        assert_eq!(
            ReaderService::bind(&service)
                .run("project".into())
                .await
                .unwrap(),
            expected
        );
    }
    k.set_target("test", host::Target::from_ids(&[])).unwrap();
}

#[tokio::test]
async fn identical_plugin_entries_register_on_the_resident_backend() {
    let mut builder = host::builder();
    browser::register(&mut builder).unwrap();
    echo::register(&mut builder).unwrap();
    listener::register(&mut builder).unwrap();
    directory::register(&mut builder).unwrap();
    reports::register(&mut builder).unwrap();
    flow::register(&mut builder).unwrap();
    example_unit_guard::register(&mut builder).unwrap();
    let kernel = builder.build();
    kernel
        .set_target(
            "test",
            host::Target::from_ids(&[
                "browser",
                "echo",
                "listener",
                "directory",
                "reports",
                "flow",
                "guard",
            ]),
        )
        .unwrap();
    let browser = kernel.service::<browser::BrowserService>("test").unwrap();
    assert!(
        browser::BrowserService::bind(&browser)
            .list()
            .await
            .unwrap()
            .is_empty()
    );
    let flow = kernel.service::<FlowService>("test").unwrap();
    assert_eq!(FlowService::bind(&flow).run(13).await.unwrap(), "denied/v1");
    assert_eq!(
        FlowService::bind(&flow).run(42).await.unwrap(),
        "v1/ready|v1/Report/item-42"
    );
    kernel
        .set_target("test", host::Target::from_ids(&[]))
        .unwrap();
}
