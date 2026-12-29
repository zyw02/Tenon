//! Shared helpers for external, unmodified OpenClaw plugins on official Web.

#![allow(dead_code)]

use std::{
    error::Error,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    WEB_AGENT_TEST_CONTRACT, WebProviderWorkerOptions, default_dsh_root, web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, WorkerHandle, WorkerSpec};
use unified_adapter_openclaw::{
    ExternalPlugin, default_openclaw_root, external_plugin_root, external_plugin_worker_spec,
    load_external_plugin, mount_payload, start, worker_script,
};

pub type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
pub const RUN_TIMEOUT: Duration = Duration::from_secs(180);

pub fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

pub fn node_24() -> PathBuf {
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

pub fn external_plugin(id: &str) -> TestResult<ExternalPlugin> {
    Ok(load_external_plugin(&external_plugin_root()?, id)?)
}

pub fn session_hash(value: &str) -> TestResult<String> {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(value.as_bytes())?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout)?;
    Ok(text
        .split_whitespace()
        .next()
        .ok_or("sha256sum gave no hash")?
        .into())
}

pub fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub struct KillOnDrop(pub Vec<u32>);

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

pub fn generate_web_overlay(directory: &Path) -> TestResult<PathBuf> {
    let driver = manifest_path("tests/fixtures/web-direct-tool-driver.mjs");
    let model = manifest_path("../dsh/tests/fixtures/mock-llm.mjs");
    let overlay = directory.join("web-external-openclaw.patch.yml");
    let yaml = format!(
        "- id: session-title-llm\n  config:\n    targetWords: 5\n    targetCjkCharacters: 10\n    maxInputBytes: 4096\n    maxOutputTokens: 64\n    timeoutMs: 60000\n    provider: mock\n    model: scripted-title\n- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n- insert:\n    - id: openclaw-web-direct-tool-driver\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script: !!js JSON.parse(process.env.AIOS_OPENCLAW_MOCK_SCRIPT)\n",
        driver.display(),
        model.display(),
    );
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

/// Browser manual-check overlay: only the production OpenClaw standin is
/// inserted. Neither the Web test driver nor a mock model may appear.
pub fn generate_browser_web_overlay(directory: &Path) -> TestResult<PathBuf> {
    let standin = manifest_path("node/standin-plugin.mjs");
    let overlay = directory.join("web-external-openclaw.manual-browser.patch.yml");
    let yaml = format!(
        "- id: session-title-llm\n  config:\n    targetWords: 5\n    targetCjkCharacters: 10\n    maxInputBytes: 4096\n    maxOutputTokens: 64\n    timeoutMs: 60000\n    provider: deepseek-official\n    model: deepseek-flash\n- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n- insert:\n    - id: openclaw-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        standin.display(),
    );
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

pub fn generate_real_web_overlay(directory: &Path) -> TestResult<PathBuf> {
    let driver = manifest_path("tests/fixtures/web-direct-tool-driver.mjs");
    let overlay = directory.join("web-external-openclaw.real.patch.yml");
    let yaml = format!(
        "- id: session-title-llm\n  config:\n    targetWords: 5\n    targetCjkCharacters: 10\n    maxInputBytes: 4096\n    maxOutputTokens: 64\n    timeoutMs: 60000\n    provider: deepseek-official\n    model: deepseek-flash\n- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n- insert:\n    - id: openclaw-web-direct-tool-driver\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        driver.display(),
    );
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

pub fn manual_plugin_worker_spec(
    node: &Path,
    worker: &Path,
    cwd: &Path,
    openclaw_root: &Path,
    plugin: &ExternalPlugin,
) -> WorkerSpec {
    let mut spec = external_plugin_worker_spec(node, worker, cwd, openclaw_root, plugin);
    // Preserve A's stdout so manual checks can display the original plugin's
    // own console output.
    spec.pipe_stdio = true;
    spec
}

/// Build a real-model browser Web provider for manual checks. Only B receives
/// the live credential; stdout stays piped so the official `dsh web:`
/// tokenized URL can be printed for the operator.
pub fn manual_browser_web_provider(
    directory: &Path,
    home: &Path,
    work: &Path,
) -> TestResult<WorkerSpec> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    if api_key.is_empty() {
        return Err("DEEPSEEK_API_KEY must not be empty".into());
    }
    let dsh_root = default_dsh_root();
    let overlay = generate_browser_web_overlay(directory)?;
    let requests = directory.join("unused-manual-browser-requests.jsonl");
    let mut spec = web_provider_worker_spec(WebProviderWorkerOptions {
        node: &node_24(),
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: home,
        cwd: work,
        read_path: work,
        requests_file: &requests,
        final_text: "unused-manual-browser-final-text",
    });
    spec.pipe_stdio = true;
    spec.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    Ok(spec)
}

/// Build a real-model Web provider. Only B receives the live credential; the
/// generated overlay contains neither the key nor a mock model.
pub fn external_real_web_provider(
    directory: &Path,
    home: &Path,
    work: &Path,
) -> TestResult<WorkerSpec> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    if api_key.is_empty() {
        return Err("DEEPSEEK_API_KEY must not be empty".into());
    }
    let dsh_root = default_dsh_root();
    let overlay = generate_real_web_overlay(directory)?;
    let requests = directory.join("unused-real-requests.jsonl");
    let mut spec = web_provider_worker_spec(WebProviderWorkerOptions {
        node: &node_24(),
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: home,
        cwd: work,
        read_path: work,
        requests_file: &requests,
        final_text: "unused-real-external-openclaw",
    });
    spec.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    Ok(spec)
}

pub fn external_web_provider(
    directory: &Path,
    home: &Path,
    work: &Path,
    mut script: Value,
) -> TestResult<WorkerSpec> {
    if script.get("calls").is_none()
        && script.get("commands").is_none()
        && script.get("rules").is_none()
        && script.get("filePath").is_none()
    {
        script["filePath"] = work.display().to_string().into();
    }
    let dsh_root = default_dsh_root();
    let overlay = generate_web_overlay(directory)?;
    let requests = directory.join("requests.jsonl");
    let mut spec = web_provider_worker_spec(WebProviderWorkerOptions {
        node: &node_24(),
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: home,
        cwd: work,
        read_path: work,
        requests_file: &requests,
        final_text: "unused-external-openclaw-final-text",
    });
    spec.env.insert(
        "AIOS_OPENCLAW_MOCK_SCRIPT".into(),
        serde_json::to_string(&script)?,
    );
    Ok(spec)
}

pub fn openclaw_root() -> PathBuf {
    default_openclaw_root()
}

pub async fn assert_external_start_error(id: &str, expected: &str) -> TestResult<()> {
    assert_external_start_error_with_options(id, expected, mount_payload(), |_| {}).await
}

pub async fn assert_external_start_error_with_options(
    id: &str,
    expected: &str,
    plugin_payload: Value,
    configure_plugin: impl FnOnce(&mut WorkerSpec),
) -> TestResult<()> {
    let plugin = external_plugin(id)?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let provider = external_web_provider(
        temp.path(),
        &home,
        &work,
        json!({"finalText":"unused-unsupported-openclaw-plugin"}),
    )?;
    let mut plugin_spec = external_plugin_worker_spec(
        &node_24(),
        &worker_script(),
        &work,
        &openclaw_root(),
        &plugin,
    );
    configure_plugin(&mut plugin_spec);
    let started = start(&interop_root, plugin_spec, provider, plugin_payload).await;
    let error = match started {
        Ok(host) => {
            host.shutdown().await?;
            return Err(format!("{id} unexpectedly mounted without {expected}").into());
        }
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(
        message.contains(expected),
        "{id} failed for an unexpected reason: {message}"
    );
    let remaining = std::fs::read_dir(&interop_root).map_or(0, |entries| entries.count());
    assert_eq!(remaining, 0, "{id} left sockets after failed startup");
    Ok(())
}

pub fn call_options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

pub async fn run_agent(worker: &WorkerHandle, payload: Value) -> TestResult<Value> {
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

pub async fn dispose_agents(worker: &WorkerHandle) -> TestResult<Value> {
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

pub fn run_real_payload(session_id: &str, text: &str, work: &Path) -> Value {
    json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": "deepseek-official",
        "model": "deepseek-flash",
        "reasoningEffort": "off",
        "preset": "standard",
        "maxTokens": 512,
    })
}

pub fn run_payload(session_id: &str, text: &str, work: &Path) -> Value {
    json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": "mock",
        "model": "scripted-external-openclaw",
        "preset": "standard",
        "maxTokens": 128,
    })
}

pub fn events_of_kind<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["type"] == kind)
        .collect()
}

pub fn assistant_text(events: &[Value]) -> String {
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

pub fn assert_web_standard(result: &Value) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
}
