use super::*;
use crate::runtime::{Description, Enrollment, Selected, profile};
use plugin_sdk::host::{self, PluginBatch, Target};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[plugin_sdk::service(key = "receipt.test", version = "1.0")]
trait Child {
    fn ping(&self) -> Result<()>;
}
struct Standby;
impl Child for Standby {
    fn ping(&self) -> Result<()> {
        Ok(())
    }
}

// Supply a resident factory so we can hold a registration in a second scope,
// and a host selection for the same ID. Removal never opens the inert artifact.
async fn held_registration(fail_cleanup: bool) -> Result<Host> {
    let mut runtime = Host::start(None).await?;
    let mut batch = PluginBatch::new();
    let fail = AtomicBool::new(fail_cleanup);
    host::register(
        &mut batch,
        plugin_sdk::Manifest::new("worker"),
        move |ctx| {
            if fail.swap(false, Ordering::Relaxed) {
                ctx.defer(|_| Err("old worker refused cleanup".into()));
            }
            Ok(())
        },
    )?;
    for id in ["bad", "standby"] {
        host::register(
            &mut batch,
            plugin_sdk::Manifest::new(id).provide::<ChildService>(0),
            move |ctx| {
                if id == "bad" {
                    return Err("child failed to start".into());
                }
                ctx.provide::<ChildService>(Standby)
            },
        )?;
    }
    batch.install_async(&runtime.kernel).await?;
    for scope in ["default", "peer"] {
        runtime
            .kernel
            .set_target_async(scope, Target::from_ids(&["worker"]))
            .await?;
    }
    let description = Description::new("worker");
    let registration = runtime
        .contracts
        .resolve("worker", description.clone())?
        .register_async(&mut PluginBatch::new(), &runtime.loader)?;
    let approval: profile::Approved = serde_json::from_value(json!({
        "digest":"00".repeat(32), "shared":false, "description":description
    }))?;
    let image = approval.artifact(std::path::Path::new("/dev/null"), "unused", None)?;
    let deployment = Arc::new(registration.select(runtime.scope(), image.clone()));
    runtime.active.insert(
        "worker",
        Selected {
            version: approval.version("unused"),
            image,
            deployment,
            groups: vec![],
            owner: None,
        },
    );
    runtime.registered.insert(
        "worker",
        Enrollment {
            description,
            registration,
            discover: None,
        },
    );
    runtime.plan_nonce = Some([3; 32]);
    Ok(runtime)
}

#[tokio::test]
async fn descendant_retirement_and_unregister_errors_survive_one_publication() -> Result<()> {
    let mut runtime = held_registration(true).await?;
    let parent = runtime.kernel.registry(runtime.scope()).unwrap();
    runtime
        .kernel
        .set_target_async(
            "child",
            Target::from_ids(&["bad", "standby"])
                .prefer(&["bad", "standby"])
                .inherit(&parent),
        )
        .await?;
    ChildService::bind(&runtime.kernel.service::<ChildService>("child").unwrap()).ping()?;
    let error = runtime.remove("worker").await.unwrap_err();
    let d = &error
        .downcast_ref::<PublishedLoadError>()
        .expect("published removal")
        .details;
    assert_eq!(d["stage"], "descendant", "{d}");
    assert_eq!(d["publication"], "completed");
    assert_eq!(d["retirement"], "failed");
    assert_eq!(d["release"], "not_applicable");
    assert_eq!(d["registered"], true);
    assert!(d["current"].is_null());
    assert!(d["revision"].is_null());
    assert!(d["observed_revision"].as_u64().unwrap() > parent.revision());
    assert!(runtime.active.is_empty());
    assert!(runtime.plan_nonce.is_none());
    let errors = d["errors"].as_array().unwrap();
    for (stage, reason) in [
        ("descendant", "child failed to start"),
        ("retirement", "old worker refused cleanup"),
        ("unregister", "peer"),
    ] {
        assert!(
            errors
                .iter()
                .any(|i| i["stage"] == stage && i["message"].as_str().unwrap().contains(reason)),
            "{d}"
        );
    }
    assert!(d["unregister_error"].as_str().unwrap().contains("peer"));
    runtime
        .kernel
        .set_target_async("child", Target::default())
        .await?;
    runtime
        .kernel
        .set_target_async("peer", Target::default())
        .await?;
    runtime.collect().await?;
    runtime.shutdown().await
}

#[tokio::test]
async fn failed_unregister_keeps_only_the_registration_and_the_exact_revision() -> Result<()> {
    let mut runtime = held_registration(false).await?;
    let error = runtime.remove_with_receipt("worker").await.unwrap_err();
    let d = &error.downcast_ref::<PublishedLoadError>().unwrap().details;
    assert_eq!(d["stage"], "unregister", "{d}");
    assert_eq!(d["published"], true);
    assert_eq!(d["registered"], true);
    assert!(d["current"].is_null());
    assert_eq!(
        d["revision"],
        runtime.kernel.status(runtime.scope()).revision
    );
    assert_eq!(d["unregister_error"], d["errors"][0]["message"]);
    assert!(runtime.registered.contains_key("worker"));
    assert!(runtime.active.is_empty());
    runtime
        .kernel
        .set_target_async("peer", Target::default())
        .await?;
    runtime.shutdown().await
}

#[tokio::test]
async fn absent_registration_is_reported_without_retaining_a_phantom_factory() -> Result<()> {
    let mut runtime = held_registration(false).await?;
    for scope in ["peer", "default"] {
        runtime
            .kernel
            .set_target_async(scope, Target::default())
            .await?;
    }
    runtime
        .kernel
        .unregister_components_async(&["worker"])
        .await?;
    let error = runtime.remove("worker").await.unwrap_err();
    let d = &error.downcast_ref::<PublishedLoadError>().unwrap().details;
    assert_eq!(d["stage"], "unregister");
    assert_eq!(d["registered"], false);
    assert_eq!(d["published"], true);
    assert!(runtime.registered.is_empty());
    runtime.shutdown().await
}

#[tokio::test]
async fn rollback_does_not_overwrite_the_primary_rejection() -> Result<()> {
    let mut runtime = held_registration(false).await?;
    let mut change = Publication::error("candidate refused".into());
    change
        .failures
        .retirement(UpdateStage::Failed, "rollback failed".into());
    runtime.unregister("worker", &mut change).await;
    let error = change.finish(&runtime, "load", "worker", &[]).unwrap_err();
    let d = &error.downcast_ref::<RejectedUpdate>().unwrap().details;
    assert_eq!(error.to_string(), "candidate refused");
    assert_eq!(d["published"], false);
    assert_eq!(d["registered"], true);
    assert_eq!(d["current"]["name"], "unused");
    assert_eq!(d["errors"][0]["stage"], "activation");
    assert_eq!(d["errors"][1]["message"], "rollback failed");
    assert_eq!(d["errors"][2]["stage"], "unregister");
    assert_eq!(runtime.plan_nonce, Some([3; 32]));
    runtime
        .kernel
        .set_target_async("peer", Target::default())
        .await?;
    runtime.shutdown().await
}

#[test]
fn release_is_scoped_to_old_serials_not_the_name_or_process_total() {
    let image = |serial, retiring, isolated| Mapping {
        name: "worker",
        serial,
        bytes: 1,
        inode: None,
        retiring,
        outstanding: [0; 5],
        quarantine: if isolated { Some("held".into()) } else { None },
    };
    let next = image(3, false, false);
    let stale = image(1, true, true);
    let mut live = vec![next, stale];
    assert_eq!(
        release_status(true, &[2], &live),
        (UpdateStage::Completed, vec![])
    );
    assert_eq!(
        release_status(false, &[1], &live),
        (UpdateStage::NotApplicable, vec![])
    );
    live.push(image(2, true, false));
    assert_eq!(
        release_status(true, &[2], &live),
        (UpdateStage::Pending, vec![2])
    );
    assert_eq!(
        release_status(true, &[1, 2], &live),
        (UpdateStage::Failed, vec![1, 2])
    );
}

#[tokio::test]
async fn old_call_outlives_the_receipt_and_can_drain_after_the_wait_budget() -> Result<()> {
    use std::task::{Context, Waker};
    let mut runtime = Host::start(None).await?;
    let mut batch = PluginBatch::new();
    host::register(
        &mut batch,
        plugin_sdk::Manifest::new("slow").provide::<ChildService>(0),
        |ctx| ctx.provide::<ChildService>(Standby),
    )?;
    batch.install_async(&runtime.kernel).await?;
    runtime
        .kernel
        .set_target_async(runtime.scope(), Target::from_ids(&["slow"]))
        .await?;
    let port = runtime
        .kernel
        .service::<ChildService>(runtime.scope())
        .unwrap();
    let mut held = Box::pin(port.call_async(|_, _| Box::pin(std::future::pending::<()>())));
    assert!(
        held.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let change = runtime.commit(Default::default(), true).await;
    let error = change.finish(&runtime, "remove", "slow", &[]).unwrap_err();
    let d = &error.downcast_ref::<PublishedLoadError>().unwrap().details;
    let cause = error.source().unwrap();
    let timeout = cause.downcast_ref::<crate::HostTimeout>().unwrap();
    assert_eq!(timeout.stage, crate::TimeoutStage::Retirement);
    assert_eq!(timeout.budget, std::time::Duration::from_secs(5));
    assert!(cause.source().unwrap().is::<tokio::time::error::Elapsed>());
    assert_eq!(d["publication"], "completed");
    assert_eq!(d["retirement"], "pending");
    assert_eq!(d["stage"], "retirement");
    assert_eq!(d["restart_required"], false);
    assert!(d["revision"].is_u64());
    assert!(
        runtime
            .kernel
            .service::<ChildService>(runtime.scope())
            .is_none()
    );
    assert_eq!(
        runtime
            .kernel
            .scope_usage(runtime.scope())
            .unwrap()
            .retirements,
        1
    );
    drop(held);
    runtime.collect().await?;
    assert_eq!(
        runtime
            .kernel
            .scope_usage(runtime.scope())
            .unwrap()
            .retirements,
        0
    );
    runtime.shutdown().await
}
