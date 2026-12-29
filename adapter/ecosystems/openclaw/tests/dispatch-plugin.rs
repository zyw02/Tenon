//! External dispatch-plugin on the official Web profile.

#[path = "common/mod.rs"]
mod common;

use std::path::Path;

use common::{
    KillOnDrop, TestResult, assert_web_standard, assistant_text, dispose_agents, external_plugin,
    external_real_web_provider, external_web_provider, node_24, openclaw_root, process_alive,
    run_agent, run_payload, run_real_payload,
};
use serde_json::json;
use unified_adapter_openclaw::{external_plugin_worker_spec, mount_payload, start, worker_script};

const FINAL_TEXT: &str = "AIOS_OPENCLAW_DISPATCH_WEB_DONE";

/// Requires AIOS_OPENCLAW_PLUGIN_ROOT; never substitutes the checked-in fixture.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn web_message_received_runs_original_hook_and_recovers() -> TestResult<()> {
    let plugin = external_plugin("dispatch-plugin")?;
    let node = node_24();
    let openclaw_root = openclaw_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let provider = external_web_provider(
        temp.path(),
        &home,
        &work,
        json!({
            "finalText": FINAL_TEXT,
        }),
    )?;
    let mut host = start(
        &interop_root,
        external_plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin),
        provider,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "dispatch-plugin");
    assert_eq!(description["cleanup"], "active");
    assert_eq!(description["tools"], json!([]));
    assert_eq!(description["hooks"].as_array().map_or(0, Vec::len), 1);
    assert_eq!(description["hooks"][0]["event"], "message_received");
    assert_eq!(description["hooks"][0]["calls"], 0);
    assert_eq!(host.describe_provider().await?["hooks"]["configured"], true);

    let provider_handle = host.provider_handle().await;
    let first = run_agent(
        &provider_handle,
        run_payload(
            "openclaw-dispatch-first",
            "Dispatch this real user message.",
            &work,
        ),
    )
    .await?;
    assert_web_standard(&first);
    let events = first["events"].as_array().expect("Web events");
    assert!(assistant_text(events).contains(FINAL_TEXT));
    let description = host.describe_plugin().await?;
    assert_eq!(description["hooks"][0]["calls"], 1);
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["hooks"]["messageReceived"], 1);
    assert_eq!(
        provider_description["hooks"]["lastMessageId"],
        first["messageId"]
    );

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_eq!(host.describe_provider().await?["hooks"]["configured"], true);
    assert_eq!(
        host.describe_provider().await?["hooks"]["messageReceived"],
        0
    );

    let provider_handle = host.provider_handle().await;
    let second = run_agent(
        &provider_handle,
        run_payload(
            "openclaw-dispatch-restarted",
            "Dispatch after B restarts.",
            &work,
        ),
    )
    .await?;
    assert_web_standard(&second);
    assert!(assistant_text(second["events"].as_array().unwrap()).contains(FINAL_TEXT));
    assert_eq!(host.describe_plugin().await?["hooks"][0]["calls"], 2);
    assert_eq!(
        host.describe_provider().await?["hooks"]["messageReceived"],
        1
    );

    dispose_agents(&provider_handle).await?;
    host.unmount_plugin().await?;
    assert_eq!(host.describe_plugin().await?["cleanup"], "disposed");
    assert_eq!(host.describe_plugin().await?["hooks"], json!([]));
    assert_eq!(
        host.describe_provider().await?["hooks"]["configured"],
        false
    );
    assert_eq!(host.describe_provider().await?["hooks"]["hookDisposers"], 0);
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn failed_hook_configuration_during_restart_leaves_b_stoppable() -> TestResult<()> {
    let plugin = external_plugin("dispatch-plugin")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let failure = temp.path().join("configure-fail-once.flag");
    let mut provider =
        external_web_provider(temp.path(), &home, &work, json!({"finalText":FINAL_TEXT}))?;
    provider.env.insert(
        "AIOS_OPENCLAW_TEST_CONFIGURE_FAIL_ONCE".into(),
        failure.display().to_string(),
    );
    let host = start(
        &interop_root,
        external_plugin_worker_spec(
            &node_24(),
            &worker_script(),
            &work,
            &openclaw_root(),
            &plugin,
        ),
        provider,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let first = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first.pid]);
    host.stop_provider().await?;
    assert!(!process_alive(first.pid));

    std::fs::write(&failure, "fail once")?;
    let error = host
        .restart_provider()
        .await
        .expect_err("injected configure must fail");
    assert!(
        error
            .to_string()
            .contains("injected OpenClaw configure failure")
    );
    let failed = host.provider_worker().await;
    guard.0.push(failed.pid);
    assert_ne!(failed.pid, first.pid);
    assert!(failed.healthy);
    assert!(
        host.provider_mounted().await,
        "a spawned provider must remain stoppable after configure failure"
    );
    host.stop_provider().await?;
    assert!(!process_alive(failed.pid));
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&failed.id).exists());
    Ok(())
}

/// Opt-in live API evidence: one simple real-model text turn still invokes the
/// original message_received hook and records the same user message id on B.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY plus AIOS_OPENCLAW_PLUGIN_ROOT"]
async fn real_deepseek_message_received_runs_original_hook() -> TestResult<()> {
    assert!(!std::env::var("DEEPSEEK_API_KEY")?.is_empty());
    assert!(!std::env::var("AIOS_OPENCLAW_PLUGIN_ROOT")?.is_empty());
    let plugin = external_plugin("dispatch-plugin")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let provider = external_real_web_provider(temp.path(), &home, &work)?;
    let mut host = start(
        &interop_root,
        external_plugin_worker_spec(
            &node_24(),
            &worker_script(),
            &work,
            &openclaw_root(),
            &plugin,
        ),
        provider,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "dispatch-plugin");
    assert_eq!(description["hooks"][0]["event"], "message_received");
    assert_eq!(description["hooks"][0]["calls"], 0);

    let provider_handle = host.provider_handle().await;
    let turn = run_agent(
        &provider_handle,
        run_real_payload(
            "openclaw-dispatch-real",
            &format!("Reply exactly {FINAL_TEXT}. Do not call any tool."),
            &work,
        ),
    )
    .await?;
    assert_web_standard(&turn);
    let events = turn["events"].as_array().expect("Web events");
    assert!(
        assistant_text(events).contains(FINAL_TEXT),
        "real assistant text did not contain {FINAL_TEXT}: {events:?}"
    );
    assert_eq!(host.describe_plugin().await?["hooks"][0]["calls"], 1);
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["hooks"]["messageReceived"], 1);
    assert_eq!(
        provider_description["hooks"]["lastMessageId"],
        turn["messageId"]
    );
    dispose_agents(&provider_handle).await?;
    host.unmount_plugin().await?;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&first_provider.id).exists());
    Ok(())
}

#[test]
fn external_test_has_no_builtin_plugin_fallback() -> TestResult<()> {
    let error = unified_adapter_openclaw::load_external_plugin(
        Path::new("/definitely-not-an-openclaw-plugin-root"),
        "dispatch-plugin",
    )
    .unwrap_err();
    assert!(error.contains("cannot list"), "{error}");
    Ok(())
}
