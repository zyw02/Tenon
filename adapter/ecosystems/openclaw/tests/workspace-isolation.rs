//! External workspace-isolation with real read admission and Session cleanup.

#[path = "common/mod.rs"]
mod common;

use std::time::Duration;

use common::{
    KillOnDrop, TestResult, assert_web_standard, assistant_text, dispose_agents, events_of_kind,
    external_plugin, external_real_web_provider, external_web_provider, node_24, openclaw_root,
    process_alive, run_agent, run_payload, run_real_payload, session_hash,
};
use serde_json::{Value, json};
use unified_adapter_openclaw::{external_plugin_worker_spec, start, worker_script};

const FINAL_TEXT: &str = "AIOS_OPENCLAW_WORKSPACE_ISOLATION_DONE";
const SESSION_ID: &str = "workspace-main";
const CID: &str = "fault-20261228-010203-abcd";

fn read_call(path: &std::path::Path) -> Value {
    json!({"name":"read", "arguments":{"file_path":path.display().to_string()}})
}

fn isolation_run(work: &std::path::Path, text: &str, resume: bool) -> Value {
    let mut payload = run_payload(SESSION_ID, text, work);
    if resume {
        payload["resume"] = true.into();
    }
    payload
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn web_original_workspace_policy_blocks_and_cleans_real_state() -> TestResult<()> {
    let plugin = external_plugin("workspace-isolation")?;
    assert!(plugin.entry_is_convention);
    assert!(plugin.entry.ends_with("index.ts"));
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    let cosight_home = temp.path().join("cosight-home");
    let cred_root = temp.path().join("credentials");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&cosight_home)?;
    let hash = session_hash(SESSION_ID)?;
    let bindings = cred_root.join("bindings");
    std::fs::create_dir_all(&bindings)?;
    std::fs::write(
        bindings.join(format!("{hash}.json")),
        serde_json::to_string(&json!({"sessionKey":SESSION_ID,"correlation_id":CID}))?,
    )?;
    let allowed_dir = work.join(format!("allowed-{CID}"));
    std::fs::create_dir(&allowed_dir)?;
    let allowed_file = allowed_dir.join("ok.txt");
    let denied_file = work.join("denied.txt");
    std::fs::write(&allowed_file, "AIOS_WORKSPACE_ALLOWED")?;
    std::fs::write(&denied_file, "AIOS_WORKSPACE_MUST_NOT_BE_READ")?;

    let provider = external_web_provider(
        temp.path(),
        &home,
        &work,
        json!({
            "rules": [
                {"when":"Check both paths", "calls":[read_call(&denied_file), read_call(&allowed_file)]},
                {"when":"after restart", "calls":[read_call(&allowed_file)]},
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
    plugin_spec
        .env
        .insert("COSIGHTPRO_HOME".into(), cosight_home.display().to_string());
    plugin_spec
        .env
        .insert("CRED_ROOT".into(), cred_root.display().to_string());
    let payload = json!({
        "pluginConfig": {
            "allowedPaths": [format!("{}/allowed-{{correlationId}}", work.display())],
            "systemAllowed": [],
            "dangerousPaths": [],
        }
    });
    let mut host = start(&interop_root, plugin_spec, provider, payload).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "workspace-isolation");
    assert_eq!(description["hooks"].as_array().map_or(0, Vec::len), 5);
    let provider_handle = host.provider_handle().await;
    let first = run_agent(
        &provider_handle,
        isolation_run(
            &work,
            "Check both paths with the original isolation policy.",
            false,
        ),
    )
    .await?;
    assert_web_standard(&first);
    let events = first["events"].as_array().unwrap();
    assert!(assistant_text(events).contains(FINAL_TEXT));
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        2,
        "expected denied and allowed reads: {events:?}"
    );
    assert_eq!(results[0]["data"]["message"]["isError"], true);
    assert!(
        results[0]["data"]["message"]
            .to_string()
            .contains("工作区隔离")
    );
    assert!(
        !results[0]["data"]["message"]
            .to_string()
            .contains("MUST_NOT_BE_READ")
    );
    assert_eq!(
        results[1]["data"]["message"]["isError"], false,
        "allowed read failed: {}",
        results[1]
    );
    assert!(
        results[1]["data"]["message"]
            .to_string()
            .contains("AIOS_WORKSPACE_ALLOWED")
    );
    let calls: Vec<u64> = host.describe_plugin().await?["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hook| hook["calls"].as_u64().unwrap())
        .collect();
    // Both before_tool_call registrations run for every read; the first
    // returns immediately for non-spawn tools.
    assert_eq!(calls, vec![2, 0, 2, 0, 0]);

    host.stop_provider().await?;
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    let restarted_handle = host.provider_handle().await;
    let second = run_agent(
        &restarted_handle,
        isolation_run(&work, "Check the allowed path after restart.", true),
    )
    .await?;
    assert_web_standard(&second);
    let results = events_of_kind(second["events"].as_array().unwrap(), "tool/result");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["data"]["message"]["isError"], false);
    assert_eq!(host.describe_provider().await?["hooks"]["configured"], true);
    dispose_agents(&restarted_handle).await?;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if host.describe_plugin().await?["hooks"][3]["calls"] == 1 {
                return TestResult::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "original session_end hook was not observed")??;
    let state: Value = serde_json::from_str(&std::fs::read_to_string(
        cosight_home.join("workspace-isolation-state.json"),
    )?)?;
    assert_eq!(
        state,
        json!({}),
        "original session_end did not clear its mapping"
    );

    host.unmount_plugin().await?;
    assert_eq!(host.describe_plugin().await?["hooks"], json!([]));
    assert_eq!(
        host.describe_provider().await?["hooks"]["configured"],
        false
    );
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}

/// Opt-in live API evidence: one real-model read of an allowed marker passes
/// the original workspace policy and returns the real file content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY plus AIOS_OPENCLAW_PLUGIN_ROOT"]
async fn real_deepseek_allowed_read_passes_original_workspace_policy() -> TestResult<()> {
    assert!(!std::env::var("DEEPSEEK_API_KEY")?.is_empty());
    assert!(!std::env::var("AIOS_OPENCLAW_PLUGIN_ROOT")?.is_empty());
    let plugin = external_plugin("workspace-isolation")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    let cosight_home = temp.path().join("cosight-home");
    let cred_root = temp.path().join("credentials");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&cosight_home)?;
    let hash = session_hash(SESSION_ID)?;
    let bindings = cred_root.join("bindings");
    std::fs::create_dir_all(&bindings)?;
    std::fs::write(
        bindings.join(format!("{hash}.json")),
        serde_json::to_string(&json!({"sessionKey":SESSION_ID,"correlation_id":CID}))?,
    )?;
    let allowed_dir = work.join(format!("allowed-{CID}"));
    std::fs::create_dir(&allowed_dir)?;
    let allowed_file = allowed_dir.join("ok.txt");
    std::fs::write(&allowed_file, "AIOS_WORKSPACE_REAL_ALLOWED")?;
    let provider = external_real_web_provider(temp.path(), &home, &work)?;
    let mut plugin_spec = external_plugin_worker_spec(
        &node_24(),
        &worker_script(),
        &work,
        &openclaw_root(),
        &plugin,
    );
    plugin_spec
        .env
        .insert("COSIGHTPRO_HOME".into(), cosight_home.display().to_string());
    plugin_spec
        .env
        .insert("CRED_ROOT".into(), cred_root.display().to_string());
    let payload = json!({
        "pluginConfig": {
            "allowedPaths": [format!("{}/allowed-{{correlationId}}", work.display())],
            "systemAllowed": [],
            "dangerousPaths": [],
        }
    });
    let mut host = start(&interop_root, plugin_spec, provider, payload).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "workspace-isolation");
    assert_eq!(description["hooks"].as_array().map_or(0, Vec::len), 5);
    let provider_handle = host.provider_handle().await;
    let prompt = format!(
        "Use the read tool exactly once to read {}. Do not call any other tool or answer from memory. After receiving the tool result, reply exactly {FINAL_TEXT}.",
        allowed_file.display()
    );
    let turn = run_agent(
        &provider_handle,
        run_real_payload(SESSION_ID, &prompt, &work),
    )
    .await?;
    assert_web_standard(&turn);
    let events = turn["events"].as_array().unwrap();
    assert!(
        assistant_text(events).contains(FINAL_TEXT),
        "real assistant text did not contain {FINAL_TEXT}: {events:?}"
    );
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected one real read call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "read");
    let arguments: Value = serde_json::from_str(
        calls[0]["data"]["arguments"]
            .as_str()
            .ok_or("read call arguments must be a JSON string")?,
    )?;
    assert_eq!(arguments["file_path"], allowed_file.display().to_string());
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        1,
        "expected one real read result: {results:?}"
    );
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_ne!(
        results[0]["data"]["message"]["isError"], true,
        "allowed read failed: {}",
        results[0]
    );
    assert!(
        results[0]["data"]["message"]
            .to_string()
            .contains("AIOS_WORKSPACE_REAL_ALLOWED"),
        "real read did not return the marker file content: {}",
        results[0]
    );
    let calls: Vec<u64> = host.describe_plugin().await?["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hook| hook["calls"].as_u64().unwrap())
        .collect();
    assert_eq!(calls, vec![1, 0, 1, 0, 0]);
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["hooks"]["beforeToolCall"], 2);
    assert_eq!(provider_description["hooks"]["configured"], true);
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
