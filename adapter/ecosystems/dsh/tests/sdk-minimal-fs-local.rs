//! Reverse single-component split: native B tool-fs over remote A fs-local.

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

const MARKER: &str = "AIOS_DSH_FS_LOCAL_REVERSE_MARKER_71C4";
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
    let standin = manifest_path("node/fs-provider-standin-plugin.mjs");
    let overlay = directory.join(if scripted {
        "sdk-minimal.fs-local-split.scripted.patch.yml"
    } else {
        "sdk-minimal.fs-local-split.real.patch.yml"
    });
    let mock = scripted.then(|| mock_insert(&manifest_path("tests/fixtures/mock-llm.mjs")));
    std::fs::write(
        &overlay,
        format!(
            "- id: filesystem\n  disabled: true\n{}- insert:\n    - id: fs-provider-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n{}",
            native_read_config(),
            standin.display(),
            mock.unwrap_or_default(),
        ),
    )?;
    Ok(overlay)
}

fn generate_native_overlay(directory: &Path) -> TestResult<PathBuf> {
    let overlay = directory.join("sdk-minimal.fs-local-native.real.patch.yml");
    std::fs::write(&overlay, native_read_config())?;
    Ok(overlay)
}

fn assert_read_turn(notifications: &[Value], final_text: &str) {
    let calls = tool_events(notifications, "tool/call");
    assert_eq!(calls.len(), 1, "expected one read call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "read");
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 1, "expected one read result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert!(
        results[0]["data"]["message"].to_string().contains(MARKER),
        "read result did not come from the marker file: {}",
        results[0]
    );
    assert!(assistant_text(notifications).contains(final_text));
}

fn read_prompt(path: &Path) -> String {
    format!(
        "Use the read tool exactly once to read {}. Do not use bash or answer from memory. After receiving the tool result, reply exactly {FINAL_TEXT}.",
        path.display()
    )
}

async fn shutdown_split(host: DshHost, mut sdk: SdkClient, root: &Path) -> TestResult<()> {
    let plugin = host.plugin_worker();
    let provider = host.provider_worker().await;
    sdk.request("shutdown", json!({}))
        .await
        .map_err(|error| format!("native SDK shutdown failed: {error}"))?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(provider.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "reverse split B did not exit after SDK shutdown")?;
    host.stop_provider()
        .await
        .map_err(|error| format!("stop provider during split shutdown failed: {error}"))?;
    let stopped = host.describe_plugin().await?;
    assert_eq!(stopped["mounts"].as_array().unwrap().len(), 1);
    assert_eq!(stopped["mounts"][0]["fiberState"], 2);
    host.shutdown()
        .await
        .map_err(|error| format!("final split host shutdown failed: {error}"))?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider.pid));
    assert!(!root.join(&plugin.id).exists());
    assert!(!root.join(&provider.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_fs_local_read_failure_restart_and_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, format!("reverse fs-local\n{MARKER}\n"))?;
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
        SplitComponent::FsLocal,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let stale_provider = host.provider_handle().await;
    let description = host.describe_plugin().await?;
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-fs-local"
    );
    assert_eq!(mounts(&description)[0]["fiberState"], 2);
    assert_eq!(mounts(&description)[0]["services"], json!([]));
    assert_eq!(mounts(&description)[0]["exports"][0]["service"], "dsh.fs");
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(
        description["mirror"]["nativeServices"][0]["service"],
        "dsh.fs"
    );
    let provider_description = host.describe_provider().await?;
    assert_eq!(
        provider_description["mirroredServices"][0]["service"],
        "dsh.fs"
    );
    assert!(
        provider_description["nativeServices"]
            .as_array()
            .unwrap()
            .iter()
            .all(|service| service["service"] != "dsh.fs")
    );

    let error = host
        .plugin_handle()
        .call(
            "dsh.fs",
            "1",
            "readText",
            json!({"args": [{}, null]}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "permission_denied", "{error:?}");
    let target = stale_provider
        .call(
            "dsh.fs",
            "1",
            "resolve",
            json!({"args": [marker.display().to_string(), {}]}),
            CallOptions::default(),
        )
        .await?;
    let process_path = stale_provider
        .call(
            "dsh.fs",
            "1",
            "processPath",
            json!({"args": [target]}),
            CallOptions::default(),
        )
        .await?;
    assert_eq!(
        process_path,
        json!(marker.canonicalize()?.display().to_string())
    );
    let error = stale_provider
        .call(
            "dsh.fs",
            "1",
            "writeText",
            json!({"args": []}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    let error = stale_provider
        .call(
            "dsh.fs.mutations",
            "1",
            "writeText",
            json!({"args": []}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    for method in ["streamText", "next", "close"] {
        let error = stale_provider
            .call(
                "dsh.fs.stream",
                "1",
                method,
                json!({"args": ["unknown-stream"]}),
                CallOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "permission_denied");
    }
    let error = stale_provider
        .call(
            "remote.call",
            "1",
            "call",
            json!({"service": "dsh.fs", "method": "readText", "args": []}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "permission_denied");

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("reverse-fs-local-initial", "Read the marker file.")
        .await?;
    assert_read_turn(&notifications, FINAL_TEXT);
    assert!(
        host.describe_provider().await?["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    let description = host.describe_plugin().await?;
    assert!(
        description["mirror"]["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert!(!process_alive(first_provider.pid));
    assert!(
        stale_provider
            .call(
                "dsh.fs",
                "1",
                "readText",
                json!({"args": [{}, null]}),
                CallOptions::default(),
            )
            .await
            .is_err()
    );
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    let error = stale_provider
        .call(
            "dsh.fs",
            "1",
            "readText",
            json!({"args": [{}, null]}),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error.code(),
        "binding_retired" | "worker_stopped" | "permission_denied"
    ));

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn(
            "reverse-fs-local-restarted",
            "Read the marker after B restarts.",
        )
        .await?;
    assert_read_turn(&notifications, FINAL_TEXT);
    let description = host.describe_plugin().await?;
    assert_eq!(description["mirror"]["references"]["remoteSignals"], 0);
    assert_eq!(description["mirror"]["references"]["remoteReferences"], 0);
    assert_eq!(
        host.describe_provider().await?["references"]["localSignals"],
        0
    );
    shutdown_split(host, sdk, &interop).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_native_and_reverse_split_fs_local_read() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker = work.join("real-read.txt");
    std::fs::write(&marker, format!("real reverse fs-local\n{MARKER}\n"))?;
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
    let notifications = sdk.run_turn("real-native-fs-local", &prompt).await?;
    assert_read_turn(&notifications, FINAL_TEXT);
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
        SplitComponent::FsLocal,
    )
    .await?;
    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-fs-local"
    );
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-reverse-split-fs-local", &prompt).await?;
    assert_read_turn(&notifications, FINAL_TEXT);
    assert!(
        host.describe_provider().await?["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    let description = host.describe_plugin().await?;
    assert!(
        description["mirror"]["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    drop(sdk);
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk
        .run_turn("real-reverse-split-fs-local-restarted", &prompt)
        .await?;
    assert_read_turn(&notifications, FINAL_TEXT);
    assert!(
        host.describe_provider().await?["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    shutdown_split(host, sdk, &interop).await
}
