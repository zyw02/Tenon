//! Official `dsh --profile web` offline integration for the original OpenClaw
//! `correlation-id-generator` tool.

#[path = "common/mod.rs"]
mod common;

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use common::{external_real_web_provider, node_24, run_real_payload};
use regex::Regex;
use serde_json::{Value, json};
use unified_adapter_dsh::{
    DirectToolHost, WEB_AGENT_TEST_CONTRACT, WebProviderWorkerOptions, default_dsh_root,
    web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, WorkerHandle, WorkerSpec};
use unified_adapter_openclaw::{
    CORRELATION_TOOL, default_openclaw_root, external_plugin_root, external_plugin_worker_spec,
    load_external_plugin, mount_payload, plugin_worker_spec, start, worker_script,
};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const FINAL_TEXT: &str = "AIOS_OPENCLAW_WEB_CORRELATION_FINAL";
const RUN_TIMEOUT: Duration = Duration::from_secs(180);

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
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

fn title_config() -> String {
    "- id: session-title-llm\n  config:\n    targetWords: 5\n    targetCjkCharacters: 10\n    maxInputBytes: 4096\n    maxOutputTokens: 64\n    timeoutMs: 60000\n    provider: mock\n    model: scripted-title\n".into()
}

/// Keep the standard Web preset and its native tool components untouched.
/// Only the combined test driver (which hosts OpenClaw direct-tool handlers on
/// its one interop endpoint) and the scripted model are inserted.
fn generate_web_overlay(directory: &Path) -> TestResult<PathBuf> {
    let driver = manifest_path("tests/fixtures/web-direct-tool-driver.mjs");
    let model = manifest_path("../dsh/tests/fixtures/mock-llm.mjs");
    let overlay = directory.join("web-direct-tool.patch.yml");
    let yaml = format!(
        "{}- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n- insert:\n    - id: openclaw-web-direct-tool-driver\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          calls:\n            - name: generate_correlation_id\n              arguments: {{}}\n            - name: generate_correlation_id\n              arguments: {{}}\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT\n",
        title_config(),
        driver.display(),
        model.display(),
    );
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

fn call_options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

async fn run_agent(worker: &WorkerHandle, payload: Value) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "run",
            payload,
            call_options(RUN_TIMEOUT),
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
            call_options(Duration::from_secs(30)),
        )
        .await?)
}

fn run_payload(session_id: &str, text: &str, work: &Path) -> Value {
    json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": "mock",
        "model": "scripted-openclaw-web",
        "preset": "standard",
        "maxTokens": 128,
    })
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

fn assert_standard_web_tools(visible: &Value) {
    let tools = visible
        .as_array()
        .unwrap_or_else(|| panic!("expected visible tools array, got {visible}"));
    assert_eq!(
        count_tool(tools, CORRELATION_TOOL),
        1,
        "the registered OpenClaw tool must appear exactly once: {tools:?}"
    );
    for name in ["read", "bash", "web_fetch"] {
        assert_eq!(
            count_tool(tools, name),
            1,
            "standard Web tool component {name} must remain visible once: {tools:?}"
        );
    }
    assert!(
        tools.len() > 5,
        "standard Web preset must retain its other tools, not be replaced: {tools:?}"
    );
}

fn correlation_ids(results: &[&Value], expected: usize) -> TestResult<Vec<String>> {
    let pattern = Regex::new(r"^fault-\d{8}-\d{6}-[0-9a-f]{4}$")?;
    assert_eq!(
        results.len(),
        expected,
        "unexpected OpenClaw result count: {results:?}"
    );
    let mut ids = Vec::new();
    for result in results {
        assert_eq!(result["data"]["error"], Value::Null);
        assert_eq!(
            result["data"]["message"]["isError"], false,
            "valid OpenClaw tool result must not be an error: {result}"
        );
        let content = result["data"]["message"]["content"]
            .as_array()
            .unwrap_or_else(|| panic!("tool result has no content array: {result}"));
        assert_eq!(
            content.len(),
            1,
            "OpenClaw content must project to one text block: {result}"
        );
        assert_eq!(content[0]["type"], "text");
        let id = content[0]["text"]
            .as_str()
            .ok_or("OpenClaw text content has no string text")?;
        assert!(
            pattern.is_match(id),
            "correlation id has unexpected format: {id}"
        );
        assert_eq!(
            result_text(result),
            id,
            "content text must equal the generated correlation id: {result}"
        );
        assert_eq!(
            result["data"]["meta"]["openclaw"]["details"],
            json!({ "correlation_id": id }),
            "meta.openclaw.details must match OpenClaw details: {result}"
        );
        ids.push(id.to_owned());
    }
    Ok(ids)
}

fn assert_web_correlation_turn(result: &Value) -> TestResult<Vec<String>> {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
    assert_standard_web_tools(&result["visibleTools"]);

    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(
        calls.len(),
        2,
        "expected two OpenClaw tool calls: {calls:?}"
    );
    for call in &calls {
        assert_eq!(call["data"]["name"], CORRELATION_TOOL);
        let arguments = call["data"]["arguments"]
            .as_str()
            .ok_or("tool call arguments must be a JSON string")?;
        assert_eq!(serde_json::from_str::<Value>(arguments)?, json!({}));
    }
    let results = events_of_kind(events, "tool/result");
    let ids = correlation_ids(&results, 2)?;
    assert!(
        assistant_text(events).contains(FINAL_TEXT),
        "assistant text did not contain {FINAL_TEXT}: {events:?}"
    );
    Ok(ids)
}

async fn assert_plugin_registration(host: &DirectToolHost) -> TestResult<()> {
    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "correlation-id-generator");
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(description["cleanup"], "active");
    let tools = description["tools"]
        .as_array()
        .ok_or("plugin description has no tools array")?;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], CORRELATION_TOOL);
    assert_eq!(tools[0]["options"], Value::Null);
    assert!(tools[0]["execute"]["$aiosRef"].is_object());
    assert_eq!(description["references"]["remoteSignals"], 0);
    assert_eq!(description["references"]["remoteReferences"], 0);
    Ok(())
}

async fn assert_provider_registration(
    host: &DirectToolHost,
    expected_origin: &str,
    expected_calls: Option<u64>,
) -> TestResult<()> {
    let description = host.describe_provider().await?;
    assert_eq!(description["nativeDependencies"], json!(["tools"]));
    let tools = description["tools"]
        .as_array()
        .ok_or("provider description has no tools array")?;
    assert_eq!(
        tools.len(),
        1,
        "expected one registered tool: {description}"
    );
    assert_eq!(tools[0]["name"], CORRELATION_TOOL);
    assert_eq!(tools[0]["registrationOrigin"], expected_origin);
    match expected_calls {
        Some(expected) => assert_eq!(
            description["calls"][CORRELATION_TOOL], expected,
            "OpenClaw execute callback count mismatch: {description}"
        ),
        None => assert_eq!(
            description["calls"],
            json!({}),
            "restored provider must not have executed the callback yet: {description}"
        ),
    }
    assert_eq!(description["references"]["localSignals"], 0);
    Ok(())
}

fn assert_reference_baseline(host: &DirectToolHost) {
    let references = host.reference_stats();
    assert_eq!(references.grants, 1);
    assert_eq!(references.retired, 0);
    assert_eq!(references.retired_ranges, 1);
}

fn assert_openclaw_release(root: &Path) {
    assert!(
        root.join("node_modules/openclaw/package.json").exists(),
        "pinned OpenClaw release is missing under {}",
        root.display()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_profile_calls_original_openclaw_tool_and_recovers() -> TestResult<()> {
    let node = node_24();
    let openclaw_root = default_openclaw_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert_openclaw_release(&openclaw_root);
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let plugin = manifest_path("tests/fixtures/correlation-id-generator/index.ts");
    exercise_web_correlation(
        plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin),
        false,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn web_profile_calls_external_openclaw_tool_and_recovers() -> TestResult<()> {
    let node = node_24();
    let openclaw_root = default_openclaw_root();
    assert_openclaw_release(&openclaw_root);
    let plugin = load_external_plugin(&external_plugin_root()?, "correlation-id-generator")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    exercise_web_correlation(
        external_plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin),
        false,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY plus the external plugin tree"]
async fn real_deepseek_web_calls_external_openclaw_tool_and_recovers() -> TestResult<()> {
    std::env::var("DEEPSEEK_API_KEY")?;
    let node = node_24();
    let openclaw_root = default_openclaw_root();
    assert_openclaw_release(&openclaw_root);
    let plugin = load_external_plugin(&external_plugin_root()?, "correlation-id-generator")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    exercise_web_correlation(
        external_plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin),
        true,
    )
    .await
}

async fn exercise_web_correlation(plugin_spec: WorkerSpec, real: bool) -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let standard_preset =
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml");
    assert!(standard_preset.exists());
    let standard_source_before = std::fs::read_to_string(&standard_preset)?;

    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let requests = temp.path().join("requests.jsonl");
    let provider = if real {
        external_real_web_provider(temp.path(), &home, &work)?
    } else {
        let overlay = generate_web_overlay(temp.path())?;
        web_provider_worker_spec(WebProviderWorkerOptions {
            node: &node,
            dsh_root: &dsh_root,
            overlay: &overlay,
            dsh_home: &home,
            cwd: &work,
            read_path: &work,
            requests_file: &requests,
            final_text: FINAL_TEXT,
        })
    };
    let host = start(&interop_root, plugin_spec, provider, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);
    assert!(plugin_snapshot.healthy);
    assert!(first_provider.healthy);
    assert_ne!(plugin_snapshot.pid, first_provider.pid);

    assert_plugin_registration(&host).await?;
    assert_provider_registration(&host, "sdk", None).await?;

    let provider_handle = host.provider_handle().await;
    let initial_payload = if real {
        run_real_payload(
            "web-openclaw-initial",
            &format!(
                "Call {CORRELATION_TOOL} exactly twice as two separate tool calls, with {{}} as the complete argument object each time. Do not call any other tool. After both results arrive, reply exactly {FINAL_TEXT}."
            ),
            &work,
        )
    } else {
        run_payload(
            "web-openclaw-initial",
            "Generate two correlation IDs.",
            &work,
        )
    };
    let initial = run_agent(&provider_handle, initial_payload).await?;
    let _ = assert_web_correlation_turn(&initial)?;
    assert_provider_registration(&host, "sdk", Some(2)).await?;
    assert_plugin_registration(&host).await?;
    assert_reference_baseline(&host);
    let disposed = dispose_agents(&provider_handle).await?;
    assert_eq!(disposed["disposed"], json!(["web-openclaw-initial"]));

    assert!(host.provider_mounted().await);
    host.stop_provider().await?;
    assert!(!host.provider_mounted().await);
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);
    assert_eq!(host.plugin_worker().epoch, plugin_snapshot.epoch);
    assert!(!process_alive(first_provider.pid));

    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert!(!process_alive(first_provider.pid));
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);
    assert_eq!(host.plugin_worker().epoch, plugin_snapshot.epoch);
    assert!(host.plugin_worker().healthy);
    assert!(host.provider_mounted().await);
    assert_provider_registration(&host, "restore", None).await?;

    let restarted_handle = host.provider_handle().await;
    let restarted_payload = if real {
        run_real_payload(
            "web-openclaw-restarted",
            &format!(
                "Call {CORRELATION_TOOL} exactly twice as two separate tool calls, with {{}} as the complete argument object each time. Do not call any other tool. After both results arrive, reply exactly {FINAL_TEXT}."
            ),
            &work,
        )
    } else {
        run_payload(
            "web-openclaw-restarted",
            "Generate IDs after B restarts.",
            &work,
        )
    };
    let after_restart = run_agent(&restarted_handle, restarted_payload).await?;
    let _ = assert_web_correlation_turn(&after_restart)?;
    assert_provider_registration(&host, "restore", Some(2)).await?;
    assert_plugin_registration(&host).await?;
    assert_reference_baseline(&host);
    let disposed = dispose_agents(&restarted_handle).await?;
    assert_eq!(disposed["disposed"], json!(["web-openclaw-restarted"]));
    assert_eq!(
        std::fs::read_to_string(&standard_preset)?,
        standard_source_before
    );

    let plugin_id = plugin_snapshot.id.clone();
    let restarted_id = restarted.id.clone();
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_id).exists());
    assert!(!interop_root.join(&restarted_id).exists());
    guard.0.clear();
    Ok(())
}
