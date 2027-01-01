//! sdk-minimal calling one original Claude Code Mod tool without MCP.

#[allow(dead_code)]
#[path = "../../dsh/tests/common/mod.rs"]
mod common;

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use common::{SdkClient, TestResult, assistant_text, tool_events};
use regex::Regex;
use serde_json::{Value, json};
use unified_adapter_claude_code::{
    DICE_TOOL, mount_payload, plugin_worker_spec, start, worker_script,
};
use unified_adapter_dsh::{
    DirectToolRegistrationService, ProviderWorkerOptions, default_dsh_root, provider_worker_spec,
};
use unified_adapter_interop::CallOptions;

const FINAL_TEXT: &str = "AIOS_CLAUDE_MOD_DIRECT_TOOL_FINAL";

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn node_24() -> PathBuf {
    std::env::var_os("AIOS_NODE").map_or_else(
        || PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node"),
        Into::into,
    )
}

fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn generate_overlay(directory: &Path) -> TestResult<PathBuf> {
    let standin = manifest_path("node/standin-plugin.mjs");
    let model = manifest_path("../dsh/tests/fixtures/mock-llm.mjs");
    let overlay = directory.join("sdk-minimal.claude-mod.patch.yml");
    std::fs::write(
        &overlay,
        format!(
            "- id: tool-registry-native\n  config:\n    allow: [mcp__dice-tool__roll]\n- insert:\n    - id: claude-code-direct-tool\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          calls: !!js JSON.parse(process.env.AIOS_DIRECT_TOOL_CALLS)\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT\n",
            standin.display(),
            model.display(),
        ),
    )?;
    Ok(overlay)
}

fn generate_real_overlay(directory: &Path) -> TestResult<PathBuf> {
    let standin = manifest_path("node/standin-plugin.mjs");
    let overlay = directory.join("sdk-minimal.claude-mod.real.patch.yml");
    std::fs::write(
        &overlay,
        format!(
            "- id: tool-registry-native\n  config:\n    allow: [mcp__dice-tool__roll]\n- insert:\n    - id: claude-code-direct-tool\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n",
            standin.display(),
        ),
    )?;
    Ok(overlay)
}

fn generate_middleware_overlay(directory: &Path) -> TestResult<PathBuf> {
    let standin = manifest_path("node/standin-plugin.mjs");
    let policy = manifest_path("tests/fixtures/middleware-probe/native-policy.mjs");
    let model = manifest_path("../dsh/tests/fixtures/mock-llm.mjs");
    let overlay = directory.join("sdk-minimal.claude-middleware.patch.yml");
    std::fs::write(
        &overlay,
        format!(
            "- id: tool-registry-native\n  config:\n    allow: [mcp__middleware-probe__probe]\n- insert:\n    - id: claude-code-direct-tool\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n    - id: claude-native-policy-fixture\n      name: '{}'\n      config:\n        countFile: !!js process.env.AIOS_CLAUDE_TEST_NATIVE_POLICY_COUNT\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          calls: !!js JSON.parse(process.env.AIOS_DIRECT_TOOL_CALLS)\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT\n",
            standin.display(),
            policy.display(),
            model.display(),
        ),
    )?;
    Ok(overlay)
}

fn assert_roll_turn(notifications: &[Value]) {
    let calls = tool_events(notifications, "tool/call");
    assert_eq!(
        calls.len(),
        2,
        "expected valid and invalid roll calls: {calls:?}"
    );
    assert!(calls.iter().all(|call| call["data"]["name"] == DICE_TOOL));
    assert_eq!(
        serde_json::from_str::<Value>(calls[0]["data"]["arguments"].as_str().unwrap()).unwrap(),
        json!({"sides": 6})
    );
    assert_eq!(
        serde_json::from_str::<Value>(calls[1]["data"]["arguments"].as_str().unwrap()).unwrap(),
        json!({"sides": 1})
    );
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_eq!(results[0]["data"]["message"]["isError"], false);
    let valid = results[0]["data"]["message"].to_string();
    assert!(
        Regex::new(r"Rolled [1-6] on a d6\.")
            .unwrap()
            .is_match(&valid),
        "unexpected valid roll result: {valid}"
    );
    assert!(results[0]["data"]["meta"]["claudeCodeMod"]["result"].is_string());
    assert_eq!(results[1]["data"]["message"]["isError"], true);
    assert!(
        results[1]["data"]["message"]
            .to_string()
            .contains("sides must be an integer of 2 or more")
    );
}

fn assert_real_roll_turn(notifications: &[Value]) {
    let calls = tool_events(notifications, "tool/call");
    assert_eq!(calls.len(), 2, "expected valid and invalid roll calls");
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 2);
    let mut sides = calls
        .iter()
        .map(|call| {
            assert_eq!(call["data"]["name"], DICE_TOOL);
            serde_json::from_str::<Value>(call["data"]["arguments"].as_str().unwrap())
                .unwrap()["sides"]
                .as_u64()
                .unwrap()
        })
        .collect::<Vec<_>>();
    sides.sort_unstable();
    assert_eq!(sides, [1, 6]);
    let valid_pattern = Regex::new(r"Rolled [1-6] on a d6\.").unwrap();
    for call in calls {
        let result = results
            .iter()
            .find(|result| result["data"]["message"]["toolCallId"] == call["data"]["callId"])
            .unwrap_or_else(|| panic!("no result for call {call:?}"));
        let arguments =
            serde_json::from_str::<Value>(call["data"]["arguments"].as_str().unwrap()).unwrap();
        if arguments["sides"] == 6 {
            assert_eq!(result["data"]["error"], Value::Null);
            assert_eq!(result["data"]["message"]["isError"], false);
            let valid = result["data"]["message"].to_string();
            assert!(valid_pattern.is_match(&valid));
            assert!(result["data"]["meta"]["claudeCodeMod"]["result"].is_string());
        } else {
            assert_eq!(arguments["sides"], 1);
            assert_eq!(result["data"]["message"]["isError"], true);
            assert!(
                result["data"]["message"]
                    .to_string()
                    .contains("sides must be an integer of 2 or more")
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_minimal_calls_original_claude_mod_and_recovers() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let requests = temp.path().join("requests.jsonl");
    let overlay = generate_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/dice-tool/hooks/register.ts");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &requests,
        final_text: FINAL_TEXT,
    });
    provider.env.insert(
        "AIOS_DIRECT_TOOL_CALLS".into(),
        serde_json::to_string(&[
            json!({ "name": DICE_TOOL, "arguments": {"sides": 6} }),
            json!({ "name": DICE_TOOL, "arguments": {"sides": 1} }),
        ])?,
    );
    let release_failure = temp.path().join("release-failure.flag");
    let mut plugin_spec = plugin_worker_spec(&node, &worker_script(), &work, &plugin);
    plugin_spec.env.insert(
        "AIOS_DIRECT_TOOL_TEST_RELEASE_FAIL_ONCE".into(),
        release_failure.display().to_string(),
    );
    let mut host = start(&interop_root, plugin_spec, provider, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    assert_ne!(plugin_snapshot.pid, first_provider.pid);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "dice-tool");
    assert_eq!(description["transport"], "claude-code-mod");
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(description["tools"].as_array().unwrap().len(), 0);
    assert_eq!(description["hooks"].as_array().unwrap().len(), 2);
    assert_eq!(description["hooks"][0]["event"], "session.start");
    assert_eq!(description["hooks"][1]["event"], "tool.call");
    assert_eq!(description["hooks"][1]["matcher"]["tool"], DICE_TOOL);

    let reference = description["hooks"][1]["handler"]["$aiosRef"].clone();
    let native = host
        .plugin_handle()
        .call(
            "interop.reference",
            "1",
            "invoke",
            json!({"reference": reference, "method": null, "args": [{"tool": DICE_TOOL, "tool_use_id": "native-d6", "sides": 6}, null, null]}),
            CallOptions::default(),
        )
        .await?;
    assert!(Regex::new(r"^Rolled [1-6] on a d6\.$")?.is_match(native["result"].as_str().unwrap()));
    let invalid = host
        .plugin_handle()
        .call(
            "interop.reference",
            "1",
            "invoke",
            json!({"reference": reference, "method": null, "args": [{"tool": DICE_TOOL, "tool_use_id": "native-d1", "sides": 1}, null, null]}),
            CallOptions::default(),
        )
        .await?;
    assert_eq!(invalid["isError"], true);
    assert!(
        invalid["result"]
            .as_str()
            .unwrap()
            .contains("integer of 2 or more")
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("claude-mod-initial", "Roll d6 and then reject d1.")
        .await?;
    assert_roll_turn(&notifications);
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["transport"], "claude-code-mod");
    assert_eq!(provider_description["nativeDependencies"], json!(["tools"]));
    assert_eq!(provider_description["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        provider_description["tools"][0]["registrationOrigin"],
        "sdk"
    );
    assert_eq!(provider_description["sessionStarts"], 1);
    assert_eq!(provider_description["toolCallDispatches"], 2);
    assert_eq!(provider_description["fallbackExecutions"], 0);
    assert_eq!(provider_description["continuations"], 0);
    assert_eq!(provider_description["calls"][DICE_TOOL], 2);
    assert_eq!(provider_description["references"]["localSignals"], 0);
    let latest_description = host.describe_plugin().await?;
    assert_eq!(latest_description["tools"].as_array().unwrap().len(), 1);
    assert_eq!(latest_description["tools"][0]["name"], DICE_TOOL);
    assert_eq!(
        latest_description["tools"][0]["parameters"]["properties"]["sides"]["minimum"],
        2
    );
    assert_eq!(latest_description["references"]["remoteSignals"], 0);
    assert_eq!(latest_description["references"]["remoteReferences"], 0);
    let references = host.reference_stats();
    assert_eq!(references.grants, 2);
    assert_eq!(references.retired, 0);
    assert_eq!(references.retired_ranges, 1);

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("claude-mod-restarted", "Roll again after B restarts.")
        .await?;
    assert_roll_turn(&notifications);
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let restarted_description = host.describe_provider().await?;
    assert_eq!(restarted_description["sessionStarts"], 1);
    assert_eq!(restarted_description["toolCallDispatches"], 2);
    assert_eq!(restarted_description["fallbackExecutions"], 0);
    assert_eq!(restarted_description["continuations"], 0);
    assert_eq!(
        restarted_description["tools"][0]["registrationOrigin"],
        "sdk"
    );
    assert_eq!(
        host.describe_provider().await?["references"]["localSignals"],
        0
    );
    assert_eq!(
        host.describe_plugin().await?["references"]["remoteSignals"],
        0
    );
    assert_eq!(
        host.describe_plugin().await?["references"]["remoteReferences"],
        0
    );
    let references = host.reference_stats();
    assert_eq!(references.grants, 2);
    assert_eq!(references.retired, 0);
    assert_eq!(references.retired_ranges, 1);

    std::fs::write(&release_failure, "fail once")?;
    assert!(host.unmount_plugin().await.is_err());
    assert_eq!(host.describe_plugin().await?["cleanup"], "failed");
    assert_eq!(
        host.describe_plugin().await?["tools"]
            .as_array()
            .map_or(0, Vec::len),
        1
    );
    host.unmount_plugin().await?;
    assert!(
        host.describe_provider().await?["tools"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(host.describe_plugin().await?["cleanup"], "disposed");
    assert!(
        host.describe_plugin().await?["tools"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let stale = host
        .plugin_handle()
        .call(
            "interop.reference",
            "1",
            "invoke",
            json!({"reference": reference, "method": null, "args": [{"tool": DICE_TOOL, "tool_use_id": "stale-d6", "sides": 6}, null, null]}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.code(), "binding_retired");
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(restarted.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "Claude Mod provider did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn catch_replays_next_once_and_preserves_native_results() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let requests = temp.path().join("requests.jsonl");
    let native_count = temp.path().join("native-policy-count.txt");
    let overlay = generate_middleware_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/middleware-probe/hooks/register.ts");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &requests,
        final_text: FINAL_TEXT,
    });
    provider.env.insert(
        "AIOS_DIRECT_TOOL_CALLS".into(),
        serde_json::to_string(&[json!({
            "name": "mcp__middleware-probe__probe",
            "arguments": {},
        })])?,
    );
    provider.env.insert(
        "AIOS_CLAUDE_TEST_NATIVE_POLICY_COUNT".into(),
        native_count.display().to_string(),
    );
    let mut host = start(
        &interop_root,
        plugin_worker_spec(&node, &worker_script(), &work, &plugin),
        provider,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("claude-middleware-probe", "Exercise the middleware probe.")
        .await?;
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let results = tool_events(&notifications, "tool/result");
    assert_eq!(
        results.len(),
        1,
        "unexpected middleware results: {results:?}"
    );
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_eq!(results[0]["data"]["message"]["isError"], false);
    assert_eq!(
        results[0]["data"]["meta"]["nativePolicy"]["calls"], 1,
        "the native result and metadata must survive delegation"
    );
    assert_eq!(
        std::fs::read_to_string(&native_count)?,
        "1",
        "catch replay must not execute the downstream listener twice"
    );
    let model_requests = std::fs::read_to_string(&requests)?;
    assert!(
        model_requests.contains("NATIVE_ADDITIONAL_CONTEXT_MARKER"),
        "native additionalContexts must reach the next model request"
    );
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["sessionStarts"], 1);
    assert_eq!(provider_description["toolCallDispatches"], 1);
    assert_eq!(provider_description["fallbackExecutions"], 0);
    assert_eq!(provider_description["continuations"], 0);
    assert_eq!(
        host.describe_plugin().await?["references"]["remoteReferences"],
        0
    );

    host.unmount_plugin().await?;
    assert!(
        host.describe_provider().await?["tools"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(provider_snapshot.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "middleware provider did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spontaneous_provider_sigkill_withdraws_target_and_recovers_preserving_a() -> TestResult<()>
{
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let requests = temp.path().join("requests.jsonl");
    let overlay = generate_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/dice-tool/hooks/register.ts");
    let mut provider_spec = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &requests,
        final_text: FINAL_TEXT,
    });
    provider_spec.env.insert(
        "AIOS_DIRECT_TOOL_CALLS".into(),
        serde_json::to_string(&[
            json!({ "name": DICE_TOOL, "arguments": {"sides": 6} }),
            json!({ "name": DICE_TOOL, "arguments": {"sides": 1} }),
        ])?,
    );
    let plugin_spec = plugin_worker_spec(&node, &worker_script(), &work, &plugin);
    let interop_root = temp.path().join("interop");
    let host = start(&interop_root, plugin_spec, provider_spec, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;

    {
        let (stdin, stdout) = host.take_provider_stdio().await?;
        let mut sdk = SdkClient::new(stdin, stdout);
        sdk.initialize(&work).await?;
        let notifications = sdk
            .run_turn("claude-before-sigkill", "Roll d6 and then reject d1.")
            .await?;
        assert_roll_turn(&notifications);
        assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    }
    assert!(
        host.kernel()
            .service::<DirectToolRegistrationService>(host.scope())
            .is_some(),
        "direct-tool kernel target must be mounted before crash"
    );

    assert!(
        Command::new("kill")
            .args(["-KILL", &first_provider.pid.to_string()])
            .status()?
            .success()
    );

    // Transport EOF can trigger withdrawal before the OS reports that the child has exited.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if !host.provider_mounted().await
                && !host.provider_worker().await.healthy
                && host
                    .kernel()
                    .service::<DirectToolRegistrationService>(host.scope())
                    .is_none()
                && host.provider_handle().await.process_exited().await?
            {
                return TestResult::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| "timed out waiting for target withdrawal and provider exit")??;

    assert!(!process_alive(first_provider.pid));
    // B's crash must never unmount A; A stays live with its original hooks.
    let a_after = host.plugin_worker();
    assert!(a_after.healthy);
    assert_eq!(a_after.pid, plugin_snapshot.pid);
    assert_eq!(a_after.epoch, plugin_snapshot.epoch);
    let a_description = host.describe_plugin().await?;
    assert_eq!(a_description["cleanup"], "active");
    assert_eq!(a_description["hooks"].as_array().map(Vec::len), Some(2));

    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert!(restarted.healthy);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);
    assert_eq!(host.plugin_worker().epoch, plugin_snapshot.epoch);
    assert!(host.provider_mounted().await);
    assert!(
        host.kernel()
            .service::<DirectToolRegistrationService>(host.scope())
            .is_some()
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("claude-after-crash-restart", "Roll d6 and then reject d1.")
        .await?;
    assert_roll_turn(&notifications);
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["toolCallDispatches"], 2);
    assert_eq!(provider_description["sessionStarts"], 1);
    assert_eq!(provider_description["tools"][0]["name"], DICE_TOOL);

    drop(sdk);
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_tool_sigkill_retries_failed_withdrawal_and_fences_late_epoch() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let overlay = generate_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/dice-tool/hooks/register.ts");
    let mut provider_spec = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &temp.path().join("requests.jsonl"),
        final_text: FINAL_TEXT,
    });
    provider_spec.env.insert(
        "AIOS_DIRECT_TOOL_CALLS".into(),
        serde_json::to_string(&[
            json!({ "name": DICE_TOOL, "arguments": {"sides": 6} }),
            json!({ "name": DICE_TOOL, "arguments": {"sides": 1} }),
        ])?,
    );
    let interop_root = temp.path().join("interop");
    let host = start(
        &interop_root,
        plugin_worker_spec(&node, &worker_script(), &work, &plugin),
        provider_spec,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;

    host.set_provider_withdrawal_fault_for_test(true);
    assert!(
        Command::new("kill")
            .args(["-KILL", &first_provider.pid.to_string()])
            .status()?
            .success()
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        while host.provider_mounted().await
            || !host.provider_cleanup_failed().await
            || !host.provider_handle().await.process_exited().await?
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        TestResult::Ok(())
    })
    .await
    .map_err(|_| "timed out waiting for target withdrawal failure and provider exit")??;
    assert_eq!(host.provider_worker().await.epoch, first_provider.epoch);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);
    assert_eq!(host.plugin_worker().epoch, plugin_snapshot.epoch);

    let blocked = host
        .restart_provider()
        .await
        .expect_err("restart must fail while target withdrawal fault remains");
    assert!(
        blocked
            .to_string()
            .contains("injected provider target withdrawal failure"),
        "{blocked}"
    );
    assert!(!host.provider_mounted().await);
    assert_eq!(host.provider_worker().await.epoch, first_provider.epoch);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);

    host.set_provider_withdrawal_fault_for_test(false);
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);
    assert_eq!(host.plugin_worker().epoch, plugin_snapshot.epoch);
    assert!(
        host.kernel()
            .service::<DirectToolRegistrationService>(host.scope())
            .is_some()
    );

    // Late duplicate epoch-1 notice after restart cannot clear epoch 2 target.
    host.deliver_revocation_for_test(&first_provider.id, first_provider.epoch);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(host.provider_mounted().await);
    assert_eq!(host.provider_worker().await.epoch, restarted.epoch);
    assert!(host.provider_worker().await.healthy);
    assert!(
        host.kernel()
            .service::<DirectToolRegistrationService>(host.scope())
            .is_some()
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("after-duplicate-notice", "Roll d6 and then reject d1.")
        .await?;
    assert_roll_turn(&notifications);
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));

    drop(sdk);
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    Ok(())
}

/// Opt-in live-model evidence for the original direct Mod callback. The
/// provider overlay deliberately contains no scripted model plugin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_calls_original_claude_mod() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let overlay = generate_real_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/dice-tool/hooks/register.ts");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &temp.path().join("unused-real-requests.jsonl"),
        final_text: "unused-real-model-fixture",
    });
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let host = start(
        &interop_root,
        plugin_worker_spec(&node, &worker_script(), &work, &plugin),
        provider,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    assert_eq!(
        host.describe_plugin().await?["nativeDependencies"],
        json!([])
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let prompt = "Call mcp__dice-tool__roll exactly twice and use no other tool. First call it with {\"sides\":6}. Then deliberately call it with {\"sides\":1} to exercise the Mod's native validation. After receiving both tool results, reply exactly AIOS_REAL_CLAUDE_MOD_DONE.";
    let notifications = sdk.run_turn("real-claude-mod", prompt).await?;
    assert_real_roll_turn(&notifications);
    assert!(assistant_text(&notifications).contains("AIOS_REAL_CLAUDE_MOD_DONE"));
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["calls"][DICE_TOOL], 2);
    assert_eq!(provider_description["references"]["localSignals"], 0);
    let plugin_description = host.describe_plugin().await?;
    assert_eq!(plugin_description["references"]["remoteSignals"], 0);
    assert_eq!(plugin_description["references"]["remoteReferences"], 0);

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-claude-mod-restarted", prompt).await?;
    assert_real_roll_turn(&notifications);
    assert!(assistant_text(&notifications).contains("AIOS_REAL_CLAUDE_MOD_DONE"));
    assert_eq!(host.describe_provider().await?["calls"][DICE_TOOL], 2);

    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(restarted.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "real Claude Mod provider did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}
