//! sdk-minimal calling one original OpenClaw tool in a separate process.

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
use unified_adapter_dsh::{ProviderWorkerOptions, default_dsh_root, provider_worker_spec};
use unified_adapter_interop::CallOptions;
use unified_adapter_openclaw::{
    CORRELATION_TOOL, default_openclaw_root, mount_payload, plugin_worker_spec, start,
    worker_script,
};

const FINAL_TEXT: &str = "AIOS_OPENCLAW_DIRECT_TOOL_FINAL";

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
    let overlay = directory.join("sdk-minimal.openclaw.patch.yml");
    std::fs::write(
        &overlay,
        format!(
            "- id: tool-registry-native\n  config:\n    allow: [generate_correlation_id]\n- insert:\n    - id: openclaw-direct-tool\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          calls: !!js JSON.parse(process.env.AIOS_DIRECT_TOOL_CALLS)\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT\n",
            standin.display(),
            model.display(),
        ),
    )?;
    Ok(overlay)
}

fn generate_real_overlay(directory: &Path) -> TestResult<PathBuf> {
    let standin = manifest_path("node/standin-plugin.mjs");
    let overlay = directory.join("sdk-minimal.openclaw.real.patch.yml");
    std::fs::write(
        &overlay,
        format!(
            "- id: tool-registry-native\n  config:\n    allow: [generate_correlation_id]\n- insert:\n    - id: openclaw-direct-tool\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n",
            standin.display(),
        ),
    )?;
    Ok(overlay)
}

fn correlation_ids_exact(notifications: &[Value], expected: usize) -> TestResult<Vec<String>> {
    let pattern = Regex::new(r"fault-\d{8}-\d{6}-[0-9a-f]{4}")?;
    let results = tool_events(notifications, "tool/result");
    assert_eq!(
        results.len(),
        expected,
        "unexpected OpenClaw result count: {results:?}"
    );
    let mut ids = Vec::new();
    for result in results {
        assert_eq!(result["data"]["error"], Value::Null);
        assert_eq!(result["data"]["message"]["isError"], false);
        let text = result["data"]["message"].to_string();
        let id = pattern
            .find(&text)
            .ok_or("tool result has no correlation id")?
            .as_str()
            .to_owned();
        assert_eq!(
            result["data"]["meta"]["openclaw"]["details"]["correlation_id"],
            id
        );
        ids.push(id);
    }
    Ok(ids)
}

fn correlation_ids(notifications: &[Value]) -> TestResult<Vec<String>> {
    correlation_ids_exact(notifications, 2)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_minimal_calls_original_openclaw_tool_and_recovers() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let openclaw_root = default_openclaw_root();
    assert!(node.exists());
    assert!(
        openclaw_root
            .join("node_modules/openclaw/package.json")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let requests = temp.path().join("requests.jsonl");
    let overlay = generate_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/correlation-id-generator/index.ts");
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
            json!({ "name": CORRELATION_TOOL, "arguments": {} }),
            json!({ "name": CORRELATION_TOOL, "arguments": {} }),
        ])?,
    );
    let release_failure = temp.path().join("release-failure.flag");
    let mut plugin_spec =
        plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin);
    plugin_spec.env.insert(
        "AIOS_DIRECT_TOOL_TEST_RELEASE_FAIL_ONCE".into(),
        release_failure.display().to_string(),
    );
    let mut host = start(&interop_root, plugin_spec, provider, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    assert_ne!(plugin_snapshot.pid, first_provider.pid);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "correlation-id-generator");
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(description["cleanup"], "active");
    assert_eq!(description["tools"].as_array().unwrap().len(), 1);
    assert_eq!(description["tools"][0]["name"], CORRELATION_TOOL);
    assert_eq!(description["tools"][0]["options"], Value::Null);
    assert!(description["tools"][0]["execute"]["$aiosRef"].is_object());

    // Directly exercise the original OpenClaw execute callback with its native
    // four-argument signature before checking the DSH translation.
    let execute_reference = description["tools"][0]["execute"]["$aiosRef"].clone();
    let native = host
        .plugin_handle()
        .call(
            "interop.reference",
            "1",
            "invoke",
            json!({
                "reference": execute_reference.clone(),
                "method": null,
                "args": ["native-openclaw-call", {}, null, null],
            }),
            CallOptions::default(),
        )
        .await?;
    let native_id = native["details"]["correlation_id"].as_str().unwrap();
    assert!(Regex::new(r"^fault-\d{8}-\d{6}-[0-9a-f]{4}$")?.is_match(native_id));
    assert_eq!(native["content"][0]["text"], native_id);

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("openclaw-initial", "Generate two correlation IDs.")
        .await?;
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let calls = tool_events(&notifications, "tool/call");
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|call| call["data"]["name"] == CORRELATION_TOOL)
    );
    let _ = correlation_ids(&notifications)?;
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["nativeDependencies"], json!(["tools"]));
    assert_eq!(provider_description["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        provider_description["tools"][0]["registrationOrigin"],
        "sdk"
    );
    assert_eq!(provider_description["calls"][CORRELATION_TOOL], 2);
    assert_eq!(provider_description["references"]["localSignals"], 0);
    let latest_description = host.describe_plugin().await?;
    assert_eq!(latest_description["references"]["remoteSignals"], 0);
    assert_eq!(latest_description["references"]["remoteReferences"], 0);
    let references = host.reference_stats();
    assert_eq!(references.grants, 1);
    assert_eq!(references.retired, 0);
    assert_eq!(references.retired_ranges, 1);

    let mut forged = description.clone();
    forged["tools"][0]["execute"] = json!({
        "$aiosRef": {
            "kind": "callback",
            "owner": first_provider.id,
            "ownerEpoch": first_provider.epoch,
            "token": "forged-openclaw-execute",
            "sync": false,
        }
    });
    let error = host
        .plugin_handle()
        .call(
            "openclaw.directTool",
            "1",
            "register",
            json!({"description": forged}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    let error = host
        .plugin_handle()
        .call(
            "openclaw.directTool",
            "1",
            "execute",
            json!({}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "permission_denied");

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
        .run_turn("openclaw-restarted", "Generate IDs after B restarts.")
        .await?;
    let _ = correlation_ids(&notifications)?;
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let restored_description = host.describe_provider().await?;
    assert_eq!(
        restored_description["tools"][0]["registrationOrigin"],
        "restore"
    );
    assert_eq!(restored_description["calls"][CORRELATION_TOOL], 2);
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
    assert_eq!(references.grants, 1);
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
            json!({
                "reference": execute_reference,
                "method": null,
                "args": ["stale-openclaw-call", {}, null, null],
            }),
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
    .map_err(|_| "OpenClaw provider did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_outcome_registration_is_still_withdrawn() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let openclaw_root = default_openclaw_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let requests = temp.path().join("requests.jsonl");
    let overlay = generate_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/correlation-id-generator/index.ts");
    let unknown_after_register = temp.path().join("unknown-after-register.flag");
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
        serde_json::to_string(&[json!({ "name": CORRELATION_TOOL, "arguments": {} })])?,
    );
    provider.env.insert(
        "AIOS_DIRECT_TOOL_TEST_UNKNOWN_AFTER_REGISTER".into(),
        unknown_after_register.display().to_string(),
    );
    let mut host = start(
        &interop_root,
        plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin),
        provider,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let mut description = host.describe_plugin().await?;
    description["tools"][0]["name"] = json!("unknown_outcome_tool");
    std::fs::write(&unknown_after_register, "fail after native registration")?;
    let error = host
        .plugin_handle()
        .call(
            "openclaw.directTool",
            "1",
            "register",
            json!({ "description": description }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "outcome_unknown");
    let registered = host.describe_provider().await?;
    assert_eq!(registered["tools"].as_array().unwrap().len(), 2);
    assert!(
        registered["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "unknown_outcome_tool")
    );

    host.unmount_plugin().await?;
    assert!(
        host.describe_provider().await?["tools"]
            .as_array()
            .unwrap()
            .is_empty(),
        "an unknown-outcome native registration must not escape withdrawal"
    );
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_b_transport_loss_is_not_successful_withdrawal() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let openclaw_root = default_openclaw_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let requests = temp.path().join("requests.jsonl");
    let overlay = generate_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/correlation-id-generator/index.ts");
    let drop_before_unregister = temp.path().join("drop-before-unregister.flag");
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
            json!({ "name": CORRELATION_TOOL, "arguments": {} }),
            json!({ "name": CORRELATION_TOOL, "arguments": {} }),
        ])?,
    );
    provider.env.insert(
        "AIOS_DIRECT_TOOL_TEST_DROP_BEFORE_UNREGISTER".into(),
        drop_before_unregister.display().to_string(),
    );
    let mut host = start(
        &interop_root,
        plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin),
        provider,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    let execute_reference = description["tools"][0]["execute"]["$aiosRef"].clone();
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("before-transport-loss", "Generate IDs.")
        .await?;
    let _ = correlation_ids(&notifications)?;

    std::fs::write(&drop_before_unregister, "drop")?;
    host.unmount_plugin()
        .await
        .expect_err("live-B transport loss must not be accepted as native withdrawal");
    assert!(process_alive(provider_snapshot.pid));
    assert_eq!(host.describe_plugin().await?["cleanup"], "active");
    let native = host
        .plugin_handle()
        .call(
            "interop.reference",
            "1",
            "invoke",
            json!({
                "reference": execute_reference,
                "method": null,
                "args": ["still-live-after-failed-unmount", {}, null, null],
            }),
            CallOptions::default(),
        )
        .await?;
    assert!(native["details"]["correlation_id"].is_string());

    // The SDK still lists and calls the native tool. Its remote execution may
    // fail because interop is down, but the registration was not withdrawn.
    let notifications = sdk
        .run_turn(
            "after-transport-loss",
            "Show whether the tool remains registered.",
        )
        .await?;
    assert_eq!(tool_events(&notifications, "tool/call").len(), 2);
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(provider_snapshot.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "live B did not exit after native SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    Ok(())
}

/// Opt-in live API evidence for the original OpenClaw direct-tool path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_calls_original_openclaw_tool() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let openclaw_root = default_openclaw_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let unused_requests = temp.path().join("unused-real-requests.jsonl");
    let overlay = generate_real_overlay(temp.path())?;
    let plugin = manifest_path("tests/fixtures/correlation-id-generator/index.ts");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &unused_requests,
        final_text: "unused-real-model-fixture",
    });
    provider
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    let host = start(
        &interop_root,
        plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin),
        provider,
        mount_payload(),
    )
    .await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    assert_ne!(plugin_snapshot.pid, first_provider.pid);

    let description = host.describe_plugin().await?;
    let execute_reference = description["tools"][0]["execute"]["$aiosRef"].clone();
    let native = host
        .plugin_handle()
        .call(
            "interop.reference",
            "1",
            "invoke",
            json!({
                "reference": execute_reference,
                "method": null,
                "args": ["real-native-openclaw-call", {}, null, null],
            }),
            CallOptions::default(),
        )
        .await?;
    let native_id = native["details"]["correlation_id"].as_str().unwrap();
    assert!(Regex::new(r"^fault-\d{8}-\d{6}-[0-9a-f]{4}$")?.is_match(native_id));
    assert_eq!(native["content"][0]["text"], native_id);

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let prompt = format!(
        "Call {CORRELATION_TOOL} exactly once. The complete top-level tool argument object must be {{}} with no fields; do not add an arguments wrapper. Do not call any other tool. After receiving the tool result, reply with only the correlation ID returned by that tool."
    );
    let notifications = sdk.run_turn("real-openclaw", &prompt).await?;
    let calls = tool_events(&notifications, "tool/call");
    assert_eq!(calls.len(), 1, "expected one real tool call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], CORRELATION_TOOL);
    assert_eq!(
        serde_json::from_str::<Value>(calls[0]["data"]["arguments"].as_str().unwrap())?,
        json!({})
    );
    let ids = correlation_ids_exact(&notifications, 1)?;
    assert!(
        assistant_text(&notifications).contains(&ids[0]),
        "final assistant answer did not reuse the tool's correlation ID"
    );
    assert_eq!(
        host.describe_provider().await?["calls"][CORRELATION_TOOL],
        1
    );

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
    let notifications = sdk.run_turn("real-openclaw-restarted", &prompt).await?;
    assert_eq!(tool_events(&notifications, "tool/call").len(), 1);
    let restarted_ids = correlation_ids_exact(&notifications, 1)?;
    assert!(assistant_text(&notifications).contains(&restarted_ids[0]));
    assert_eq!(
        host.describe_provider().await?["calls"][CORRELATION_TOOL],
        1
    );

    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(restarted.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "real OpenClaw provider did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}
