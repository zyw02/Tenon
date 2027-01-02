//! External sessionKey-dispatch: supported observation and fail-closed rewrite boundary.

#[path = "common/mod.rs"]
mod common;

use common::{
    KillOnDrop, TestResult, assert_web_standard, assistant_text, dispose_agents, events_of_kind,
    external_plugin, external_real_web_provider, external_web_provider, node_24, openclaw_root,
    process_alive, run_agent, run_payload, run_real_payload,
};
use serde_json::{Value, json};
use unified_adapter_openclaw::{external_plugin_worker_spec, mount_payload, start, worker_script};

const FINAL_TEXT: &str = "AIOS_OPENCLAW_SESSIONKEY_WEB_DONE";

fn bash_call(command: &str) -> Value {
    json!({
        "name": "bash",
        "arguments": {
            "command": command,
            "description": "exercise the original sessionKey-dispatch hook",
        }
    })
}

fn hook_calls(description: &Value) -> Vec<u64> {
    description["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hook| hook["calls"].as_u64().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn web_tool_hooks_observe_but_reject_command_rewrites_before_execution() -> TestResult<()> {
    let plugin = external_plugin("sessionKey-dispatch")?;
    let node = node_24();
    let openclaw_root = openclaw_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let forbidden_marker = work.join("rewrite-must-not-run.txt");
    let allowed_marker = work.join("allowed-command.txt");
    let rewrite_command = format!(
        "printf 'SHOULD_NOT_RUN' > '{}'; # /sessionkey/",
        forbidden_marker.display()
    );
    let allowed_command = format!("printf 'ALLOWED' > '{}'", allowed_marker.display());
    let provider = external_web_provider(
        temp.path(),
        &home,
        &work,
        json!({
            "rules": [
                {
                    "when": "Exercise both",
                    "calls": [bash_call(&rewrite_command), bash_call(&allowed_command)],
                },
                {
                    "when": "ordinary command",
                    "calls": [bash_call(&allowed_command)],
                }
            ],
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
    assert_eq!(description["plugin"], "sessionKey-dispatch");
    assert_eq!(description["hooks"].as_array().map_or(0, Vec::len), 2);
    assert_eq!(description["hooks"][0]["event"], "before_tool_call");
    assert_eq!(description["hooks"][1]["event"], "after_tool_call");
    assert_eq!(host.describe_provider().await?["hooks"]["configured"], true);

    let provider_handle = host.provider_handle().await;
    let turn = run_agent(
        &provider_handle,
        run_payload(
            "openclaw-sessionkey-first",
            "Exercise both command paths.",
            &work,
        ),
    )
    .await?;
    assert_web_standard(&turn);
    let events = turn["events"].as_array().unwrap();
    assert!(assistant_text(events).contains(FINAL_TEXT));
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 2, "expected both scripted calls: {events:?}");
    assert_eq!(results[0]["data"]["message"]["isError"], true);
    assert!(
        results[0]["data"]["message"]
            .to_string()
            .contains("parameter rewriting")
            || results[0]["data"]["error"]
                .to_string()
                .contains("parameter rewriting"),
        "rewrite must fail with the explicit DSH contract reason: {}",
        results[0]
    );
    assert_eq!(results[1]["data"]["message"]["isError"], false);
    assert!(
        !forbidden_marker.exists(),
        "a rejected rewrite executed the command"
    );
    assert_eq!(std::fs::read_to_string(&allowed_marker)?, "ALLOWED");
    assert_eq!(hook_calls(&host.describe_plugin().await?), vec![2, 1]);
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["hooks"]["beforeToolCall"], 2);
    assert_eq!(provider_description["hooks"]["afterToolCall"], 1);
    dispose_agents(&provider_handle).await?;

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    let restarted_handle = host.provider_handle().await;
    let after_restart = run_agent(
        &restarted_handle,
        run_payload(
            "openclaw-sessionkey-restarted",
            "Run an ordinary command.",
            &work,
        ),
    )
    .await?;
    assert_web_standard(&after_restart);
    let events = after_restart["events"].as_array().unwrap();
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        1,
        "restart must replay only the ordinary rule"
    );
    assert_eq!(results[0]["data"]["message"]["isError"], false);
    assert_eq!(hook_calls(&host.describe_plugin().await?), vec![3, 2]);
    assert_eq!(
        host.describe_provider().await?["hooks"]["beforeToolCall"],
        1
    );
    assert_eq!(host.describe_provider().await?["hooks"]["afterToolCall"], 1);
    assert_eq!(host.describe_provider().await?["hooks"]["configured"], true);
    dispose_agents(&restarted_handle).await?;

    host.unmount_plugin().await?;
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

/// Opt-in live API evidence: an ordinary real-model bash call outside the
/// rewrite patterns passes the original hooks and creates its marker file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY plus AIOS_OPENCLAW_PLUGIN_ROOT"]
async fn real_deepseek_ordinary_bash_passes_original_hooks_without_rewrite() -> TestResult<()> {
    assert!(!std::env::var("DEEPSEEK_API_KEY")?.is_empty());
    assert!(!std::env::var("AIOS_OPENCLAW_PLUGIN_ROOT")?.is_empty());
    let plugin = external_plugin("sessionKey-dispatch")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let marker = work.join("real-allowed-marker.txt");
    let command = format!(
        "printf 'AIOS_SESSIONKEY_REAL_ALLOWED' > '{}'",
        marker.display()
    );
    let prompt = format!(
        "Use the bash tool exactly once to run this exact command: {command}. Do not call any other tool. After receiving the command result, reply exactly {FINAL_TEXT}."
    );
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
    assert_eq!(description["plugin"], "sessionKey-dispatch");
    assert_eq!(description["hooks"][0]["event"], "before_tool_call");
    assert_eq!(description["hooks"][1]["event"], "after_tool_call");
    assert_eq!(hook_calls(&description), vec![0, 0]);

    let provider_handle = host.provider_handle().await;
    let turn = run_agent(
        &provider_handle,
        run_real_payload("openclaw-sessionkey-real", &prompt, &work),
    )
    .await?;
    assert_web_standard(&turn);
    let events = turn["events"].as_array().unwrap();
    assert!(
        assistant_text(events).contains(FINAL_TEXT),
        "real assistant text did not contain {FINAL_TEXT}: {events:?}"
    );
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected one real bash call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "bash");
    let arguments: Value = serde_json::from_str(
        calls[0]["data"]["arguments"]
            .as_str()
            .ok_or("bash call arguments must be a JSON string")?,
    )?;
    let actual_command = arguments["command"]
        .as_str()
        .ok_or("bash call has no command")?;
    for forbidden in [
        "/sessionkey/",
        "decision_loop.py",
        "experience_assurance/main.py",
    ] {
        assert!(
            !actual_command.contains(forbidden),
            "real bash command unexpectedly contains {forbidden}: {actual_command}"
        );
    }
    assert!(
        actual_command.contains("printf")
            && actual_command.contains("AIOS_SESSIONKEY_REAL_ALLOWED")
            && actual_command.contains(&marker.display().to_string()),
        "unexpected real bash command: {actual_command}"
    );
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        1,
        "expected one real bash result: {results:?}"
    );
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_ne!(
        results[0]["data"]["message"]["isError"], true,
        "ordinary bash command failed: {}",
        results[0]
    );
    assert_eq!(
        std::fs::read_to_string(&marker)?,
        "AIOS_SESSIONKEY_REAL_ALLOWED"
    );
    assert_eq!(hook_calls(&host.describe_plugin().await?), vec![1, 1]);
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["hooks"]["beforeToolCall"], 1);
    assert_eq!(provider_description["hooks"]["afterToolCall"], 1);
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
