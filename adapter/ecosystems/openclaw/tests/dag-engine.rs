//! External dag-engine: direct tool, prompt hook, and real tool fence.

#[path = "common/mod.rs"]
mod common;

use common::{
    KillOnDrop, TestResult, assert_web_standard, assistant_text, dispose_agents, events_of_kind,
    external_plugin, external_web_provider, node_24, openclaw_root, process_alive, run_agent,
    run_payload,
};
use serde_json::{Value, json};
use unified_adapter_openclaw::{external_plugin_worker_spec, mount_payload, start, worker_script};

const FINAL_TEXT: &str = "AIOS_OPENCLAW_DAG_ENGINE_DONE";
const SESSION_ID: &str = "fault-diagnosis";

fn dag_call() -> Value {
    json!({
        "name": "dag_send_advance",
        "arguments": {
            "correlation_id": "cid-offline-contract",
            "session_key": "truncated-key",
            "status": "ok",
            "reply": "{}",
        }
    })
}

fn dag_run(work: &std::path::Path, text: &str, resume: bool) -> Value {
    let mut payload = run_payload(SESSION_ID, text, work);
    payload["sessionId"] = SESSION_ID.into();
    if resume {
        payload["resume"] = true.into();
    }
    payload
}

fn assert_original_dag_result(result: &Value) {
    assert_eq!(result["data"]["message"]["isError"], false);
    let text = result["data"]["message"].to_string();
    assert!(
        text.contains("session_key 不完整"),
        "original validation did not run: {result}"
    );
    assert_eq!(result["data"]["meta"]["openclaw"]["details"], Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn web_dag_tool_and_hooks_run_with_explicit_partial_scope() -> TestResult<()> {
    let plugin = external_plugin("dag-engine")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    let state = temp.path().join("state");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let provider = external_web_provider(
        temp.path(),
        &home,
        &work,
        json!({
            "rules": [
                {
                    "when": "Fence then validate",
                    "calls": [
                        {"name":"bash", "arguments":{"command":"cat dag_state", "description":"must be fenced"}},
                        dag_call(),
                    ],
                },
                {"when":"after restart", "calls":[dag_call()]},
            ],
            "finalText": FINAL_TEXT,
        }),
    )?;
    let mut plugin_spec = external_plugin_worker_spec(
        &node_24(),
        &worker_script(),
        &work,
        &openclaw_root(),
        &plugin,
    );
    for (key, path) in [
        ("CRED_ROOT", temp.path().join("empty-credentials")),
        ("FAULT_DATA_ROOT", state.join("fault-data")),
        ("COSIGHTPRO_HOME", state.join("home")),
    ] {
        plugin_spec
            .env
            .insert(key.into(), path.display().to_string());
    }
    let mut host = start(&interop_root, plugin_spec, provider, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "dag-engine");
    assert_eq!(description["tools"][0]["name"], "dag_send_advance");
    assert_eq!(description["hooks"].as_array().map_or(0, Vec::len), 3);
    let provider_handle = host.provider_handle().await;
    let first = run_agent(
        &provider_handle,
        dag_run(
            &work,
            "Fence then validate through the original DAG plugin.",
            false,
        ),
    )
    .await?;
    assert_web_standard(&first);
    assert!(
        first["visibleTools"]
            .as_array()
            .unwrap()
            .contains(&json!("dag_send_advance"))
    );
    let events = first["events"].as_array().unwrap();
    assert!(assistant_text(events).contains(FINAL_TEXT));
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        2,
        "expected fence and DAG results: {events:?}"
    );
    assert_eq!(results[0]["data"]["message"]["isError"], true);
    assert!(
        results[0]["data"]["message"]
            .to_string()
            .contains("[DAG 围栏]")
    );
    assert_original_dag_result(results[1]);
    let calls: Vec<u64> = host.describe_plugin().await?["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hook| hook["calls"].as_u64().unwrap())
        .collect();
    assert_eq!(calls, vec![1, 2, 1]);
    assert_eq!(
        host.describe_provider().await?["tools"][0]["registrationOrigin"],
        "sdk"
    );
    dispose_agents(&provider_handle).await?;

    host.stop_provider().await?;
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    let restarted_handle = host.provider_handle().await;
    let second = run_agent(
        &restarted_handle,
        dag_run(
            &work,
            "Validate after restart through the original DAG plugin.",
            true,
        ),
    )
    .await?;
    assert_web_standard(&second);
    let results = events_of_kind(second["events"].as_array().unwrap(), "tool/result");
    assert_eq!(results.len(), 1);
    assert_original_dag_result(results[0]);
    assert_eq!(
        host.describe_provider().await?["tools"][0]["registrationOrigin"],
        "restore"
    );
    assert_eq!(host.describe_provider().await?["hooks"]["configured"], true);
    dispose_agents(&restarted_handle).await?;

    host.unmount_plugin().await?;
    assert_eq!(host.describe_plugin().await?["cleanup"], "disposed");
    assert_eq!(
        host.describe_provider().await?["hooks"]["configured"],
        false
    );
    assert!(
        host.describe_provider().await?["tools"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}
