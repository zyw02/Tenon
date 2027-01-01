//! Real DSH 0.3.0-rc.4 / Node integration for the read-only M0.

mod common;

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use common::{SdkClient, TestResult, assistant_text, tool_events};
use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshFsService, DshHost, ProviderWorkerOptions, SplitComponent, default_dsh_root,
    mirror::MirrorDirection, plugin_worker_spec, provider_worker_spec,
};
use unified_adapter_interop::CallOptions;

const MARKER: &str = "AIOS_DSH_TOOL_FS_MARKER_7F3A9C";
const FINAL_TEXT: &str = "AIOS_DSH_SCRIPTED_MODEL_FINAL_91D2";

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

fn read_only_config() -> Value {
    json!({
        "read": true,
        "readImage": false,
        "write": false,
        "edit": false,
        "applyPatch": false,
    })
}

async fn start_read_only(
    root: &Path,
    plugin: unified_adapter_interop::WorkerSpec,
    provider: unified_adapter_interop::WorkerSpec,
) -> TestResult<DshHost> {
    DshHost::start_component_configured(
        root,
        plugin,
        provider,
        SplitComponent::ToolFs,
        read_only_config(),
    )
    .await
}

fn generate_native_overlay(directory: &Path) -> TestResult<PathBuf> {
    let model = manifest_path("tests/fixtures/mock-llm.mjs");
    let yaml = format!(
        "- id: tool-fs\n  config:\n    read: true\n    readImage: false\n    write: false\n    edit: false\n    applyPatch: false\n- id: tool-registry-native\n  config:\n    allow: [read, bash]\n- insert:\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          filePath: !!js process.env.AIOS_DSH_MOCK_READ_PATH ?? process.cwd()\n          offset: 1\n          limit: 2000\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT ?? 'Read tool completed.'\n",
        model.display()
    );
    let overlay = directory.join("sdk-minimal.native.patch.yml");
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

fn generate_overlay(directory: &Path) -> TestResult<PathBuf> {
    let source = manifest_path("tests/fixtures/sdk-minimal.patch.yml");
    let standin = manifest_path("node/standin-plugin.mjs");
    let model = manifest_path("tests/fixtures/mock-llm.mjs");
    let yaml = std::fs::read_to_string(&source)?
        .replace(
            "name: '../../node/standin-plugin.mjs'",
            &format!("name: '{}'", standin.display()),
        )
        .replace(
            "name: './mock-llm.mjs'",
            &format!("name: '{}'", model.display()),
        );
    let overlay = directory.join("sdk-minimal.generated.patch.yml");
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

fn generate_real_native_overlay(directory: &Path) -> TestResult<PathBuf> {
    let overlay = directory.join("sdk-minimal.real-native.patch.yml");
    std::fs::write(
        &overlay,
        "- id: tool-fs\n  config:\n    read: true\n    readImage: false\n    write: false\n    edit: false\n    applyPatch: false\n- id: tool-registry-native\n  config:\n    allow: [read]\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n",
    )?;
    Ok(overlay)
}

fn generate_real_split_overlay(directory: &Path) -> TestResult<PathBuf> {
    let standin = manifest_path("node/standin-plugin.mjs");
    let overlay = directory.join("sdk-minimal.real-split.patch.yml");
    std::fs::write(
        &overlay,
        format!(
            "- id: tool-fs\n  disabled: true\n- id: tool-registry-native\n  config:\n    allow: [read]\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n- insert:\n    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
            standin.display()
        ),
    )?;
    Ok(overlay)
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

fn mounts(description: &Value) -> &[Value] {
    description["mounts"].as_array().map_or(&[], Vec::as_slice)
}

async fn sdk_call(
    worker: &unified_adapter_interop::WorkerHandle,
    service: &str,
    method: &str,
    payload: Value,
) -> Result<Value, unified_adapter_interop::InteropError> {
    worker
        .call(service, "1", method, payload, CallOptions::default())
        .await
}

fn assert_second_request_contains_tool_result(requests: &[Value], start: usize) {
    assert!(requests.len() >= start + 2, "missing two model requests");
    let first = &requests[start];
    assert!(first.to_string().contains("Use the read tool"));
    assert!(
        first["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user")
    );
    assert!(
        !first["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool")
    );
    let second = &requests[start + 1];
    assert!(
        second["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool")
    );
    assert!(
        second.to_string().contains(MARKER),
        "second model request did not contain the file tool result: {second}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_read_failure_restart_and_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let worker_script = manifest_path("node/worker.mjs");
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        cli.exists(),
        "DSH 0.3.0-rc.4 is required: {}",
        cli.display()
    );
    assert!(worker_script.exists());
    let node_version = Command::new(&node).arg("--version").output()?;
    assert!(node_version.status.success());
    assert!(
        String::from_utf8(node_version.stdout)?
            .trim()
            .starts_with("v24.")
    );
    let dsh_package: Value = serde_json::from_slice(&std::fs::read(
        dsh_root.join("node_modules/@deepseek-ai/dsh/package.json"),
    )?)?;
    assert_eq!(dsh_package["version"], "0.3.0-rc.4");

    let temp = tempfile::tempdir()?;
    let interop_root = temp.path().join("interop");
    let dsh_home = temp.path().join("dsh-home");
    let work = temp.path().join("work");
    std::fs::create_dir(&dsh_home)?;
    std::fs::create_dir(&work)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, format!("first line\n{MARKER}\nlast line\n"))?;
    let requests_file = temp.path().join("model-requests.jsonl");
    let overlay = generate_overlay(temp.path())?;
    let stop_before_read = temp.path().join("stop-before-read.flag");
    let mut provider_spec = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &dsh_home,
        cwd: &work,
        read_path: &marker,
        requests_file: &requests_file,
        final_text: FINAL_TEXT,
    });
    provider_spec.env.insert(
        "AIOS_DSH_TEST_STOP_BEFORE_READ".into(),
        stop_before_read.display().to_string(),
    );

    let host = match start_read_only(
        &interop_root,
        plugin_worker_spec(&node, &worker_script, &work, &dsh_root),
        provider_spec,
    )
    .await
    {
        Ok(host) => host,
        Err(error) => {
            let retained = temp.keep();
            return Err(format!(
                "DSH host startup failed: {error}; retained fixture at {}",
                retained.display()
            )
            .into());
        }
    };

    let plugin = host.plugin_worker();
    let provider = host.provider_worker().await;
    assert!(plugin.healthy && provider.healthy);
    assert_ne!(plugin.id, provider.id);
    assert_ne!(plugin.pid, provider.pid);
    assert_eq!(plugin.epoch, 1);
    assert_eq!(provider.epoch, 1);
    assert!(process_alive(plugin.pid));
    assert!(process_alive(provider.pid));

    let description = host.describe_plugin().await?;
    assert_eq!(description["pid"], plugin.pid);
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(mounts(&description)[0]["instance"], "tool-fs");
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-fs"
    );
    assert_eq!(mounts(&description)[0]["fiberState"], 2);
    assert_eq!(
        mounts(&description)[0]["config"],
        json!({
            "read": true,
            "readImage": false,
            "write": false,
            "edit": false,
            "applyPatch": false,
        })
    );
    let mut services: Vec<_> = mounts(&description)[0]["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    services.sort_unstable();
    assert_eq!(
        services,
        [
            "dsh.attachments",
            "dsh.fs",
            "dsh.fs.bytes",
            "dsh.fs.events",
            "dsh.fs.mutations",
            "dsh.fs.stream",
            "dsh.llm",
            "dsh.systemPrompt",
            "dsh.tools",
            "dsh.workingDirectory"
        ]
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    let initialized = sdk.initialize(&work).await?;
    assert_eq!(
        initialized["serverInfo"]["name"],
        "deepseek-harness-sdk-runtime"
    );
    let notifications = sdk
        .run_turn(
            "initial-read",
            "Read the marker file, then report completion.",
        )
        .await?;
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let requests: Vec<Value> = std::fs::read_to_string(&requests_file)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(requests.len(), 2);
    assert_second_request_contains_tool_result(&requests, 0);

    // Resolve asynchronously, then exercise the native synchronous processPath
    // method through A's dedicated sync channel.
    let plugin_handle = host.plugin_handle();
    let target = sdk_call(
        &plugin_handle,
        "dsh.fs",
        "resolve",
        json!({ "args": [marker.display().to_string(), {}] }),
    )
    .await?;
    let process_path = sdk_call(
        &plugin_handle,
        "dsh.fs",
        "processPath",
        json!({ "args": [target] }),
    )
    .await?;
    assert_eq!(
        process_path,
        json!(marker.canonicalize()?.display().to_string())
    );

    // Undeclared methods and read-only dsh.fs mutations are outside its contracts.
    let error = sdk_call(
        &plugin_handle,
        "dsh.fs",
        "writeText",
        json!({ "args": [target, "denied"] }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    let error = sdk_call(
        &plugin_handle,
        "remote.call",
        "call",
        json!({ "service": "dsh.fs", "method": "readText", "args": [] }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "permission_denied");

    let before_ensure = host.describe_provider().await?["calls"]["dsh.workingDirectory.ensure"]
        .as_u64()
        .unwrap_or(0);
    let forged_agent = json!({
        "$aiosRef": {
            "kind": "handle",
            "owner": provider.id,
            "ownerEpoch": provider.epoch,
            "token": "forged-agent-identity",
            "sync": false,
        }
    });
    let error = sdk_call(
        &plugin_handle,
        "dsh.workingDirectory",
        "ensure",
        json!({ "args": [forged_agent, null] }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    let after_ensure = host.describe_provider().await?["calls"]["dsh.workingDirectory.ensure"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(after_ensure, before_ensure);

    let stale_disposer = sdk_call(
        &plugin_handle,
        "dsh.systemPrompt",
        "section",
        json!({ "args": [{ "name": "m0-stale-disposer", "order": 1, "text": "stale" }] }),
    )
    .await?;
    assert!(stale_disposer["$aiosRef"].is_object());

    // Hold an actual fs.readText in flight. The fixture removes the flag just
    // before SIGSTOP, proving the request reached B's native service handler.
    let failing_turn = tokio::spawn(async move {
        sdk.run_turn("stopped-read", "This request must not complete.")
            .await
    });
    std::fs::write(&stop_before_read, "stop")?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while stop_before_read.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "B did not enter the held fs.readText call")?;
    host.stop_provider().await?;
    let failure = failing_turn.await?;
    assert!(
        failure.is_err(),
        "in-flight SDK turn unexpectedly succeeded"
    );
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert!(process_alive(plugin.pid));
    assert!(!host.provider_worker().await.healthy);
    assert!(!process_alive(provider.pid));
    let stopped = host.describe_plugin().await?;
    assert_eq!(mounts(&stopped).len(), 1);
    assert_eq!(stopped["mounts"][0]["fiberState"], 0);
    assert!(
        !interop_root
            .join(&provider.id)
            .join("control.sock")
            .exists()
    );
    assert!(!interop_root.join(&provider.id).join("sync.sock").exists());

    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.id, provider.id);
    assert_eq!(restarted.epoch, provider.epoch + 1);
    assert_ne!(restarted.pid, provider.pid);
    assert!(restarted.healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    let description = host.describe_plugin().await?;
    assert_eq!(description["pid"], plugin.pid);
    assert_eq!(mounts(&description).len(), 1);
    let error = sdk_call(
        &plugin_handle,
        "interop.reference",
        "invoke",
        json!({
            "reference": stale_disposer["$aiosRef"],
            "method": null,
            "args": [],
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "binding_retired");

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("after-restart", "Read the marker again in the new epoch.")
        .await?;
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let requests: Vec<Value> = std::fs::read_to_string(&requests_file)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(requests.len(), 5);
    assert_second_request_contains_tool_result(&requests, 3);
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(restarted.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "B did not exit after the native SDK shutdown")?;

    let plugin_directory = interop_root.join(&plugin.id);
    let provider_directory = interop_root.join(&provider.id);
    assert_eq!(mounts(&host.describe_plugin().await?).len(), 1);
    host.stop_provider().await?;
    let stopped = host.describe_plugin().await?;
    assert_eq!(mounts(&stopped).len(), 1);
    assert_eq!(stopped["mounts"][0]["fiberState"], 0);
    assert!(!host.provider_worker().await.healthy);
    assert!(!process_alive(restarted.pid));
    assert!(host.plugin_worker().healthy);
    host.shutdown().await?;

    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!plugin_directory.join("control.sock").exists());
    assert!(!plugin_directory.join("sync.sock").exists());
    assert!(!provider_directory.join("control.sock").exists());
    assert!(!provider_directory.join("sync.sock").exists());
    assert!(!plugin_directory.exists());
    assert!(!provider_directory.exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disposal_failure_remains_observable_and_does_not_fake_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let worker_script = manifest_path("node/worker.mjs");
    let temp = tempfile::tempdir()?;
    let interop_root = temp.path().join("interop");
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&work)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, MARKER)?;
    let requests = temp.path().join("requests.jsonl");
    let overlay = generate_overlay(temp.path())?;
    let dispose_error = temp.path().join("dispose-error.flag");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &marker,
        requests_file: &requests,
        final_text: FINAL_TEXT,
    });
    provider.env.insert(
        "AIOS_DSH_TEST_DISPOSE_ERROR".into(),
        dispose_error.display().to_string(),
    );
    let host = start_read_only(
        &interop_root,
        plugin_worker_spec(&node, &worker_script, &work, &dsh_root),
        provider,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;

    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        1
    );
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 1);
    std::fs::write(&dispose_error, "fail")?;
    assert!(host.unmount_plugin().await.is_err());
    let description = host.describe_plugin().await?;
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(mounts(&description)[0]["cleanup"], "failed");
    assert_eq!(description["mirror"]["callerRegistrations"], 1);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 1);
    assert!(
        mounts(&description)[0]["disposeError"]
            .as_str()
            .unwrap()
            .contains("injected disposer failure")
    );

    // The same registration remains retryable after a fail-once error. A
    // disposed fiber alone is not proof that B's native registration was gone.
    host.unmount_plugin()
        .await
        .map_err(|error| format!("second unmount failed: {error}"))?;
    let description = host.describe_plugin().await?;
    assert!(mounts(&description).is_empty());
    assert_eq!(description["mirror"]["callerRegistrations"], 0);
    assert_eq!(description["mirror"]["callerRegistrationOwners"], 0);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);

    // Shutdown may legitimately report the same cleanup failure. It must still
    // reap both workers and never reinterpret the failed disposal as success.
    let _ = host
        .shutdown()
        .await
        .map_err(|error| format!("shutdown after retry failed: {error}"));
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_close_failure_is_retryable() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let worker_script = manifest_path("node/worker.mjs");
    let temp = tempfile::tempdir()?;
    let interop_root = temp.path().join("interop");
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&work)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, MARKER)?;
    let requests = temp.path().join("requests.jsonl");
    let overlay = generate_overlay(temp.path())?;
    let dispose_error = temp.path().join("dispose-error.flag");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &marker,
        requests_file: &requests,
        final_text: FINAL_TEXT,
    });
    provider.env.insert(
        "AIOS_DSH_TEST_DISPOSE_ERROR".into(),
        dispose_error.display().to_string(),
    );
    let host = start_read_only(
        &interop_root,
        plugin_worker_spec(&node, &worker_script, &work, &dsh_root),
        provider,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let plugin_handle = host.plugin_handle();

    std::fs::write(&dispose_error, "fail")?;
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 1);
    let error = plugin_handle
        .call(
            "adapter.dsh.mirror",
            "1",
            "close",
            json!({}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(
        error.code() == "outcome_unknown"
            || format!("{error:?}").contains("injected disposer failure"),
        "{error:?}"
    );
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 1);

    let second = plugin_handle
        .call(
            "adapter.dsh.mirror",
            "1",
            "close",
            json!({}),
            CallOptions::default(),
        )
        .await;
    if let Err(error) = second {
        assert_eq!(error.code(), "outcome_unknown", "{error:?}");
    }
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);

    // Mirror close disposed registrations but never ran host component
    // unmount, and A's endpoint is now unhealthy while its process is alive.
    // Shutdown must report unverified remote disposal while reaping both.
    assert!(host.shutdown().await.is_err());
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    Ok(())
}

fn sigkill(pid: u32) -> TestResult<()> {
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()?
            .success(),
        "SIGKILL {pid} failed"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spontaneous_provider_sigkill_withdraws_mirror_and_recovers_pending_fiber() -> TestResult<()>
{
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, format!("{MARKER}\n"))?;
    let interop_root = temp.path().join("interop");
    let overlay = generate_overlay(temp.path())?;
    let provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &marker,
        requests_file: &temp.path().join("requests.jsonl"),
        final_text: FINAL_TEXT,
    });
    let host = DshHost::start(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mirror = host.service_mirror();
    assert!(
        host.kernel()
            .service::<DshFsService>(&mirror.scope(MirrorDirection::ToA))
            .is_some(),
        "mirror proxy target must be mounted before crash"
    );

    {
        let (stdin, stdout) = host.take_provider_stdio().await?;
        let mut sdk = SdkClient::new(stdin, stdout);
        sdk.initialize(&work).await?;
        let notifications = sdk
            .run_turn("read-before-crash", "Read the marker file once.")
            .await?;
        assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    }

    sigkill(first_provider.pid)?;
    // Transport EOF can trigger withdrawal before the OS reports that the child has exited.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let described = mirror.describe().await;
            let native_b_empty = described["nativeB"]["services"]
                .as_array()
                .is_some_and(Vec::is_empty);
            let mirrored_a_empty = described["mirroredA"]["services"]
                .as_array()
                .is_some_and(Vec::is_empty);
            let no_to_a_selected = described["selected"].as_array().is_some_and(|selected| {
                selected
                    .iter()
                    .all(|id| !id.as_str().unwrap_or_default().contains(".to-a."))
            });
            let to_a_fs_absent = host
                .kernel()
                .service::<DshFsService>(&mirror.scope(MirrorDirection::ToA))
                .is_none();
            if !host.provider_mounted().await
                && native_b_empty
                && mirrored_a_empty
                && no_to_a_selected
                && to_a_fs_absent
                && host.provider_handle().await.process_exited().await?
            {
                return TestResult::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| "timed out waiting for mirror withdrawal and provider exit")??;

    assert!(!host.provider_worker().await.healthy);
    assert!(!process_alive(first_provider.pid));
    let a_after_crash = host.plugin_worker();
    assert!(a_after_crash.healthy);
    assert_eq!(a_after_crash.pid, plugin.pid);
    assert_eq!(a_after_crash.epoch, plugin.epoch);
    assert_eq!(a_after_crash.id, plugin.id);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let description = host.describe_plugin().await?;
            if description["mounts"][0]["fiberState"] == 0 {
                return Ok::<(), Box<dyn std::error::Error + Send + Sync>>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| "A native fiber did not return to PENDING after B SIGKILL")??;

    assert!(!host.provider_mounted().await);

    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert!(restarted.healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("read-after-crash-restart", "Read the marker file again.")
        .await?;
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let results = tool_events(&notifications, "tool/result");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert!(
        results[0]["data"]["message"].to_string().contains(MARKER),
        "recovered B did not execute a real read: {}",
        results[0]
    );

    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(restarted.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "restarted B did not exit after SDK shutdown")?;
    host.unmount_plugin().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spontaneous_sigkill_retries_failed_withdrawal_and_fences_late_epoch() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, format!("{MARKER}\n"))?;
    let overlay = generate_overlay(temp.path())?;
    let provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &marker,
        requests_file: &temp.path().join("requests.jsonl"),
        final_text: FINAL_TEXT,
    });
    let interop_root = temp.path().join("interop");
    let host = DshHost::start(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mirror = host.service_mirror();
    let to_a_scope = mirror.scope(MirrorDirection::ToA);

    // Force the crash callback's mirror withdrawal to fail persistently until
    // the test removes the fault.
    mirror.set_withdrawal_fault_for_test(true);
    sigkill(first_provider.pid)?;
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
    .map_err(|_| "timed out waiting for mirror withdrawal failure and provider exit")??;
    assert_eq!(host.provider_worker().await.epoch, first_provider.epoch);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    // Failed withdrawal left A's proxy still selected (not withdrawn).
    assert!(host.kernel().service::<DshFsService>(&to_a_scope).is_some());

    // Restart must retry withdrawal and fail without advancing B's epoch.
    let blocked = host
        .restart_provider()
        .await
        .expect_err("restart must not proceed over a failed withdrawal");
    assert!(
        blocked
            .to_string()
            .contains("injected mirror withdrawal failure"),
        "{blocked}"
    );
    assert!(!host.provider_mounted().await);
    assert_eq!(host.provider_worker().await.epoch, first_provider.epoch);
    assert_eq!(host.plugin_worker().pid, plugin.pid);

    // Remove the fault: retry inside restart now succeeds and advances epoch.
    mirror.set_withdrawal_fault_for_test(false);
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(host.kernel().service::<DshFsService>(&to_a_scope).is_some());

    // A late duplicate notice for epoch 1 must not clear epoch-2 state.
    host.deliver_revocation_for_test(&first_provider.id, first_provider.epoch);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(host.provider_mounted().await);
    assert_eq!(host.provider_worker().await.epoch, restarted.epoch);
    assert!(host.provider_worker().await.healthy);
    assert!(host.kernel().service::<DshFsService>(&to_a_scope).is_some());
    let native_b = mirror.describe().await;
    assert!(
        !native_b["nativeB"]["services"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "late old-epoch notice must not clear nativeB: {native_b}"
    );

    // Real tool recovery still works on epoch 2 after the duplicate notice.
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn(
            "after-late-duplicate",
            "Read the marker after duplicate notice.",
        )
        .await?;
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let results = tool_events(&notifications, "tool/result");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert!(results[0]["data"]["message"].to_string().contains(MARKER));

    drop(sdk);
    host.unmount_plugin().await?;
    host.shutdown().await?;
    assert!(!process_alive(restarted.pid));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_reports_disposal_failure_and_dead_plugin_instead_of_fake_success()
-> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;

    // Disposal failure on A's unmount must be surfaced while still reaping A/B.
    {
        let work = temp.path().join("work-dispose");
        let home = temp.path().join("home-dispose");
        std::fs::create_dir(&work)?;
        std::fs::create_dir(&home)?;
        let marker = work.join("marker.txt");
        std::fs::write(&marker, MARKER)?;
        let overlay = generate_overlay(temp.path())?;
        let dispose_error = temp.path().join("shutdown-dispose-error.flag");
        let mut provider = provider_worker_spec(ProviderWorkerOptions {
            node: &node,
            dsh_root: &dsh_root,
            overlay: &overlay,
            dsh_home: &home,
            cwd: &work,
            read_path: &marker,
            requests_file: &temp.path().join("requests-dispose.jsonl"),
            final_text: FINAL_TEXT,
        });
        provider.env.insert(
            "AIOS_DSH_TEST_DISPOSE_ERROR".into(),
            dispose_error.display().to_string(),
        );
        let interop_root = temp.path().join("interop-dispose");
        let host = DshHost::start(
            &interop_root,
            plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
            provider,
        )
        .await?;
        let a_pid = host.plugin_worker().pid;
        let b_pid = host.provider_worker().await.pid;
        std::fs::write(&dispose_error, "fail")?;
        let error = host
            .shutdown()
            .await
            .expect_err("shutdown must not suppress an unmount disposal failure");
        assert!(!error.to_string().is_empty(), "{error}");
        assert!(!process_alive(a_pid));
        assert!(!process_alive(b_pid));
    }

    // A dead A cannot claim remote unmount success, yet B is still cleaned up.
    {
        let work = temp.path().join("work-dead-a");
        let home = temp.path().join("home-dead-a");
        std::fs::create_dir(&work)?;
        std::fs::create_dir(&home)?;
        let marker = work.join("marker.txt");
        std::fs::write(&marker, MARKER)?;
        let overlay = generate_overlay(temp.path())?;
        let provider = provider_worker_spec(ProviderWorkerOptions {
            node: &node,
            dsh_root: &dsh_root,
            overlay: &overlay,
            dsh_home: &home,
            cwd: &work,
            read_path: &marker,
            requests_file: &temp.path().join("requests-dead-a.jsonl"),
            final_text: FINAL_TEXT,
        });
        let interop_root = temp.path().join("interop-dead-a");
        let host = DshHost::start(
            &interop_root,
            plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
            provider,
        )
        .await?;
        let a = host.plugin_worker();
        let b = host.provider_worker().await;
        sigkill(a.pid)?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while host.plugin_worker().healthy {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| "A revocation was not observed after SIGKILL")?;
        let error = host
            .shutdown()
            .await
            .expect_err("shutdown with already-dead A must fail");
        assert!(
            error.to_string().contains("plugin worker is not healthy"),
            "{error}"
        );
        assert!(!process_alive(b.pid));
        assert!(!interop_root.join(&b.id).exists());
    }
    Ok(())
}

fn assert_real_read_turn(notifications: &[Value], marker: &str) {
    let calls = tool_events(notifications, "tool/call");
    assert_eq!(
        calls.len(),
        1,
        "expected exactly one real read call: {calls:?}"
    );
    assert_eq!(calls[0]["data"]["name"], "read");
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 1, "expected exactly one real read result");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert!(
        results[0]["data"]["message"].to_string().contains(marker),
        "the real tool result did not contain the file marker: {}",
        results[0]
    );
    assert!(
        assistant_text(notifications).contains("AIOS_REAL_READ_DONE"),
        "the real model did not finish after the read result"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_sdk_minimal_baseline_uses_the_same_read_contract() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&work)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, format!("first line\n{MARKER}\nlast line\n"))?;
    let requests_file = temp.path().join("requests.jsonl");
    let overlay = generate_native_overlay(temp.path())?;

    let mut child = tokio::process::Command::new(node)
        .arg(cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&overlay)
        .current_dir(&work)
        .env("DSH_HOME", &home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("AIOS_DSH_MOCK_READ_PATH", &marker)
        .env("AIOS_DSH_MOCK_FINAL_TEXT", FINAL_TEXT)
        .env("AIOS_DSH_MOCK_REQUESTS_FILE", &requests_file)
        .env("DEEPSEEK_API_KEY", "unified-adapter-m0-not-a-credential")
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH M0 fixture")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("native-baseline", "Read the marker file natively.")
        .await?;
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let requests: Vec<Value> = std::fs::read_to_string(&requests_file)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(requests.len(), 2);
    assert_second_request_contains_tool_result(&requests, 0);
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    assert!(child.wait().await?.success());
    Ok(())
}

/// Opt-in live API evidence. This is ignored in ordinary offline test runs and
/// requires DEEPSEEK_API_KEY in the test process environment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_native_and_split_read() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker_text = "AIOS_DSH_REAL_READ_MARKER_64B28C";
    let marker = work.join("real-read.txt");
    std::fs::write(&marker, format!("real DeepSeek read\n{marker_text}\n"))?;
    let prompt = format!(
        "Use the read tool exactly once to read {}. Do not use bash or answer from memory. After receiving the tool result, reply exactly AIOS_REAL_READ_DONE.",
        marker.display()
    );

    // Native baseline: the same official profile, tool configuration, model,
    // prompt, and output limit as the split run below.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_real_native_overlay(temp.path())?;
    let mut native = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay)
        .current_dir(&work)
        .env("DSH_HOME", &native_home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DEEPSEEK_API_KEY", &api_key)
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH M0 fixture")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let native_pid = native.id().unwrap();
    let mut sdk = SdkClient::new(native.stdin.take().unwrap(), native.stdout.take().unwrap());
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-native-read", &prompt).await?;
    assert_real_read_turn(&notifications, marker_text);
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    assert!(native.wait().await?.success());
    assert!(!process_alive(native_pid));

    // Split run: only tool-fs and its thin proxies live in A. The official
    // model provider and every other native component remain in B.
    let interop_root = temp.path().join("interop");
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = generate_real_split_overlay(temp.path())?;
    let unused_requests = temp.path().join("unused-real-requests.jsonl");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &split_overlay,
        dsh_home: &split_home,
        cwd: &work,
        read_path: &marker,
        requests_file: &unused_requests,
        final_text: "unused-real-model-fixture",
    });
    provider
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    let host = start_read_only(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-fs"
    );
    assert_eq!(mounts(&description)[0]["fiberState"], 2);

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-split-read", &prompt).await?;
    assert_real_read_turn(&notifications, marker_text);
    assert!(
        host.describe_provider().await?["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    drop(sdk);
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert!(!process_alive(provider_snapshot.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-split-read-restarted", &prompt).await?;
    assert_real_read_turn(&notifications, marker_text);
    assert!(
        host.describe_provider().await?["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(restarted.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "real split B did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}
