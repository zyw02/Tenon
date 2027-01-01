//! Exercise reports that require an embedding host (preferences, revocations
//! and a custom capacity budget). Image selection is covered by CLI tests.
use super::*;
use plugin_sdk::{
    Manifest,
    host::{self, PluginBatch, Target},
};
use std::time::Duration;

#[plugin_sdk::service(key = "test.diagnostics.probe", version = "1.0")]
trait Probe {
    fn ping(&self) -> Result<()>;
}
struct Live;
impl Probe for Live {
    fn ping(&self) -> Result<()> {
        Ok(())
    }
}

fn observed(host: &Host, id: &str) -> (&'static str, Value) {
    let snapshot = host.kernel.scope_readiness(host.scope()).unwrap();
    let view = View::new(host, Some(&snapshot));
    let state = view.selected_state(id, None);
    (state.name(), state.reason(id, &view))
}

#[tokio::test]
async fn standby_is_overridden_by_startup_or_critical_failure_without_exposing_guest_text()
-> Result<()> {
    let mut host = Host::start(None).await?;
    let mut batch = PluginBatch::new();
    host::register(
        &mut batch,
        Manifest::new("broken").provide::<ProbeService>(0),
        |_| Err("private-startup-info".repeat(1024).into()),
    )?;
    for id in ["primary", "backup"] {
        host::register(
            &mut batch,
            Manifest::new(id).provide::<ProbeService>(0),
            |ctx| ctx.provide::<ProbeService>(Live),
        )?;
    }
    batch.install_async(&host.kernel).await?;
    let group = ["broken", "primary", "backup"];
    let target = Target::from_ids(&group).prefer(&group);
    host.kernel.set_target_async(host.scope(), target).await?;
    let (state, reason) = observed(&host, "broken");
    assert_eq!(state, "startup_failed");
    assert_eq!(reason["id"], "broken");
    assert!(!reason.to_string().contains("private"));
    assert!(reason.to_string().len() < 256);
    let (state, reason) = observed(&host, "backup");
    assert_eq!(state, "standby");
    assert_eq!(reason["id"], "primary");
    let original = host.kernel.service::<ProbeService>(host.scope()).unwrap();
    ProbeService::bind(&original).ping()?;
    original.call(|_, ctx| {
        ctx.spawn_critical_task_async("private-task-name", |_| {
            Box::pin(async { Err("private-task-failure".repeat(1024).into()) })
        })
        .unwrap();
    })?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = host.kernel.scope_readiness(host.scope()).unwrap();
            let view = View::new(&host, Some(&snapshot));
            if view.active("backup")
                && let Some(cleanup) = view.reclamation()
            {
                let state = view.selected_state("primary", None);
                assert_eq!(state.name(), "failed");
                assert_eq!(
                    state.reason("primary", &view)["kind"],
                    "critical_task_failed"
                );
                let task = &cleanup["task_failures"][0];
                assert_eq!(task["component"], "primary");
                assert!(task["task_id"].is_number());
                assert_eq!(task["reason"], "task_failed");
                assert!(!cleanup.to_string().contains("private"));
                assert!(!view.summary().to_string().contains("private"));
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    // Reading the report did not consume the retirement receipt.
    assert!(host.collect().await.is_err());
    host.shutdown().await
}

#[tokio::test]
async fn immediate_revocation_identifies_the_upstream_before_another_target_is_published()
-> Result<()> {
    let mut host = Host::start(None).await?;
    let mut batch = PluginBatch::new();
    host::register(
        &mut batch,
        Manifest::new("upstream").provide::<ProbeService>(0),
        |ctx| ctx.provide::<ProbeService>(Live),
    )?;
    host::register(
        &mut batch,
        Manifest::new("downstream").inject::<ProbeService>(0),
        |_| Ok(()),
    )?;
    host::register(&mut batch, Manifest::new("independent"), |_| Ok(()))?;
    batch.install_async(&host.kernel).await?;
    let target = Target::from_ids(&["upstream", "downstream", "independent", "future"]);
    host.kernel
        .set_target_async(host.scope(), target.clone())
        .await?;
    let snapshot = host.kernel.registry(host.scope()).unwrap();
    host.kernel.revoke_components_at(&snapshot, &["upstream"])?;
    assert_eq!(observed(&host, "upstream").0, "revoked");
    let (state, reason) = observed(&host, "downstream");
    assert_eq!(state, "suspended");
    assert_eq!(reason["kind"], "waiting_for_component");
    assert_eq!(reason["id"], "upstream");
    assert_eq!(observed(&host, "independent").0, "active");
    assert_eq!(observed(&host, "future").0, "unregistered");
    host.kernel.set_target_async(host.scope(), target).await?;
    assert_eq!(
        observed(&host, "upstream").1["kind"],
        "authorization_revoked"
    );
    assert_eq!(observed(&host, "downstream").1["id"], "upstream");
    host.shutdown().await
}

#[tokio::test]
async fn observing_a_present_but_unready_service_never_reruns_the_plugin_predicate() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    let mut host = Host::start(None).await?;
    let checks = Arc::new(AtomicUsize::new(0));
    let counter = checks.clone();
    let mut batch = PluginBatch::new();
    host::register(
        &mut batch,
        Manifest::new("store").provide::<ProbeService>(0),
        move |ctx| {
            let counter = counter.clone();
            ctx.provide_checked::<ProbeService>(Live, move || {
                counter.fetch_add(1, SeqCst);
                false
            })?;
            Ok(())
        },
    )?;
    host::register(
        &mut batch,
        Manifest::new("client").inject::<ProbeService>(0),
        |_| Ok(()),
    )?;
    batch.install_async(&host.kernel).await?;
    host.kernel
        .set_target_async(host.scope(), Target::from_ids(&["client", "store"]))
        .await?;
    let before = checks.load(SeqCst);
    assert!(before > 0);
    let snapshot = host.kernel.scope_snapshot(host.scope()).unwrap();
    let view = View::new(&host, Some(&snapshot));
    let service = &snapshot.registry.services[0];
    let plugin = view.plugin("store", Value::Null, &[service], &[]);
    assert_eq!(plugin["services"][0]["available"], true);
    assert_eq!(plugin["services"][0]["ready_for_injection"], false);
    let (state, reason) = observed(&host, "client");
    assert_eq!(state, "suspended");
    assert_eq!(reason["kind"], "missing_service");
    assert_eq!(reason["id"], "store");
    host.explain(None)?;
    host.diagnostics()?;
    assert_eq!(checks.load(SeqCst), before);
    ProbeService::bind(&host.kernel.service::<ProbeService>(host.scope()).unwrap()).ping()?;
    host.shutdown().await
}

#[tokio::test]
async fn capacity_wait_is_scope_wide_and_preserves_a_live_independent_component() -> Result<()> {
    use super::super::{DylibLoader, Engine};
    use std::{
        num::NonZeroUsize,
        task::{Context, Waker},
    };
    let mut builder = host::builder();
    builder.scope_preparation_limit(NonZeroUsize::MIN);
    for id in ["primary", "backup"] {
        host::register(
            &mut builder,
            Manifest::new(id).provide::<ProbeService>(0),
            |ctx| ctx.provide::<ProbeService>(Live),
        )?;
    }
    host::register(&mut builder, Manifest::new("independent"), |_| Ok(()))?;
    builder.register_async(Manifest::new("busy"), |_| Box::pin(std::future::pending()))?;
    let mut host = Host::new(
        Engine::Local(builder.build()),
        DylibLoader::new(1024, 1, Duration::from_secs(5))?,
        Host::initial_contracts()?,
        None,
        None,
    );
    let k = &host.kernel;
    let target =
        Target::from_ids(&["primary", "backup", "independent"]).prefer(&["primary", "backup"]);
    k.set_target(host.scope(), target)?;
    let mut busy = Box::pin(k.set_target_async(host.scope(), Target::from_ids(&["busy"])));
    assert!(
        busy.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let observation = k.begin_availability_observation(&k.registry(host.scope()).unwrap())?;
    assert!(
        k.report_availability(observation, &["backup", "independent"])
            .is_err()
    );
    let (state, reason) = observed(&host, "backup");
    assert_eq!(state, "waiting_for_capacity");
    assert_eq!(reason["resource"], "scope_preparations");
    assert!(reason["id"].is_null());
    assert_eq!(host.explain(None)?["capacity_blocker"], reason["resource"]);
    assert_eq!(observed(&host, "primary").0, "withdrawn");
    assert_eq!(observed(&host, "independent").0, "active");
    drop(busy);
    assert_eq!(observed(&host, "backup").0, "active");
    assert_eq!(host.explain(None)?["waiting_for_capacity"], false);
    host.shutdown().await
}
