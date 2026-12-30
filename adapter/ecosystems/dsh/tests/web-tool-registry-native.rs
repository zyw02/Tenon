//! Native `web` profile single-component root `@deepseek-ai/dsh-tool-registry-native` split.
//!
//! Native B runs official `--profile web` with root `tool-registry-native` enabled and
//! the `standard` preset unchanged. Split B disables only that root registry and
//! keeps every other Web component; A mounts only the original registry with `allow`
//! omitted (no native support plugins), so `web_fetch` and `bash` stay visible. This
//! is root-selection evidence, not a preset-scoped migration claim.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshHost, SplitComponent, TOOL_REGISTRY_MOUNT_ID, WEB_AGENT_TEST_CONTRACT,
    WebProviderWorkerOptions,
    contracts::{TOOL_FS_CONTRACTS, TOOL_REGISTRY_CONTRACTS, WORKER_MOUNT_CONTRACT},
    default_dsh_root, plugin_worker_spec, web_agent_test_contract, web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, Interop, WorkerHandle, WorkerSpec};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const MARKER: &str = "AIOS_DSH_WEB_TOOL_ROOT_MARKER_7C2E";
const FINAL_TEXT: &str = "AIOS_DSH_WEB_TOOL_ROOT_READ_DONE";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_TOOL_ROOT_READ_DONE";
const RUN_TIMEOUT: Duration = Duration::from_secs(180);

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn node_24() -> PathBuf {
    if let Some(node) = std::env::var_os("AIOS_NODE") {
        return node.into();
    }
    let pinned = PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node");
    if pinned.exists() {
        pinned
    } else {
        "node".into()
    }
}

/// Backstop for assertion panics or early `?` returns: SIGKILL any worker that
/// was not already shut down so it cannot outlive the test holding pipes open.
struct KillOnDrop(Vec<u32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for pid in &self.0 {
            if process_alive(*pid) {
                let _ = Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }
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

fn title_config(real: bool) -> String {
    let (provider, model) = if real {
        ("deepseek-official", "deepseek-flash")
    } else {
        ("mock", "scripted-title")
    };
    format!(
        "- id: session-title-llm\n  config:\n    targetWords: 5\n    targetCjkCharacters: 10\n    maxInputBytes: 4096\n    maxOutputTokens: 64\n    timeoutMs: 60000\n    provider: {provider}\n    model: {model}\n"
    )
}

/// Standard preset is intentionally left untouched: only the root registry row is
/// toggled, alongside the test model/title configuration and Web Agent driver.
fn generate_web_overlay(
    directory: &Path,
    native_root_registry: bool,
    real: bool,
    name: &str,
) -> TestResult<PathBuf> {
    let mut yaml = format!(
        "- id: tool-registry-native\n  disabled: {}\n",
        if native_root_registry {
            "false"
        } else {
            "true"
        }
    );
    yaml.push_str(&title_config(real));
    yaml.push_str(
        "- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n",
    );
    yaml.push_str(&format!(
        "- insert:\n    - id: dsh-web-test-driver\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        manifest_path("tests/fixtures/web-driver-plugin.mjs").display()
    ));
    if !real {
        yaml.push_str(&format!(
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          filePath: !!js process.env.AIOS_DSH_MOCK_READ_PATH\n          offset: 1\n          limit: 2000\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT ?? '{FINAL_TEXT}'\n",
            manifest_path("tests/fixtures/mock-llm.mjs").display()
        ));
    } else {
        yaml.push_str(
            "- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n",
        );
    }
    let overlay = directory.join(name);
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

fn web_spec(
    node: &Path,
    dsh_root: &Path,
    overlay: &Path,
    home: &Path,
    work: &Path,
    marker: &Path,
    requests: &Path,
) -> WorkerSpec {
    web_provider_worker_spec(WebProviderWorkerOptions {
        node,
        dsh_root,
        overlay,
        dsh_home: home,
        cwd: work,
        read_path: marker,
        requests_file: requests,
        final_text: FINAL_TEXT,
    })
}

fn read_prompt(marker: &Path, final_text: &str) -> String {
    format!(
        "Use the read tool exactly once to read {}. Do not use bash or any other tool. After receiving the tool result, reply exactly {final_text}.",
        marker.display()
    )
}

async fn run_agent(worker: &WorkerHandle, payload: Value) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "run",
            payload,
            CallOptions {
                timeout: Some(RUN_TIMEOUT),
                parent_request_id: None,
            },
        )
        .await?)
}

async fn dispose_agents(worker: &WorkerHandle) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "dispose",
            json!({}),
            CallOptions {
                timeout: Some(Duration::from_secs(30)),
                parent_request_id: None,
            },
        )
        .await?)
}

fn run_payload(session_id: &str, text: &str, work: &Path, real: bool) -> Value {
    let mut payload = json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": if real { "deepseek-official" } else { "mock" },
        "model": if real { "deepseek-flash" } else { "scripted-root-read" },
        "preset": "standard",
        "maxTokens": if real { 512 } else { 128 },
    });
    if real {
        payload["reasoningEffort"] = "off".into();
    }
    payload
}

fn events_of_kind<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["type"] == kind)
        .collect()
}

fn assistant_text(events: &[Value]) -> String {
    let mut text = String::new();
    for event in events_of_kind(events, "assistant/message") {
        if let Some(blocks) = event["data"]["message"]["content"].as_array() {
            for block in blocks {
                if block["type"] == "text" {
                    text.push_str(block["text"].as_str().unwrap_or_default());
                }
            }
        }
    }
    text
}

fn result_text(result_event: &Value) -> String {
    let mut text = String::new();
    if let Some(blocks) = result_event["data"]["message"]["content"].as_array() {
        for block in blocks {
            if block["type"] == "text" {
                text.push_str(block["text"].as_str().unwrap_or_default());
            }
        }
    }
    text
}

fn count_tool(visible: &[Value], name: &str) -> usize {
    visible
        .iter()
        .filter(|tool| tool.as_str() == Some(name))
        .count()
}

fn assert_unfiltered_tools(visible: &Value) -> &Vec<Value> {
    let tools = visible
        .as_array()
        .unwrap_or_else(|| panic!("expected visible tools array, got {visible}"));
    for name in ["read", "web_fetch", "bash"] {
        assert_eq!(
            count_tool(tools, name),
            1,
            "unfiltered root must expose exactly one {name}: {tools:?}"
        );
    }
    assert!(
        tools.len() > 5,
        "allow-omitted root must retain the rest of standard's catalog, not just read: {tools:?}"
    );
    tools
}

fn assert_read_turn(result: &Value, expected_final: &str) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
    assert_unfiltered_tools(&result["visibleTools"]);

    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected one read call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "read");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 1, "expected one read result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_ne!(results[0]["data"]["message"]["isError"], true);
    assert!(
        result_text(results[0]).contains(MARKER),
        "read result must contain marker from workspace file: {results:?}"
    );
    assert!(
        assistant_text(events).contains(expected_final),
        "assistant text did not contain {expected_final}: {events:?}"
    );
}

async fn start_native_web(root: &Path, spec: WorkerSpec) -> TestResult<(Interop, WorkerHandle)> {
    let interop = Interop::new(root)?;
    let worker = interop.spawn(spec).await?;
    interop.bind_remote(worker.id(), worker.id(), web_agent_test_contract())?;
    Ok((interop, worker))
}

async fn wait_fiber_state(host: &DshHost, state: u64) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let description = host.describe_plugin().await?;
            if description["mounts"][0]["fiberState"].as_u64() == Some(state) {
                return Ok(description);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("A did not enter native Cordis fiber state {state}"))?
}

fn mounts(description: &Value) -> &[Value] {
    description["mounts"].as_array().map_or(&[], Vec::as_slice)
}

fn assert_web_root_mounted(description: &Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    let mount = &description["mounts"][0];
    assert_eq!(mount["instance"], TOOL_REGISTRY_MOUNT_ID);
    assert_eq!(mount["module"], "@deepseek-ai/dsh-tool-registry-native");
    assert_eq!(mount["fiberState"], 2);
    assert_eq!(mount["services"], json!(["dsh.tools.root"]));
    assert_eq!(
        mount["config"],
        json!({}),
        "A must run original registry with allow omitted, never the sdk-minimal ['read'] filter"
    );
    assert!(mount["config"].get("allow").is_none());
    let plugin_inventory = description["mirror"]["plugins"]
        .as_array()
        .expect("A Cordis plugin inventory");
    assert!(!plugin_inventory.is_empty());
    assert!(
        plugin_inventory
            .iter()
            .all(|plugin| plugin["name"] == "native-tool-registry"),
        "A must not contain adapter support plugins: {plugin_inventory:?}"
    );
    assert_eq!(
        plugin_inventory
            .iter()
            .filter(|plugin| plugin["state"] == 2)
            .count(),
        1,
        "A must have exactly one active original native tool registry: {plugin_inventory:?}"
    );
}

fn has_native_service(description: &Value, name: &str) -> bool {
    description["nativeServices"]
        .as_array()
        .is_some_and(|services| services.iter().any(|entry| entry["service"] == name))
}

/// Verify worker admission rules for config overrides on a bare A process.
async fn assert_registry_config_admission(
    node: &Path,
    dsh_root: &Path,
    work: &Path,
    interop_root: &Path,
) -> TestResult<()> {
    let interop = Interop::new(interop_root)?;
    let worker = interop
        .spawn(plugin_worker_spec(
            node,
            &manifest_path("node/worker.mjs"),
            work,
            dsh_root,
        ))
        .await?;
    interop.bind_remote(
        worker.id(),
        worker.id(),
        unified_adapter_dsh::worker_lifecycle_contract(),
    )?;
    let mut guard = KillOnDrop(vec![worker.pid()]);
    let call_options = || CallOptions {
        timeout: Some(Duration::from_secs(15)),
        parent_request_id: None,
    };
    let invalid_overrides = [
        Value::Null,
        json!([]),
        json!("read"),
        json!({"allow": "read"}),
        json!({"allow": [""]}),
        json!({"allow": ["read", ""]}),
        json!({"allow": ["read", 7]}),
        json!({"allow": null}),
        json!({"unknown": true}),
        json!({"allow": ["read"], "extra": []}),
    ];
    for config in invalid_overrides {
        let error = worker
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                json!({
                    "instance": "tool-registry-native",
                    "config": config,
                    "descriptors": TOOL_REGISTRY_CONTRACTS,
                }),
                call_options(),
            )
            .await
            .expect_err("invalid registry config override must be rejected");
        assert_eq!(
            error.code(),
            "invalid_request",
            "override {config}: {error}"
        );
    }

    let other_override = worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            "mount",
            json!({
                "instance": "tool-fs",
                "config": {},
                "descriptors": TOOL_FS_CONTRACTS,
            }),
            call_options(),
        )
        .await
        .expect_err("config override on another component must be rejected");
    assert_eq!(other_override.code(), "invalid_request");

    let described = worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            "describe",
            json!({}),
            call_options(),
        )
        .await?;
    assert_eq!(
        mounts(&described),
        &[] as &[Value],
        "no rejected mount may leak"
    );
    let worker_id = worker.id().to_owned();
    let pid = worker.pid();
    interop.shutdown().await?;
    assert!(!process_alive(pid));
    guard.0.clear();
    assert!(!interop_root.join(&worker_id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_tool_root_with_restart() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let standard_preset =
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml");
    assert!(standard_preset.exists());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-tool-registry-native/lib/index.js")
            .exists()
    );
    let standard_source_before = std::fs::read_to_string(&standard_preset)?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, format!("web native root\n{MARKER}\n"))?;

    assert_registry_config_admission(
        &node,
        &dsh_root,
        &work,
        &temp.path().join("config-validation-interop"),
    )
    .await?;

    // Native baseline: official web profile with root registry enabled (allow
    // omitted by default), standard preset unchanged, scripted mock model.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay =
        generate_web_overlay(temp.path(), true, false, "web-tool-root-native.patch.yml")?;
    let native_root = temp.path().join("native-interop");
    let native_spec = web_spec(
        &node,
        &dsh_root,
        &native_overlay,
        &native_home,
        &work,
        &marker,
        &native_requests,
    );
    assert_eq!(&native_spec.args[1..3], ["--profile", "web"]);
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-native-tool-root",
            &read_prompt(&marker, FINAL_TEXT),
            &work,
            false,
        ),
    )
    .await?;
    assert_read_turn(&native, FINAL_TEXT);
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(native_disposed["disposed"], json!(["web-native-tool-root"]));
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    native_guard.0.clear();
    assert!(!native_root.join(&native_id).exists());

    // Split: B disables root tool-registry-native only; A runs original registry
    // with config {} (allow omitted).
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay =
        generate_web_overlay(temp.path(), false, false, "web-tool-root-split.patch.yml")?;
    let provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &marker,
        &split_requests,
    );
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolRegistryNativeWeb,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut split_guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    let stale_provider = host.provider_handle().await;
    let description = host.describe_plugin().await?;
    assert_web_root_mounted(&description);
    assert_eq!(
        description["mirror"]["calls"]["dsh.tools.root.setRoot"], 1,
        "A must mirror root setRoot exactly once on initial activation"
    );
    let provider_description = host.describe_provider().await?;
    assert_eq!(
        provider_description["calls"]["dsh.tools.root.setRoot"], 1,
        "B native root setRoot must be mirrored once initially: {provider_description}"
    );
    assert!(has_native_service(&provider_description, "dsh.tools"));
    assert!(
        provider_description["visibleTools"].is_array(),
        "B unscoped root view must be readable without error: {provider_description}"
    );

    // Out-of-descriptor direct calls and forged root handles are denied.
    let error = host
        .plugin_handle()
        .call(
            "dsh.tools.root",
            "1",
            "getAll",
            json!({"args": []}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    let error = host
        .plugin_handle()
        .call(
            "dsh.tools",
            "1",
            "register",
            json!({"args": []}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    let error = host
        .plugin_handle()
        .call(
            "dsh.tools.root",
            "1",
            "setRoot",
            json!({"args": [{"$aiosRef": {
                "kind": "handle",
                "owner": first_provider.id,
                "ownerEpoch": first_provider.epoch,
                "token": "forged-web-native-root",
                "sync": true,
            }}]}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error.code(),
        "binding_retired" | "permission_denied"
    ));

    let initial = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-tool-root-initial",
            &read_prompt(&marker, FINAL_TEXT),
            &work,
            false,
        ),
    )
    .await?;
    assert_read_turn(&initial, FINAL_TEXT);
    assert_eq!(
        host.describe_provider().await?["calls"]["dsh.tools.root.setRoot"],
        1
    );

    // Genuine B stop/restart: A stays on the same PID/epoch, its fiber drops to
    // PENDING (0) while B is gone, then returns PENDING -> ACTIVE on new B epoch.
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(first_provider.pid));
    let pending_description = wait_fiber_state(&host, 0).await?;
    assert_eq!(mounts(&pending_description).len(), 1);
    assert!(
        pending_description["mounts"][0]["config"]
            .get("allow")
            .is_none()
    );

    let restarted = host.restart_provider().await?;
    split_guard.0.push(restarted.pid);
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert!(!process_alive(first_provider.pid));
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert_web_root_mounted(&wait_fiber_state(&host, 2).await?);
    assert_eq!(
        host.describe_provider().await?["calls"]["dsh.tools.root.setRoot"],
        1,
        "reactivated A root must setRoot once on the new B epoch"
    );
    assert!(
        host.describe_plugin().await?["mirror"]["calls"]["dsh.tools.root.setRoot"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    );

    let stale_error = stale_provider
        .call(
            "dsh.tools.root",
            "1",
            "setRoot",
            json!({"args": [{}]}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale_error.code(),
        "binding_retired" | "worker_stopped" | "permission_denied"
    ));
    assert!(
        run_agent(
            &stale_provider,
            run_payload(
                "web-stale-tool-root",
                "Stale epoch must not run.",
                &work,
                false
            ),
        )
        .await
        .is_err(),
        "stale provider handle must not drive a read after restart"
    );

    let restarted_session = "web-split-tool-root-restarted";
    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            restarted_session,
            &read_prompt(&marker, FINAL_TEXT),
            &work,
            false,
        ),
    )
    .await?;
    assert_read_turn(&after_restart, FINAL_TEXT);

    // Unmount A while B stays live: B's root selection is withdrawn, then
    // remounting A restores it and a fresh read succeeds without B restart.
    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(disposed["disposed"], json!([restarted_session]));
    host.unmount_plugin().await?;
    let a_unmounted = host.describe_plugin().await?;
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], 0);
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], 0);
    let b_unmounted = host.describe_provider().await?;
    assert!(
        b_unmounted["visibleTools"]["error"].is_string(),
        "unloading A root must withdraw B's root selection: {b_unmounted}"
    );
    assert!(process_alive(restarted.pid));

    host.mount_plugin().await?;
    assert_web_root_mounted(&wait_fiber_state(&host, 2).await?);
    assert!(
        host.describe_provider().await?["visibleTools"].is_array(),
        "remounted root must answer unscoped getAll without error"
    );
    assert_eq!(
        host.describe_provider().await?["calls"]["dsh.tools.root.setRoot"],
        2
    );
    let remounted = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-tool-root-remounted",
            &read_prompt(&marker, FINAL_TEXT),
            &work,
            false,
        ),
    )
    .await?;
    assert_read_turn(&remounted, FINAL_TEXT);
    assert_eq!(
        std::fs::read_to_string(&standard_preset)?,
        standard_source_before,
        "standard preset on disk must remain unchanged"
    );

    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        disposed["disposed"],
        json!(["web-split-tool-root-remounted"])
    );
    let restarted_id = restarted.id.clone();
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted_id).exists());
    split_guard.0.clear();
    Ok(())
}

fn assert_real_read_turn(result: &Value) {
    assert_read_turn(result, REAL_FINAL_TEXT);
}

/// Opt-in live API evidence: deepseek-flash, reasoning off, max 512, one prompt
/// across native/split/restarted, mock-llm absent, key supplied to B only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_and_split_tool_root() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker = work.join("real-read.txt");
    std::fs::write(&marker, format!("web real native root\n{MARKER}\n"))?;
    let prompt = read_prompt(&marker, REAL_FINAL_TEXT);
    let unused_requests = temp.path().join("unused-real-requests.jsonl");

    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_web_overlay(
        temp.path(),
        true,
        true,
        "web-real-tool-root-native.patch.yml",
    )?;
    assert!(!std::fs::read_to_string(&native_overlay)?.contains("mock-llm"));
    let mut native_spec = web_spec(
        &node,
        &dsh_root,
        &native_overlay,
        &native_home,
        &work,
        &marker,
        &unused_requests,
    );
    native_spec
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    let native_root = temp.path().join("native-interop");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let native = run_agent(
        &native_worker,
        run_payload("web-real-native-tool-root", &prompt, &work, true),
    )
    .await?;
    assert_real_read_turn(&native);
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(
        native_disposed["disposed"],
        json!(["web-real-native-tool-root"])
    );
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(native_id).exists());

    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = generate_web_overlay(
        temp.path(),
        false,
        true,
        "web-real-tool-root-split.patch.yml",
    )?;
    assert!(!std::fs::read_to_string(&split_overlay)?.contains("mock-llm"));
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &marker,
        &unused_requests,
    );
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let plugin_spec =
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root);
    assert_ne!(
        plugin_spec.env.get("DEEPSEEK_API_KEY"),
        provider.env.get("DEEPSEEK_API_KEY"),
        "A worker env must never receive the live API key"
    );

    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_spec,
        provider,
        SplitComponent::ToolRegistryNativeWeb,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut split_guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_web_root_mounted(&host.describe_plugin().await?);
    assert_eq!(
        host.describe_provider().await?["calls"]["dsh.tools.root.setRoot"],
        1
    );

    let first = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-tool-root", &prompt, &work, true),
    )
    .await?;
    assert_real_read_turn(&first);

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(first_provider.pid));
    wait_fiber_state(&host, 0).await?;

    let restarted = host.restart_provider().await?;
    split_guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert_web_root_mounted(&wait_fiber_state(&host, 2).await?);

    let second = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-tool-root-restarted", &prompt, &work, true),
    )
    .await?;
    assert_real_read_turn(&second);

    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        disposed["disposed"],
        json!(["web-real-split-tool-root-restarted"])
    );
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());

    let restarted_id = restarted.id.clone();
    host.stop_provider().await?;
    host.shutdown().await?;
    split_guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted_id).exists());
    Ok(())
}
