//! Native `web` profile (`dsh-base` + `dsh-web-app`) single-component split.
//!
//! The public seam is an ordinary native Agent running the standard Web preset.
//! A test-only B-side driver replaces only the missing SDK stdio entry point;
//! production calls still traverse the same named DSH service contracts.

#[allow(dead_code)]
mod common;

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use common::TestResult;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use unified_adapter_dsh::{
    DshHost, SplitComponent, WEB_AGENT_TEST_CONTRACT, WebProviderWorkerOptions, default_dsh_root,
    plugin_worker_spec, web_agent_test_contract, web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, Interop, WorkerHandle, WorkerSpec};

const MARKER: &str = "AIOS_DSH_WEB_TOOL_FS_MARKER_41C8E2";
const FINAL_TEXT: &str = "AIOS_DSH_WEB_SCRIPTED_FINAL_72B1";
const WEB_TIMEOUT: Duration = Duration::from_secs(120);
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

fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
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

fn standard_preset_without_tool_fs(dsh_root: &Path) -> TestResult<String> {
    let source = std::fs::read_to_string(
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml"),
    )?;
    let selected = "          - id: tool-fs\n            name: '@deepseek-ai/dsh-tool-fs'\n";
    assert_eq!(
        source.matches(selected).count(),
        1,
        "the pinned Web standard preset must contain exactly one host-independent tool-fs row"
    );
    let source = source.replace(selected, "");
    let insert = source
        .find("- insert:\n")
        .ok_or("standard preset is missing its insert list")?;
    let tail = &source[insert + "- insert:\n".len()..];
    let mut patch = String::new();
    for line in tail.lines() {
        if line.is_empty() {
            patch.push('\n');
            continue;
        }
        let line = line
            .strip_prefix("    ")
            .ok_or("standard preset insert row lost its expected indentation")?;
        patch.push_str(line);
        patch.push('\n');
    }
    assert!(patch.starts_with("- id: preset-standard\n"));
    assert!(!patch.contains("- id: tool-fs\n"));
    assert!(patch.contains("- id: tool-fs-search\n"));
    assert!(patch.contains("- id: tool-web\n"));
    Ok(patch)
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

fn generate_web_overlay(
    directory: &Path,
    dsh_root: &Path,
    native_tool_fs: bool,
    real: bool,
    name: &str,
) -> TestResult<PathBuf> {
    let mut yaml = standard_preset_without_tool_fs(dsh_root)?;
    if native_tool_fs {
        yaml.push_str(
            "- id: tool-fs\n  disabled: false\n  config:\n    read: true\n    readImage: false\n    write: false\n    edit: false\n    applyPatch: false\n",
        );
    } else {
        yaml.push_str("- id: tool-fs\n  disabled: true\n");
    }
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
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          filePath: !!js process.env.AIOS_DSH_MOCK_READ_PATH ?? process.cwd()\n          offset: 1\n          limit: 2000\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT ?? 'Read tool completed.'\n",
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

async fn dispose_agents(worker: &WorkerHandle) -> TestResult<()> {
    worker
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
        .await?;
    Ok(())
}

fn run_payload(session_id: &str, text: &str, work: &Path, real: bool) -> Value {
    let mut payload = json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": if real { "deepseek-official" } else { "mock" },
        "model": if real { "deepseek-flash" } else { "scripted-read" },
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

fn assert_read_turn(result: &Value, expected_final: &str, real: bool) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    let events = result["events"].as_array().expect("driver events array");
    let visible = result["visibleTools"].as_array().expect("visible tools");
    assert_eq!(
        visible
            .iter()
            .filter(|name| name.as_str() == Some("read"))
            .count(),
        1,
        "the standard Web Agent must see exactly one read tool: {visible:?}"
    );
    assert!(
        visible
            .iter()
            .any(|name| name.as_str() == Some("web_fetch"))
    );
    assert!(visible.iter().any(|name| name.as_str() == Some("bash")));
    for disabled in ["write", "edit", "apply_patch", "read_image"] {
        assert!(
            !visible.iter().any(|name| name.as_str() == Some(disabled)),
            "read-only tool-fs must not expose {disabled}: {visible:?}"
        );
    }
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected one tool call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "read");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 1, "expected one tool result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert!(results[0]["data"]["message"].to_string().contains(MARKER));
    assert!(assistant_text(events).contains(expected_final));
    if real {
        assert!(result["messageId"].is_string());
    }
}

fn scripted_requests(path: &Path) -> TestResult<Vec<Value>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn assert_scripted_tool_result(path: &Path) -> TestResult<()> {
    let requests = scripted_requests(path)?;
    let conversation: Vec<_> = requests
        .iter()
        .filter(|request| request["purpose"] != "session-title")
        .collect();
    assert_eq!(
        conversation.len(),
        2,
        "unexpected Web model requests: {requests:?}"
    );
    assert!(
        conversation[1]["messages"]
            .as_array()
            .is_some_and(|messages| { messages.iter().any(|message| message["role"] == "tool") })
    );
    assert!(conversation[1].to_string().contains(MARKER));
    Ok(())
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_read_with_live_restart() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-web-app/cordis.patch.yml")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker = work.join("marker.txt");
    std::fs::write(&marker, format!("first line\n{MARKER}\nlast line\n"))?;

    // Native Web baseline: the same standard preset, root tool registration,
    // model route and test driver as the split, but tool-fs stays in B.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay =
        generate_web_overlay(temp.path(), &dsh_root, true, false, "web-native.patch.yml")?;
    let native_root = temp.path().join("native-interop");
    let (native_interop, native_worker) = start_native_web(
        &native_root,
        web_spec(
            &node,
            &dsh_root,
            &native_overlay,
            &native_home,
            &work,
            &marker,
            &native_requests,
        ),
    )
    .await?;
    let mut native_guard = KillOnDrop(vec![native_worker.pid()]);
    let native = run_agent(
        &native_worker,
        run_payload("web-native-read", "Read the marker natively.", &work, false),
    )
    .await?;
    assert_read_turn(&native, FINAL_TEXT, false);
    assert_scripted_tool_result(&native_requests)?;
    dispose_agents(&native_worker).await?;
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!native_root.join(native_id).exists());

    // Split: B retains the full native Web profile except the selected
    // tool-fs. A has only the original read-only component and mirror proxies.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay =
        generate_web_overlay(temp.path(), &dsh_root, false, false, "web-split.patch.yml")?;
    let stop_before_read = temp.path().join("stop-before-read.flag");
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &marker,
        &split_requests,
    );
    provider.env.insert(
        "AIOS_DSH_TEST_STOP_BEFORE_READ".into(),
        stop_before_read.display().to_string(),
    );
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_in_scope(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        "adapter.dsh.web",
        WEB_TIMEOUT,
    )
    .await?;
    assert_eq!(host.scope(), "adapter.dsh.web");
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let mut split_guard = KillOnDrop(vec![plugin.pid, provider_snapshot.pid]);
    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(description["mounts"].as_array().map_or(0, Vec::len), 1);
    assert_eq!(
        description["mounts"][0]["module"],
        "@deepseek-ai/dsh-tool-fs"
    );
    assert_eq!(
        description["mounts"][0]["config"],
        json!({
            "read": true,
            "readImage": false,
            "write": false,
            "edit": false,
            "applyPatch": false,
        })
    );
    assert_eq!(description["mounts"][0]["fiberState"], 2);
    let plugin_inventory = description["mirror"]["plugins"]
        .as_array()
        .expect("A Cordis plugin inventory");
    assert!(!plugin_inventory.is_empty());
    assert!(
        plugin_inventory
            .iter()
            .all(|plugin| plugin["name"] == "tool-fs"),
        "A must not contain adapter support plugins: {plugin_inventory:?}"
    );
    assert_eq!(
        plugin_inventory
            .iter()
            .filter(|plugin| plugin["state"] == 2)
            .count(),
        1,
        "A must have exactly one active original tool-fs plugin: {plugin_inventory:?}"
    );

    let split = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-read",
            "Read the marker through the split.",
            &work,
            false,
        ),
    )
    .await?;
    assert_read_turn(&split, FINAL_TEXT, false);
    assert_scripted_tool_result(&split_requests)?;
    assert!(
        host.describe_provider().await?["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    // Hold a genuine fs.readText inside B, then terminate B. The model turn
    // must fail, A must survive, and native Cordis must make tool-fs PENDING.
    let provider_handle = host.provider_handle().await;
    let held_work = work.clone();
    let held = tokio::spawn(async move {
        run_agent(
            &provider_handle,
            run_payload(
                "web-split-stopped",
                "This read is interrupted.",
                &held_work,
                false,
            ),
        )
        .await
    });
    std::fs::write(&stop_before_read, "stop")?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while stop_before_read.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "B did not enter the held native fs.readText")?;
    host.stop_provider().await?;
    assert!(
        held.await?.is_err(),
        "the in-flight Web turn unexpectedly succeeded"
    );
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert!(!process_alive(provider_snapshot.pid));
    wait_fiber_state(&host, 0).await?;

    let restarted = host.restart_provider().await?;
    split_guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    assert_ne!(restarted.pid, provider_snapshot.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 2).await?;
    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-after-restart",
            "Read after B restarts.",
            &work,
            false,
        ),
    )
    .await?;
    assert_read_turn(&after_restart, FINAL_TEXT, false);

    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted.id).exists());
    split_guard.0.clear();
    Ok(())
}

/// Start a persistent, browser-driven split without the native Agent test driver.
/// The Web CLI prints its own tokenized URL; the operator performs the read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "interactive browser verification; requires DEEPSEEK_API_KEY and Enter"]
async fn manual_web_browser_split() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&work)?;
    let marker = work.join("manual-read.txt");
    let manual_marker = "AIOS_DSH_WEB_MANUAL_READ_OK_20261227";
    std::fs::write(&marker, format!("Manual Web split read\n{manual_marker}\n"))?;

    let mut yaml = standard_preset_without_tool_fs(&dsh_root)?;
    yaml.push_str("- id: tool-fs\n  disabled: true\n");
    yaml.push_str(&title_config(true));
    yaml.push_str(
        "- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n",
    );
    yaml.push_str(&format!(
        "- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n- insert:\n    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        manifest_path("node/standin-plugin.mjs").display()
    ));
    let overlay = temp.path().join("web-manual.patch.yml");
    std::fs::write(&overlay, yaml)?;
    let requests = temp.path().join("unused-manual-requests.jsonl");
    let mut provider = web_spec(&node, &dsh_root, &overlay, &home, &work, &marker, &requests);
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    // Unlike the automated Web tests, preserve stdout so the official Web
    // runtime can hand its tokenized browser URL to the operator.
    provider.pipe_stdio = true;
    let interop_root = temp.path().join("interop");
    let host = DshHost::start_in_scope(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        "adapter.dsh.web.manual",
        WEB_TIMEOUT,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let _stdin = stdin;
    let mut output = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await? {
            println!("B stdout | {line}");
        }
        std::io::Result::Ok(())
    });

    println!("\n=== MANUAL DSH WEB SPLIT ===");
    println!("A pid={} (original tool-fs + adapter only)", plugin.pid);
    println!("B pid={} (official Web profile)", provider_snapshot.pid);
    println!("Interop directory: {}", interop_root.display());
    println!("Workspace: {}", work.display());
    println!(
        "Browser prompt: Use the read tool exactly once to read {}. Do not call any other tool. Then reply with the marker in the file.",
        marker.display()
    );
    println!("Expected marker: {manual_marker}");
    println!(
        "Wait for the B stdout 'dsh web:' URL, open the complete URL, and keep the standard preset / deepseek-flash model."
    );
    println!("Press Enter here after the browser read completes; do not use Ctrl+C.\n");

    let mut input = BufReader::new(tokio::io::stdin());
    let mut acknowledgement = String::new();
    tokio::select! {
        line = input.read_line(&mut acknowledgement) => {
            if line? == 0 {
                return Err("manual control stdin closed before shutdown was requested".into());
            }
        }
        result = &mut output => {
            result??;
            return Err("B exited before the manual browser check completed".into());
        }
    }
    output.abort();
    let _ = output.await;

    let a = host.describe_plugin().await?;
    let b = host.describe_provider().await?;
    let reads = b["calls"]["dsh.fs.readText"].as_u64().unwrap_or(0);
    println!("Observed split dsh.fs.readText calls: {reads}");
    println!("A mount state: {}", a["mounts"][0]["fiberState"]);
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(
        reads >= 1,
        "no browser-driven A→Rust→B fs.readText was observed"
    );
    Ok(())
}

/// Opt-in live API evidence; ordinary offline runs never require a key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_and_split_read() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker = work.join("real-read.txt");
    std::fs::write(&marker, format!("real DeepSeek Web read\n{MARKER}\n"))?;
    let prompt = format!(
        "Use the read tool exactly once to read {}. Do not call any other tool or answer from memory. After receiving the tool result, reply exactly AIOS_WEB_REAL_READ_DONE.",
        marker.display()
    );
    let requests = temp.path().join("unused-real-requests.jsonl");

    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        true,
        "web-real-native.patch.yml",
    )?;
    let mut native_spec = web_spec(
        &node,
        &dsh_root,
        &native_overlay,
        &native_home,
        &work,
        &marker,
        &requests,
    );
    native_spec
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    let (native_interop, native_worker) =
        start_native_web(&temp.path().join("native-interop"), native_spec).await?;
    let mut native_guard = KillOnDrop(vec![native_worker.pid()]);
    let native = run_agent(
        &native_worker,
        run_payload("web-real-native", &prompt, &work, true),
    )
    .await?;
    assert_read_turn(&native, "AIOS_WEB_REAL_READ_DONE", true);
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;
    native_guard.0.clear();

    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        true,
        "web-real-split.patch.yml",
    )?;
    let mut split_spec = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &marker,
        &requests,
    );
    split_spec.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let host = DshHost::start_in_scope(
        temp.path().join("split-interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        split_spec,
        "adapter.dsh.web.real",
        WEB_TIMEOUT,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider = host.provider_worker().await;
    let mut split_guard = KillOnDrop(vec![plugin.pid, provider.pid]);
    let first = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split", &prompt, &work, true),
    )
    .await?;
    assert_read_turn(&first, "AIOS_WEB_REAL_READ_DONE", true);
    assert!(
        host.describe_provider().await?["calls"]["dsh.fs.readText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert!(!process_alive(provider.pid));
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    split_guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, provider.epoch + 1);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 2).await?;
    let second = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-restarted", &prompt, &work, true),
    )
    .await?;
    assert_read_turn(&second, "AIOS_WEB_REAL_READ_DONE", true);

    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(restarted.pid));
    split_guard.0.clear();
    Ok(())
}

// Compile-time use of the existing component selector documents that this is
// the same single-component mechanism, not a second A/B lifecycle engine.
const _: SplitComponent = SplitComponent::ToolFs;
