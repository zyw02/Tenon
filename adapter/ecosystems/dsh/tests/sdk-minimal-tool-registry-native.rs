//! Single-component split of the original native tool root registry.

#[allow(dead_code)]
#[path = "common/mod.rs"]
mod common;

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use common::{SdkClient, TestResult, assistant_text, tool_events};
use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshHost, ProviderWorkerOptions, SplitComponent, default_dsh_root, plugin_worker_spec,
    provider_worker_spec,
};
use unified_adapter_interop::CallOptions;

const MARKER: &str = "AIOS_DSH_TOOL_ROOT_MARKER_39AF";
const FINAL_TEXT: &str = "AIOS_REAL_READ_DONE";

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

fn mounts(description: &Value) -> &[Value] {
    description["mounts"].as_array().map_or(&[], Vec::as_slice)
}

fn native_read_config() -> &'static str {
    "- id: tool-fs\n  config:\n    read: true\n    readImage: false\n    write: false\n    edit: false\n    applyPatch: false\n- id: tool-registry-native\n  config:\n    allow: [read, bash]\n"
}

fn mock_insert(model: &Path) -> String {
    format!(
        "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          filePath: !!js process.env.AIOS_DSH_MOCK_READ_PATH ?? process.cwd()\n          offset: 1\n          limit: 2000\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT ?? 'Read tool completed.'\n",
        model.display()
    )
}

fn generate_split_overlay(directory: &Path, scripted: bool) -> TestResult<PathBuf> {
    let standin = manifest_path("node/standin-plugin.mjs");
    let overlay = directory.join(if scripted {
        "sdk-minimal.tool-root-split.scripted.patch.yml"
    } else {
        "sdk-minimal.tool-root-split.real.patch.yml"
    });
    let mock = scripted.then(|| mock_insert(&manifest_path("tests/fixtures/mock-llm.mjs")));
    std::fs::write(
        &overlay,
        format!(
            "{}- id: tool-registry-native\n  disabled: true\n- insert:\n    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n{}",
            native_read_config(),
            standin.display(),
            mock.unwrap_or_default(),
        ),
    )?;
    Ok(overlay)
}

fn generate_native_overlay(directory: &Path) -> TestResult<PathBuf> {
    let overlay = directory.join("sdk-minimal.tool-root-native.real.patch.yml");
    std::fs::write(&overlay, native_read_config())?;
    Ok(overlay)
}

fn read_prompt(path: &Path) -> String {
    format!(
        "Use the read tool exactly once to read {}. Do not use bash or answer from memory. After receiving the tool result, reply exactly {FINAL_TEXT}.",
        path.display()
    )
}

fn assert_read_turn(notifications: &[Value]) {
    let calls = tool_events(notifications, "tool/call");
    assert_eq!(calls.len(), 1, "expected one read call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "read");
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 1, "expected one read result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert!(results[0]["data"]["message"].to_string().contains(MARKER));
    assert!(assistant_text(notifications).contains(FINAL_TEXT));
}

fn assert_root_mounted(_host: &DshHost, description: &Value, provider: &Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    assert_eq!(
        mounts(description)[0]["module"],
        "@deepseek-ai/dsh-tool-registry-native"
    );
    assert_eq!(
        mounts(description)[0]["services"],
        json!(["dsh.tools.root"])
    );
    assert_eq!(mounts(description)[0]["config"]["allow"], json!(["read"]));
    assert_eq!(mounts(description)[0]["fiberState"], 2);
    assert_eq!(provider["calls"]["dsh.tools.root.setRoot"], 1);
    assert_eq!(provider["visibleTools"], json!(["read"]));
}

async fn shutdown_split(host: DshHost, mut sdk: SdkClient, root: &Path) -> TestResult<()> {
    let plugin = host.plugin_worker();
    let provider = host.provider_worker().await;
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(provider.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "tool root split B did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider.pid));
    assert!(!root.join(&plugin.id).exists());
    assert!(!root.join(&provider.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_tool_root_read_restart_withdrawal_and_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, format!("native root split\n{MARKER}\n"))?;
    let requests = temp.path().join("requests.jsonl");
    let overlay = generate_split_overlay(temp.path(), true)?;
    let provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &marker,
        requests_file: &requests,
        final_text: FINAL_TEXT,
    });
    let host = DshHost::start_component(
        &interop,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolRegistryNative,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let stale_provider = host.provider_handle().await;
    let description = host.describe_plugin().await?;
    let provider_description = host.describe_provider().await?;
    assert_root_mounted(&host, &description, &provider_description);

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
                "token": "forged-native-root",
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

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("tool-root-initial", "Read the marker file.")
        .await?;
    assert_read_turn(&notifications);

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert!(!process_alive(first_provider.pid));
    let stopped = host.describe_plugin().await?;
    assert_eq!(mounts(&stopped).len(), 1);
    assert_eq!(stopped["mounts"][0]["fiberState"], 0);
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    let error = stale_provider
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
        error.code(),
        "binding_retired" | "worker_stopped" | "permission_denied"
    ));
    let description = host.describe_plugin().await?;
    let provider_description = host.describe_provider().await?;
    assert_root_mounted(&host, &description, &provider_description);

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("tool-root-restarted", "Read the marker after B restarts.")
        .await?;
    assert_read_turn(&notifications);
    assert_eq!(
        host.describe_provider().await?["references"]["localSignals"],
        0
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["references"]["remoteSignals"],
        0
    );

    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert!(host.describe_provider().await?["visibleTools"]["error"].is_string());
    host.stop_provider().await?;
    let remounted = host.restart_provider().await?;
    assert_eq!(remounted.epoch, restarted.epoch + 1);
    let description = host.describe_plugin().await?;
    let provider_description = host.describe_provider().await?;
    assert_root_mounted(&host, &description, &provider_description);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let sdk = SdkClient::new(stdin, stdout);
    shutdown_split(host, sdk, &interop).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_native_and_split_tool_root_read() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker = work.join("real-read.txt");
    std::fs::write(&marker, format!("real native root split\n{MARKER}\n"))?;
    let prompt = read_prompt(&marker);

    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_native_overlay(temp.path())?;
    let mut native = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay)
        .current_dir(&work)
        .env("DSH_HOME", &native_home)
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
    let notifications = sdk.run_turn("real-native-tool-root", &prompt).await?;
    assert_read_turn(&notifications);
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    assert!(native.wait().await?.success());
    assert!(!process_alive(native_pid));

    let home = temp.path().join("split-home");
    let interop = temp.path().join("interop");
    std::fs::create_dir(&home)?;
    let overlay = generate_split_overlay(temp.path(), false)?;
    let requests = temp.path().join("unused-real-requests.jsonl");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &marker,
        requests_file: &requests,
        final_text: "unused-real-model-fixture",
    });
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let host = DshHost::start_component(
        &interop,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolRegistryNative,
    )
    .await?;
    let first_provider = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    let provider_description = host.describe_provider().await?;
    assert_root_mounted(&host, &description, &provider_description);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-split-tool-root", &prompt).await?;
    assert_read_turn(&notifications);

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    let description = host.describe_plugin().await?;
    let provider_description = host.describe_provider().await?;
    assert_root_mounted(&host, &description, &provider_description);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk
        .run_turn("real-split-tool-root-restarted", &prompt)
        .await?;
    assert_read_turn(&notifications);
    shutdown_split(host, sdk, &interop).await
}
