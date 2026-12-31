//! Native `web` profile (`dsh-base` + `dsh-web-app`) persistent Bash split.
//!
//! Both sides run a native Web Agent with the `minimal` preset. The preset's
//! `persistent-shell` group keeps `pty` and `terminal-bash` but drops its
//! `persistent-bash` row; both B profiles also insert root `pty` and
//! `terminal-bash` so the root persistent Bash tool (in B for native, in A for
//! split) has a real root `dsh.terminals` backend. Production tool calls still
//! traverse the named DSH terminal/tool contracts.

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
    default_tool_bash_config, plugin_worker_spec, web_agent_test_contract,
    web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, Interop, WorkerHandle, WorkerSpec};

const FINAL_TEXT: &str = "AIOS_DSH_WEB_BASH_FINAL_63D9A4";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_BASH_DONE";
const UPSTREAM_DEFAULT_DESCRIPTION: &str = "Run commands in a persistent bash shell. State, including the current directory and exported environment variables, persists across calls for this agent.";
const TRUNCATED_NOTE: &str = "<response clipped><NOTE>To save on context only part of this file has been shown to you. You should retry this tool after you have searched inside the file with `grep -n` in order to find the line numbers of what you are looking for.</NOTE>";
const LOST_PREFIX_NOTE: &str = "<response clipped><NOTE>The beginning of this command output was dropped by the terminal scrollback limit. The following text is the earliest retained output.</NOTE>\n";
const SHELL_RESET_NOTE: &str = "The persistent bash shell was reset; the next bash call starts from the workspace with a fresh current directory and environment.";
const PRESENT_SAMPLE_COMMAND: &str = "printf PRESENT_CARD_SAMPLE";
const BASH_CONFIG_YAML: &str = "backendType: shell\n        timeoutMs: 300000\n        maxOutputChars: 16000\n        description: Run commands in a persistent bash shell. State, including the current directory and exported environment variables, persists across calls for this agent.";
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

fn minimal_preset_without_persistent_bash(dsh_root: &Path) -> TestResult<String> {
    let source = std::fs::read_to_string(
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/minimal.patch.yml"),
    )?;
    let start_marker = "              - id: persistent-bash\n";
    let end_marker = "              - id: terminal-pwsh\n";
    assert_eq!(
        source.matches(start_marker).count(),
        1,
        "the pinned Web minimal preset must contain exactly one persistent-bash row"
    );
    assert_eq!(
        source.matches(end_marker).count(),
        1,
        "the pinned Web minimal preset must contain exactly one terminal-pwsh row"
    );
    let start = source.find(start_marker).expect("start marker checked");
    let end = source.find(end_marker).expect("end marker checked");
    assert!(start < end);
    let selected = &source[start..end];
    assert!(selected.contains("name: '@deepseek-ai/dsh-tool-bash-persistent'\n"));
    assert!(selected.contains("                config:\n"));
    assert_eq!(
        selected.matches("- id: ").count(),
        1,
        "only the preset persistent-bash row and its config may be removed: {selected}"
    );
    let source = format!("{}{}", &source[..start], &source[end..]);
    let insert = source
        .find("- insert:\n")
        .ok_or("minimal preset is missing its insert list")?;
    let tail = &source[insert + "- insert:\n".len()..];
    let mut patch = String::new();
    for line in tail.lines() {
        if line.is_empty() {
            patch.push('\n');
            continue;
        }
        let line = line
            .strip_prefix("    ")
            .ok_or("minimal preset insert row lost its expected indentation")?;
        patch.push_str(line);
        patch.push('\n');
    }
    assert!(patch.starts_with("- id: preset-minimal\n"));
    assert!(!patch.contains("- id: persistent-bash\n"));
    assert!(patch.contains("- id: persistent-shell\n"));
    assert!(patch.contains("- id: pty\n"));
    assert!(patch.contains("- id: terminal-bash\n"));
    assert!(patch.contains("- id: tool-fs\n"));
    assert!(patch.contains("- id: persona\n"));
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
    native_root_bash: bool,
    real: bool,
    name: &str,
) -> TestResult<PathBuf> {
    generate_web_overlay_custom(
        directory,
        dsh_root,
        native_root_bash,
        real,
        name,
        &BashOverlayCustom::default(),
    )
}

fn bash_config_yaml_lines(config: &Value, indent: &str) -> String {
    let mut lines = String::new();
    for (key, value) in config.as_object().expect("bash config object") {
        let rendered = match value.as_str() {
            Some(text) => serde_json::to_string(text).expect("json string"),
            None => value.to_string(),
        };
        lines.push_str(&format!("{indent}{key}: {rendered}\n"));
    }
    lines
}

#[derive(Default)]
struct BashOverlayCustom<'a> {
    native_bash_config: Option<&'a Value>,
    mock_rules: Option<&'a Value>,
    scrollback_lines: Option<u64>,
}

fn generate_web_overlay_custom(
    directory: &Path,
    dsh_root: &Path,
    native_root_bash: bool,
    real: bool,
    name: &str,
    custom: &BashOverlayCustom<'_>,
) -> TestResult<PathBuf> {
    generate_web_overlay_inner(
        directory,
        dsh_root,
        native_root_bash,
        real,
        name,
        custom,
        false,
    )
}

fn generate_manual_web_overlay(
    directory: &Path,
    dsh_root: &Path,
    name: &str,
) -> TestResult<PathBuf> {
    generate_web_overlay_inner(
        directory,
        dsh_root,
        false,
        true,
        name,
        &BashOverlayCustom::default(),
        true,
    )
}

fn generate_web_overlay_inner(
    directory: &Path,
    dsh_root: &Path,
    native_root_bash: bool,
    real: bool,
    name: &str,
    custom: &BashOverlayCustom<'_>,
    manual: bool,
) -> TestResult<PathBuf> {
    assert!(!manual || real, "manual Web overlays use the real provider");
    let mut yaml = minimal_preset_without_persistent_bash(dsh_root)?;
    yaml.push_str(
        "- insert:\n    - id: pty\n      name: '@deepseek-ai/dsh-terminal'\n    - id: terminal-bash\n      name: '@deepseek-ai/dsh-terminal-bash'\n      disabled: false\n      config:\n        timeoutMs: 300000\n",
    );
    if let Some(lines) = custom.scrollback_lines {
        yaml.push_str(&format!("        scrollbackLines: {lines}\n"));
    }
    if native_root_bash {
        yaml.push_str(
            "    - id: persistent-bash\n      name: '@deepseek-ai/dsh-tool-bash-persistent'\n      disabled: false\n      config:\n",
        );
        match custom.native_bash_config {
            Some(config) => yaml.push_str(&bash_config_yaml_lines(config, "        ")),
            None => yaml.push_str(&format!("        {BASH_CONFIG_YAML}\n")),
        }
    } else {
        yaml.push_str(
            "    - id: persistent-bash\n      name: '@deepseek-ai/dsh-tool-bash-persistent'\n      disabled: true\n",
        );
    }
    yaml.push_str(&title_config(real));
    yaml.push_str(
        "- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n",
    );
    if manual {
        yaml.push_str(
            "- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n",
        );
        yaml.push_str(&format!(
            "- insert:\n    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
            manifest_path("node/standin-plugin.mjs").display()
        ));
        let overlay = directory.join(name);
        std::fs::write(&overlay, yaml)?;
        return Ok(overlay);
    }
    yaml.push_str(&format!(
        "- insert:\n    - id: dsh-web-test-driver\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        manifest_path("tests/fixtures/web-driver-plugin.mjs").display()
    ));
    if !real {
        let script_field = if custom.mock_rules.is_some() {
            "rules: !!js JSON.parse(process.env.AIOS_DSH_MOCK_BASH_RULES)"
        } else {
            "commands: !!js JSON.parse(process.env.AIOS_DSH_MOCK_BASH_COMMANDS)"
        };
        yaml.push_str(&format!(
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          {script_field}\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT\n",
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
    requests: &Path,
) -> WorkerSpec {
    web_provider_worker_spec(WebProviderWorkerOptions {
        node,
        dsh_root,
        overlay,
        dsh_home: home,
        cwd: work,
        read_path: work,
        requests_file: requests,
        final_text: FINAL_TEXT,
    })
}

fn scripted_commands() -> Vec<String> {
    vec![
        "export AIOS_BASH_STATE='persistent-ok'; cd /tmp; printf 'AIOS_BASH_FIRST_MARKER\\n'"
            .into(),
        "printf 'AIOS_BASH_SECOND_MARKER:%s:%s\\n' \"$PWD\" \"$AIOS_BASH_STATE\"".into(),
    ]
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

async fn describe_agents(worker: &WorkerHandle) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "describe",
            json!({}),
            CallOptions {
                timeout: Some(Duration::from_secs(30)),
                parent_request_id: None,
            },
        )
        .await?)
}

async fn cancel_agent(worker: &WorkerHandle, session_id: &str) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "cancel",
            json!({ "sessionId": session_id }),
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
        "model": if real { "deepseek-flash" } else { "scripted-bash" },
        "preset": "minimal",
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

fn assert_bash_turn(result: &Value, expected_markers: &[&str], expected_final: &str, real: bool) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "minimal");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
    let events = result["events"].as_array().expect("driver events array");
    let visible = result["visibleTools"].as_array().expect("visible tools");
    assert_eq!(
        visible
            .iter()
            .filter(|name| name.as_str() == Some("bash"))
            .count(),
        1,
        "the minimal Web Agent must see exactly one bash tool: {visible:?}"
    );
    assert!(
        visible
            .iter()
            .any(|name| name.as_str() == Some("read_image")),
        "minimal preset tool-fs (read_image) must stay in B: {visible:?}"
    );
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(
        calls.len(),
        expected_markers.len(),
        "expected {} bash calls: {calls:?}",
        expected_markers.len()
    );
    assert!(
        calls.iter().all(|call| call["data"]["name"] == "bash"),
        "unexpected tool call names: {calls:?}"
    );
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        expected_markers.len(),
        "expected {} bash results: {results:?}",
        expected_markers.len()
    );
    for (index, (result_event, marker)) in results.iter().zip(expected_markers).enumerate() {
        assert_eq!(result_event["data"]["error"], Value::Null);
        assert_ne!(result_event["data"]["message"]["isError"], true);
        assert!(
            result_event["data"]["message"].to_string().contains(marker),
            "Bash result {index} does not contain {marker}: {}",
            result_event
        );
    }
    assert!(
        assistant_text(events).contains(expected_final),
        "assistant text did not contain {expected_final}: {events:?}"
    );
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

fn assert_scripted_tool_results(path: &Path, expected_count: usize) -> TestResult<()> {
    let requests = scripted_requests(path)?;
    let conversation: Vec<_> = requests
        .iter()
        .filter(|request| request["purpose"] != "session-title")
        .collect();
    assert_eq!(
        conversation.len(),
        expected_count + 1,
        "unexpected Web model request count: {requests:?}"
    );
    for (index, request) in conversation.iter().enumerate() {
        let tool_messages = request["messages"]
            .as_array()
            .map(|messages| {
                messages
                    .iter()
                    .filter(|message| message["role"] == "tool")
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            tool_messages, index,
            "request {index} should carry {index} prior tool results"
        );
    }
    let last = conversation.last().expect("conversation checked non-empty");
    assert!(last.to_string().contains("AIOS_BASH_FIRST_MARKER"));
    assert!(
        last.to_string()
            .contains("AIOS_BASH_SECOND_MARKER:/tmp:persistent-ok")
    );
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

fn mounts(description: &Value) -> &[Value] {
    description["mounts"].as_array().map_or(&[], Vec::as_slice)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_bash_with_live_restart() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-web-app/presets/minimal.patch.yml")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let commands = serde_json::to_string(&scripted_commands())?;

    // Native baseline: the minimal preset without its preset-scoped
    // persistent-bash, plus B root pty, terminal-bash and persistent-bash.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        false,
        "web-bash-native.patch.yml",
    )?;
    let native_root = temp.path().join("n");
    let mut native_spec = web_spec(
        &node,
        &dsh_root,
        &native_overlay,
        &native_home,
        &work,
        &native_requests,
    );
    native_spec
        .env
        .insert("AIOS_DSH_MOCK_BASH_COMMANDS".into(), commands.clone());
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-native-bash",
            "Run the two bash commands natively.",
            &work,
            false,
        ),
    )
    .await?;
    assert_bash_turn(
        &native,
        &[
            "AIOS_BASH_FIRST_MARKER",
            "AIOS_BASH_SECOND_MARKER:/tmp:persistent-ok",
        ],
        FINAL_TEXT,
        false,
    );
    assert_scripted_tool_results(&native_requests, 2)?;
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(native_disposed["disposed"], json!(["web-native-bash"]));
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(native_id).exists());

    // Split: B keeps root pty and terminal-bash with persistent-bash disabled
    // at B root; only A mounts the unmodified persistent-bash component.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        false,
        "web-bash-split.patch.yml",
    )?;
    let stop_before_send = temp.path().join("stop-before-terminal-send.flag");
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &split_requests,
    );
    provider
        .env
        .insert("AIOS_DSH_MOCK_BASH_COMMANDS".into(), commands);
    provider.env.insert(
        "AIOS_DSH_TEST_STOP_BEFORE_TERMINAL_SEND".into(),
        stop_before_send.display().to_string(),
    );
    let split_root = temp.path().join("s");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(mounts(&description)[0]["instance"], "persistent-bash");
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-bash-persistent"
    );
    assert_eq!(mounts(&description)[0]["fiberState"], 2);
    assert_eq!(
        mounts(&description)[0]["config"],
        default_tool_bash_config()
    );
    assert_eq!(
        mounts(&description)[0]["config"]["description"],
        json!(UPSTREAM_DEFAULT_DESCRIPTION)
    );
    let mut services: Vec<_> = mounts(&description)[0]["services"]
        .as_array()
        .expect("mount services")
        .iter()
        .map(|service| service.as_str().expect("service name"))
        .collect();
    services.sort_unstable();
    assert_eq!(
        services,
        ["dsh.terminals", "dsh.tools", "dsh.workingDirectory"]
    );

    let split = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-bash",
            "Run the two bash commands through the split.",
            &work,
            false,
        ),
    )
    .await?;
    assert_bash_turn(
        &split,
        &[
            "AIOS_BASH_FIRST_MARKER",
            "AIOS_BASH_SECOND_MARKER:/tmp:persistent-ok",
        ],
        FINAL_TEXT,
        false,
    );
    assert_scripted_tool_results(&split_requests, 2)?;
    let provider_calls = host.describe_provider().await?;
    assert!(
        provider_calls["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "B must observe a real terminals.spawn from A: {provider_calls}"
    );
    assert!(
        provider_calls["calls"]["dsh.terminals.startSend"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "B must observe real terminals.startSend calls from A: {provider_calls}"
    );

    // Unmounted or out-of-contract terminal methods and forged owner handles
    // are rejected by the interop capability layer before reaching B.
    let plugin_handle = host.plugin_handle();
    let signal_error = plugin_handle
        .call(
            "dsh.terminals",
            "1",
            "signal",
            json!({ "args": [Value::Null, "pty-1", "SIGINT"] }),
            CallOptions {
                timeout: Some(Duration::from_secs(10)),
                parent_request_id: None,
            },
        )
        .await
        .expect_err("terminals.signal is not in the persistent-bash mirror contract");
    assert_eq!(signal_error.code(), "permission_denied");

    let forged_agent = json!({
        "$aiosRef": {
            "kind": "handle",
            "owner": provider_snapshot.id,
            "ownerEpoch": provider_snapshot.epoch,
            "token": "forged-web-bash-agent",
            "sync": true,
        }
    });
    let before_list = host.describe_provider().await?["calls"]["dsh.terminals.list"]
        .as_u64()
        .unwrap_or(0);
    let list_error = plugin_handle
        .call(
            "dsh.terminals",
            "1",
            "list",
            json!({ "args": [forged_agent] }),
            CallOptions {
                timeout: Some(Duration::from_secs(10)),
                parent_request_id: None,
            },
        )
        .await
        .expect_err("forged agent handle must not authorize terminals.list");
    assert_eq!(list_error.code(), "permission_denied");
    let after_list = host.describe_provider().await?["calls"]["dsh.terminals.list"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(after_list, before_list);

    // Hold a genuine B terminals.startSend after B enters it (B SIGSTOPs
    // itself), then terminate B. The Web model turn must fail, A must keep its
    // PID/epoch, and native Cordis must move A's persistent-bash fiber PENDING.
    let provider_handle = host.provider_handle().await;
    let held_work = work.clone();
    let held = tokio::spawn(async move {
        run_agent(
            &provider_handle,
            run_payload(
                "web-split-stopped",
                "This bash command is interrupted.",
                &held_work,
                false,
            ),
        )
        .await
    });
    std::fs::write(&stop_before_send, "stop")?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while stop_before_send.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "B did not enter the held native terminals.startSend")?;
    assert!(process_alive(provider_snapshot.pid));
    host.stop_provider().await?;
    assert!(
        held.await?.is_err(),
        "the in-flight Web bash turn unexpectedly succeeded"
    );
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(provider_snapshot.pid));
    wait_fiber_state(&host, 0).await?;

    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.id, provider_snapshot.id);
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    assert_ne!(restarted.pid, provider_snapshot.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 2).await?;
    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-after-restart",
            "Run bash after B restarts.",
            &work,
            false,
        ),
    )
    .await?;
    assert_bash_turn(
        &after_restart,
        &[
            "AIOS_BASH_FIRST_MARKER",
            "AIOS_BASH_SECOND_MARKER:/tmp:persistent-ok",
        ],
        FINAL_TEXT,
        false,
    );
    let restarted_calls = host.describe_provider().await?;
    assert!(
        restarted_calls["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    assert!(
        restarted_calls["calls"]["dsh.terminals.startSend"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    );

    // Explicitly unmount A's component while its owner and PTY are still live
    // so native disposers cross the bridge and call terminals.kill; then
    // dispose the restarted B's Web agent(s).
    let before_kill = host.describe_provider().await?["calls"]["dsh.terminals.kill"]
        .as_u64()
        .unwrap_or(0);
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    let after_kill = host.describe_provider().await?["calls"]["dsh.terminals.kill"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        after_kill > before_kill,
        "the live Web bash PTY was not explicitly killed (before={before_kill}, after={after_kill})"
    );
    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(disposed["disposed"], json!(["web-split-after-restart"]));

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted.id).exists());
    Ok(())
}

const MANUAL_BASH_ENV_VALUE: &str = "AIOS_MANUAL_BASH_ENV_OK_20261227";
const MANUAL_BASH_FIRST_MARKER: &str = "AIOS_MANUAL_BASH_FIRST_OK_20261227";
const MANUAL_BASH_SECOND_MARKER: &str = "AIOS_MANUAL_BASH_SECOND_OK_20261227";

fn manual_bash_prompts() -> [String; 2] {
    let first_command = format!(
        "export AIOS_BASH_MANUAL_STATE='{MANUAL_BASH_ENV_VALUE}'; cd /tmp; printf '{MANUAL_BASH_FIRST_MARKER}\\n'"
    );
    let second_command = format!(
        "printf '{MANUAL_BASH_SECOND_MARKER}:%s:%s\\n' \"$PWD\" \"$AIOS_BASH_MANUAL_STATE\""
    );
    [
        format!(
            "Use the bash tool exactly once to run this exact command:\n{first_command}\nDo not call any other tool. After receiving the bash result, reply with exactly {MANUAL_BASH_FIRST_MARKER} and nothing else."
        ),
        format!(
            "Use the bash tool exactly once to run this exact command:\n{second_command}\nDo not call any other tool. After receiving the bash result, reply with the exact single output line and nothing else."
        ),
    ]
}

#[test]
fn manual_bash_overlay_uses_standin_without_driver_or_mock() -> TestResult<()> {
    let temp = tempfile::tempdir()?;
    let overlay = generate_manual_web_overlay(
        temp.path(),
        &default_dsh_root(),
        "manual-bash-overlay-test.patch.yml",
    )?;
    let yaml = std::fs::read_to_string(overlay)?;
    assert!(yaml.contains("- id: dsh-standin\n"));
    assert!(yaml.contains("- id: persistent-bash\n      name: '@deepseek-ai/dsh-tool-bash-persistent'\n      disabled: true\n"));
    assert!(yaml.contains("provider: deepseek-official"));
    assert!(!yaml.contains("mock-llm"));
    assert!(!yaml.contains("dsh-web-test-driver"));
    Ok(())
}

/// Start a persistent, browser-driven Bash split without the native Agent test driver.
/// The operator runs both prompts in one `minimal`-preset chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "interactive browser verification; requires DEEPSEEK_API_KEY and Enter"]
async fn manual_web_browser_bash_split() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-web-app/presets/minimal.patch.yml")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&work)?;

    let overlay = generate_manual_web_overlay(temp.path(), &dsh_root, "web-manual-bash.patch.yml")?;
    let overlay_yaml = std::fs::read_to_string(&overlay)?;
    assert!(!overlay_yaml.contains("mock-llm"));
    assert!(!overlay_yaml.contains("dsh-web-test-driver"));

    let requests = temp.path().join("unused-manual-requests.jsonl");
    let mut provider = web_spec(&node, &dsh_root, &overlay, &home, &work, &requests);
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    provider.pipe_stdio = true;
    let agent_spec = plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root);
    assert_eq!(
        agent_spec.env.get("DEEPSEEK_API_KEY").map(String::as_str),
        Some("unified-adapter-m0-not-a-credential")
    );

    let interop_root = temp.path().join("m");
    let host = DshHost::start_component(
        &interop_root,
        agent_spec,
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-bash-persistent"
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let _stdin = stdin;
    let mut output = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await? {
            println!("B stdout | {line}");
        }
        std::io::Result::Ok(())
    });

    let [prompt_1, prompt_2] = manual_bash_prompts();
    println!("\n=== MANUAL DSH WEB SPLIT: PERSISTENT BASH ===");
    println!(
        "A pid={} (original persistent-bash + adapter only)",
        plugin.pid
    );
    println!("B pid={} (official Web profile)", provider_snapshot.pid);
    println!("Interop directory: {}", interop_root.display());
    println!("Workspace: {}", work.display());
    println!("Preset: minimal (start a NEW chat with this preset)");
    println!("Model: deepseek-official / deepseek-flash");
    println!("\nPrompt 1 (submit first):\n{prompt_1}");
    println!(
        "\nPrompt 2 (submit in the SAME minimal-preset chat after Prompt 1 completes):\n{prompt_2}"
    );
    println!(
        "Expected second bash output line: {MANUAL_BASH_SECOND_MARKER}:/tmp:{MANUAL_BASH_ENV_VALUE}"
    );
    println!(
        "\nWait for the B stdout 'dsh web:' URL, open the complete URL including its token, and keep the minimal preset / deepseek-flash model."
    );
    println!("Press Enter here after Prompt 2 completes; do not use Ctrl+C.\n");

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
    let spawns = b["calls"]["dsh.terminals.spawn"].as_u64().unwrap_or(0);
    let sends = b["calls"]["dsh.terminals.startSend"].as_u64().unwrap_or(0);
    println!("Observed split dsh.terminals.spawn calls: {spawns}");
    println!("Observed split dsh.terminals.startSend calls: {sends}");
    println!("A mount state: {}", a["mounts"][0]["fiberState"]);

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    assert!(
        spawns >= 1,
        "expected at least one A→Rust→B terminals.spawn call, got {spawns}"
    );
    assert!(
        sends >= 2,
        "expected at least two A→Rust→B terminals.startSend calls, got {sends}"
    );
    Ok(())
}

/// Opt-in live API evidence; ordinary offline runs never require a key and the
/// real overlay never mounts mock-llm.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_and_split_bash() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker = format!("AIOS_WEB_REAL_BASH_MARKER_{}", std::process::id());
    let command = format!("printf '{marker}\\n'");
    let prompt = format!(
        "Use the bash tool exactly once to run this exact command: {command}. Do not use any other tool. After receiving the command result, reply exactly {REAL_FINAL_TEXT}."
    );
    let unused_requests = temp.path().join("unused-real-requests.jsonl");

    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        true,
        "web-real-bash-native.patch.yml",
    )?;
    assert!(
        !std::fs::read_to_string(&native_overlay)?.contains("mock-llm"),
        "real native overlay must not mount mock-llm"
    );
    let mut native_spec = web_spec(
        &node,
        &dsh_root,
        &native_overlay,
        &native_home,
        &work,
        &unused_requests,
    );
    native_spec
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    let native_root = temp.path().join("n");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let native = run_agent(
        &native_worker,
        run_payload("web-real-native-bash", &prompt, &work, true),
    )
    .await?;
    assert_bash_turn(&native, &[marker.as_str()], REAL_FINAL_TEXT, true);
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(native_disposed["disposed"], json!(["web-real-native-bash"]));
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(native_worker.id()).exists());

    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        true,
        "web-real-bash-split.patch.yml",
    )?;
    assert!(
        !std::fs::read_to_string(&split_overlay)?.contains("mock-llm"),
        "real split overlay must not mount mock-llm"
    );
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &unused_requests,
    );
    provider
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    let split_root = temp.path().join("s");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-bash-persistent"
    );

    let first = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-bash", &prompt, &work, true),
    )
    .await?;
    assert_bash_turn(&first, &[marker.as_str()], REAL_FINAL_TEXT, true);
    assert!(
        host.describe_provider().await?["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(provider.pid));
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, provider.epoch + 1);
    assert_ne!(restarted.pid, provider.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 2).await?;
    let second = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-bash-restarted", &prompt, &work, true),
    )
    .await?;
    assert_bash_turn(&second, &[marker.as_str()], REAL_FINAL_TEXT, true);
    assert!(
        host.describe_provider().await?["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    let before_kill = host.describe_provider().await?["calls"]["dsh.terminals.kill"]
        .as_u64()
        .unwrap_or(0);
    host.unmount_plugin().await?;
    let after_kill = host.describe_provider().await?["calls"]["dsh.terminals.kill"]
        .as_u64()
        .unwrap_or(0);
    assert!(after_kill > before_kill);
    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        disposed["disposed"],
        json!(["web-real-split-bash-restarted"])
    );

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted.id).exists());
    Ok(())
}

fn bash_rule(tag: &str, commands: &[String]) -> Value {
    json!({
        "when": tag,
        "calls": commands.iter().map(|command| json!({
            "name": "bash",
            "arguments": { "command": command },
        })).collect::<Vec<_>>(),
        "finalText": FINAL_TEXT,
    })
}

fn tool_result_data(result: &Value) -> Vec<Value> {
    events_of_kind(
        result["events"].as_array().expect("events array"),
        "tool/result",
    )
    .into_iter()
    .map(|event| event["data"].clone())
    .collect()
}

fn tool_data_text(data: &Value) -> String {
    let mut text = String::new();
    if let Some(blocks) = data["message"]["content"].as_array() {
        for block in blocks {
            if block["type"] == "text" {
                text.push_str(block["text"].as_str().unwrap_or_default());
            }
        }
    }
    text
}

fn exit0_body(text: &str) -> &str {
    text.strip_suffix("\n[Command finished with exit code 0]")
        .unwrap_or_else(|| panic!("missing exit 0 trailer: {text}"))
}

fn normalize_pty_text(text: &str) -> String {
    text.replace("\ndsh> \n", "\n")
        .replace("\ndsh> \r\n", "\r\n")
        // PTY flush timing may leave one presentation-only blank line before
        // the native timeout trailer. Business output is checked separately.
        .replace(
            "\n\n[Command timed out or OOM]",
            "\n[Command timed out or OOM]",
        )
}

async fn spawn_count(host: &DshHost) -> TestResult<u64> {
    Ok(
        host.describe_provider().await?["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0),
    )
}

struct RuleWorkerOptions<'a> {
    name: &'a str,
    bash_config: Option<&'a Value>,
    rules: &'a Value,
    scrollback_lines: Option<u64>,
}

async fn start_native_rule_worker(
    root: &Path,
    node: &Path,
    dsh_root: &Path,
    work: &Path,
    temp: &Path,
    options: &RuleWorkerOptions<'_>,
) -> TestResult<(Interop, WorkerHandle)> {
    let name = options.name;
    let home = temp.join(format!("{name}-home"));
    std::fs::create_dir(&home)?;
    let requests = temp.join(format!("{name}-requests.jsonl"));
    let overlay = generate_web_overlay_custom(
        temp,
        dsh_root,
        true,
        false,
        &format!("{name}.patch.yml"),
        &BashOverlayCustom {
            native_bash_config: options.bash_config,
            mock_rules: Some(options.rules),
            scrollback_lines: options.scrollback_lines,
        },
    )?;
    let mut spec = web_spec(node, dsh_root, &overlay, &home, work, &requests);
    spec.env.insert(
        "AIOS_DSH_MOCK_BASH_RULES".into(),
        serde_json::to_string(options.rules)?,
    );
    start_native_web(root, spec).await
}

async fn start_split_rule_host(
    root: &Path,
    node: &Path,
    dsh_root: &Path,
    work: &Path,
    temp: &Path,
    options: &RuleWorkerOptions<'_>,
) -> TestResult<DshHost> {
    let name = options.name;
    let home = temp.join(format!("{name}-home"));
    std::fs::create_dir(&home)?;
    let requests = temp.join(format!("{name}-requests.jsonl"));
    let overlay = generate_web_overlay_custom(
        temp,
        dsh_root,
        false,
        false,
        &format!("{name}.patch.yml"),
        &BashOverlayCustom {
            native_bash_config: None,
            mock_rules: Some(options.rules),
            scrollback_lines: options.scrollback_lines,
        },
    )?;
    let mut provider = web_spec(node, dsh_root, &overlay, &home, work, &requests);
    provider.env.insert(
        "AIOS_DSH_MOCK_BASH_RULES".into(),
        serde_json::to_string(options.rules)?,
    );
    let plugin = plugin_worker_spec(node, &manifest_path("node/worker.mjs"), work, dsh_root);
    match options.bash_config.cloned() {
        Some(config) => {
            DshHost::start_component_configured(
                root,
                plugin,
                provider,
                SplitComponent::ToolBashPersistent,
                config,
            )
            .await
        }
        None => {
            DshHost::start_component(root, plugin, provider, SplitComponent::ToolBashPersistent)
                .await
        }
    }
}

const TAG_BLANK: &str = "AIOS_TAG_BLANK_Q7";
const TAG_TRAILERS: &str = "AIOS_TAG_TRAILERS_Q7";
const TAG_EXIT4: &str = "AIOS_TAG_EXIT4_Q7";
const TAG_AFTER_EXIT4: &str = "AIOS_TAG_AFTER_EXIT4_Q7";
const TAG_SIGKILL: &str = "AIOS_TAG_SIGKILL_Q7";
const TAG_AFTER_KILL: &str = "AIOS_TAG_AFTER_KILL_Q7";
const TAG_CLIP_EXACT: &str = "AIOS_TAG_CLIP_EXACT_Q7";
const TAG_CLIP_OVER: &str = "AIOS_TAG_CLIP_OVER_Q7";
const TAG_MULTI_PAGE: &str = "AIOS_TAG_MULTI_PAGE_Q7";
const TAG_OWNER_A: &str = "AIOS_TAG_OWNER_A_Q7";
const TAG_OWNER_B: &str = "AIOS_TAG_OWNER_B_Q7";

fn default_contract_rules(work: &Path) -> Vec<Value> {
    vec![
        bash_rule(TAG_BLANK, &["  \t ".to_owned()]),
        bash_rule(
            TAG_TRAILERS,
            &[
                "printf 'TRAILER_ZERO\\n'".to_owned(),
                "printf 'TRAILER_SEVEN\\n'; sh -c 'exit 7'".to_owned(),
            ],
        ),
        bash_rule(
            TAG_EXIT4,
            &["export AIOS_EXIT4_ENV=STALE; cd /tmp; printf 'EXIT4_PRE\\n'; exit 4".to_owned()],
        ),
        bash_rule(
            TAG_AFTER_EXIT4,
            &[
                "printf 'FRESH_AFTER_EXIT4:%s:%s\\n' \"$PWD\" \"${AIOS_EXIT4_ENV-unset}\""
                    .to_owned(),
            ],
        ),
        bash_rule(
            TAG_SIGKILL,
            &[
                "export AIOS_KILL_ENV=STALE; cd /tmp; printf 'KILL_PRE\\n'; kill -KILL $$"
                    .to_owned(),
            ],
        ),
        bash_rule(
            TAG_AFTER_KILL,
            &["printf 'FRESH_AFTER_KILL:%s:%s\\n' \"$PWD\" \"${AIOS_KILL_ENV-unset}\"".to_owned()],
        ),
        bash_rule(TAG_CLIP_EXACT, &["printf 'A%.0s' {1..16000}".to_owned()]),
        bash_rule(TAG_CLIP_OVER, &["printf 'A%.0s' {1..16001}".to_owned()]),
        bash_rule(TAG_MULTI_PAGE, &["seq 1 1600".to_owned()]),
        bash_rule(
            TAG_OWNER_A,
            &[
                "export AIOS_OWNER=ALPHA; cd /tmp; sleep 0.4".to_owned(),
                "printf 'OWNER_A:%s:%s\\n' \"$AIOS_OWNER\" \"$PWD\"".to_owned(),
            ],
        ),
        bash_rule(
            TAG_OWNER_B,
            &[
                format!(
                    "export AIOS_OWNER=BETA; cd {}; sleep 0.4",
                    work.join("owner-b").display()
                ),
                "printf 'OWNER_B:%s:%s\\n' \"$AIOS_OWNER\" \"$PWD\"".to_owned(),
            ],
        ),
    ]
}

/// Run the same default-config sequence on one worker; return per-turn tool result `data` values.
async fn run_default_contract_suite(
    worker: &WorkerHandle,
    work: &Path,
    prefix: &str,
    host: Option<&DshHost>,
) -> TestResult<Vec<Vec<Value>>> {
    let tools = describe_agents(worker).await?;
    assert_eq!(
        tools["bashTool"]["description"],
        json!(UPSTREAM_DEFAULT_DESCRIPTION)
    );
    assert_eq!(
        tools["bashTool"]["presentCard"],
        json!({ "card": "terminal", "title": PRESENT_SAMPLE_COMMAND })
    );

    let session = format!("{prefix}-main");
    let tags = [
        TAG_BLANK,
        TAG_TRAILERS,
        TAG_EXIT4,
        TAG_AFTER_EXIT4,
        TAG_SIGKILL,
        TAG_AFTER_KILL,
        TAG_CLIP_EXACT,
        TAG_CLIP_OVER,
        TAG_MULTI_PAGE,
    ];
    let spawns_before = match host {
        Some(host) => Some(spawn_count(host).await?),
        None => None,
    };
    let mut turns = Vec::new();
    for tag in tags {
        let result = run_agent(
            worker,
            run_payload(&session, &format!("{tag}: execute"), work, false),
        )
        .await
        .unwrap_or_else(|error| panic!("turn {tag} failed on {prefix}: {error}"));
        let events = result["events"].as_array().expect("events array");
        assert!(
            assistant_text(events).contains(FINAL_TEXT),
            "turn {tag} missing final assistant text"
        );
        turns.push(tool_result_data(&result));
    }

    // Turn 0: blank command is rejected as INVALID_ARGS before any PTY work.
    let blank = &turns[0];
    assert_eq!(blank.len(), 1);
    assert_eq!(blank[0]["message"]["isError"], true);
    assert!(tool_data_text(&blank[0]).contains("command must be a non-empty string"));
    if host.is_none() {
        assert_eq!(
            blank[0]["error"],
            json!({ "name": "ToolArgsError", "code": "INVALID_ARGS" })
        );
    }

    // Turn 1: exit 0 and nonzero status trailers are plain successful tool results.
    let trailers = &turns[1];
    assert_eq!(trailers.len(), 2);
    for data in trailers {
        assert_eq!(data["message"]["isError"], false);
        assert_eq!(data["error"], Value::Null);
    }
    assert_eq!(exit0_body(&tool_data_text(&trailers[0])), "TRAILER_ZERO");
    assert_eq!(
        tool_data_text(&trailers[1]),
        "TRAILER_SEVEN\n[Command finished with exit code 7]"
    );

    // Turn 2/3: `exit 4` reports shell exit and reset; next call has fresh cwd/env.
    let exit4_text = tool_data_text(&turns[2][0]);
    assert_eq!(turns[2][0]["message"]["isError"], false);
    assert!(exit4_text.contains("EXIT4_PRE"), "{exit4_text}");
    assert!(
        exit4_text.contains("[shell exited: code 4]"),
        "{exit4_text}"
    );
    assert!(exit4_text.contains(SHELL_RESET_NOTE), "{exit4_text}");
    let after_exit4 = tool_data_text(&turns[3][0]);
    assert_eq!(
        exit0_body(&after_exit4),
        format!("FRESH_AFTER_EXIT4:{}:unset", work.display())
    );

    // Turn 4/5: SIGKILL death reports the host's native termination status and
    // resets the shell; the next call gets a fresh shell. Linux DSH reports an
    // exit code (128 + signal) on the fallback containment path and the signal
    // name when the terminal runs inside a user-systemd scope.
    let kill_text = tool_data_text(&turns[4][0]);
    assert_eq!(turns[4][0]["message"]["isError"], false);
    assert!(kill_text.contains("KILL_PRE"), "{kill_text}");
    let kill_statuses = [
        "[shell killed by signal: SIGKILL]",
        "[shell exited: code 137]",
    ];
    assert_eq!(
        kill_statuses
            .iter()
            .filter(|status| kill_text.contains(**status))
            .count(),
        1,
        "expected exactly one native SIGKILL termination status: {kill_text}"
    );
    assert!(kill_text.contains(SHELL_RESET_NOTE), "{kill_text}");
    let after_kill = tool_data_text(&turns[5][0]);
    assert_eq!(
        exit0_body(&after_kill),
        format!("FRESH_AFTER_KILL:{}:unset", work.display())
    );

    // Turn 6/7: default 16,000-char boundary and clipped output.
    assert_eq!(
        exit0_body(&tool_data_text(&turns[6][0])),
        "A".repeat(16_000)
    );
    assert_eq!(
        exit0_body(&tool_data_text(&turns[7][0])),
        format!("{}{TRUNCATED_NOTE}", "A".repeat(16_000))
    );

    // Turn 8: multi-page scrollback (> 1,000 lines) is reassembled without lost-start clipping.
    let multi_page = tool_data_text(&turns[8][0]);
    assert!(!multi_page.contains("<response clipped>"), "{multi_page}");
    let lines: Vec<_> = exit0_body(&multi_page)
        .split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    assert_eq!(lines.len(), 1600);
    assert_eq!(lines.first().copied(), Some("1"));
    assert_eq!(lines.last().copied(), Some("1600"));

    if let (Some(host), Some(before)) = (host, spawns_before) {
        let after = spawn_count(host).await?;
        assert!(
            after >= before + 3,
            "expected fresh PTYs after exit 4, SIGKILL, and resets (before={before}, after={after})"
        );
    }

    // Independent Agents run concurrently on isolated owner shells.
    let subdir = work.join("owner-b");
    std::fs::create_dir_all(&subdir)?;
    let worker_a = worker.clone();
    let worker_b = worker.clone();
    let work_a = work.to_path_buf();
    let work_b = work.to_path_buf();
    let session_a = format!("{prefix}-owner-a");
    let session_b = format!("{prefix}-owner-b");
    let (result_a, result_b) = tokio::join!(
        async move {
            run_agent(
                &worker_a,
                run_payload(&session_a, &format!("{TAG_OWNER_A}: go"), &work_a, false),
            )
            .await
        },
        async move {
            run_agent(
                &worker_b,
                run_payload(&session_b, &format!("{TAG_OWNER_B}: go"), &work_b, false),
            )
            .await
        },
    );
    let result_a = result_a?;
    let result_b = result_b?;
    let a_data = tool_result_data(&result_a);
    let b_data = tool_result_data(&result_b);
    assert_eq!(a_data.len(), 2);
    assert_eq!(b_data.len(), 2);
    let a_last = tool_data_text(&a_data[1]);
    let b_last = tool_data_text(&b_data[1]);
    assert_eq!(exit0_body(&a_last), "OWNER_A:ALPHA:/tmp");
    assert_eq!(
        exit0_body(&b_last),
        format!("OWNER_B:BETA:{}", work.join("owner-b").display())
    );

    Ok(turns)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_bash_default_contract_and_native_parity() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir_all(work.join("owner-b"))?;
    let rules = Value::Array(default_contract_rules(&work));

    let native_root = temp.path().join("n");
    let (native_interop, native_worker) = start_native_rule_worker(
        &native_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "native-contract",
            bash_config: None,
            rules: &rules,
            scrollback_lines: None,
        },
    )
    .await?;
    let native_pid = native_worker.pid();
    let native_turns = run_default_contract_suite(&native_worker, &work, "native", None).await?;
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));

    let split_root = temp.path().join("s");
    let host = start_split_rule_host(
        &split_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "split-contract",
            bash_config: None,
            rules: &rules,
            scrollback_lines: None,
        },
    )
    .await?;
    let plugin = host.plugin_worker();
    let description = host.describe_plugin().await?;
    assert_eq!(
        mounts(&description)[0]["config"],
        default_tool_bash_config()
    );
    assert_eq!(
        mounts(&description)[0]["config"]["description"],
        json!(UPSTREAM_DEFAULT_DESCRIPTION)
    );

    let split_turns =
        run_default_contract_suite(&host.provider_handle().await, &work, "split", Some(&host))
            .await?;
    assert_eq!(
        native_turns.len(),
        split_turns.len(),
        "native and split turn counts must match"
    );
    for (index, (native_turn, split_turn)) in native_turns.iter().zip(&split_turns).enumerate() {
        let native_texts: Vec<_> = native_turn.iter().map(tool_data_text).collect();
        let split_texts: Vec<_> = split_turn.iter().map(tool_data_text).collect();
        assert_eq!(
            native_texts, split_texts,
            "turn {index} bash output text diverged between native and split"
        );
    }

    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!split_root.join(&plugin.id).exists());
    Ok(())
}

const TAG_SURROGATE_EXACT: &str = "AIOS_TAG_SURROGATE_EXACT_M4";
const TAG_SURROGATE_HIGH: &str = "AIOS_TAG_SURROGATE_HIGH_M4";
const TAG_SURROGATE_FULL: &str = "AIOS_TAG_SURROGATE_FULL_M4";
const TAG_TIMEOUT: &str = "AIOS_TAG_TIMEOUT_M4";
const TAG_AFTER_TIMEOUT: &str = "AIOS_TAG_AFTER_TIMEOUT_M4";
const TAG_CANCEL: &str = "AIOS_TAG_CANCEL_M4";
const TAG_AFTER_CANCEL: &str = "AIOS_TAG_AFTER_CANCEL_M4";
const TAG_AFTER_REPLAY: &str = "AIOS_TAG_AFTER_REPLAY_M4";

fn configured_rules(cancel_flag: &Path) -> Vec<Value> {
    let flag = cancel_flag.display().to_string();
    assert!(
        !flag.contains('\''),
        "cancel flag path must not contain quotes"
    );
    vec![
        bash_rule(TAG_SURROGATE_EXACT, &["printf 'A%.0s' {1..100}".to_owned()]),
        bash_rule(
            TAG_SURROGATE_HIGH,
            &["printf 'A%.0s' {1..99}; printf '😀B'".to_owned()],
        ),
        bash_rule(
            TAG_SURROGATE_FULL,
            &["printf 'A%.0s' {1..98}; printf '😀B'".to_owned()],
        ),
        bash_rule(
            TAG_TIMEOUT,
            &[
                "export AIOS_TIMEOUT_ENV=STALE; cd /tmp; printf 'TIMEOUT_PART\\n'; sleep 30"
                    .to_owned(),
            ],
        ),
        bash_rule(
            TAG_AFTER_TIMEOUT,
            &[
                "printf 'CLEAN_AFTER_TIMEOUT:%s:%s\\n' \"$PWD\" \"${AIOS_TIMEOUT_ENV-unset}\""
                    .to_owned(),
            ],
        ),
        bash_rule(
            TAG_CANCEL,
            &[format!(
                "export AIOS_CANCEL_ENV=STALE; cd /tmp; touch '{flag}'; sleep 30"
            )],
        ),
        bash_rule(
            TAG_AFTER_CANCEL,
            &["printf 'AFTER_CANCEL:%s:%s\\n' \"$PWD\" \"${AIOS_CANCEL_ENV-unset}\"".to_owned()],
        ),
        bash_rule(TAG_AFTER_REPLAY, &["printf 'REPLAY_OK\\n'".to_owned()]),
    ]
}

async fn run_configured_prefix(
    worker: &WorkerHandle,
    work: &Path,
    session: &str,
) -> TestResult<Vec<Vec<Value>>> {
    let tags = [
        TAG_SURROGATE_EXACT,
        TAG_SURROGATE_HIGH,
        TAG_SURROGATE_FULL,
        TAG_TIMEOUT,
        TAG_AFTER_TIMEOUT,
    ];
    let mut turns = Vec::new();
    for tag in tags {
        let result = run_agent(
            worker,
            run_payload(session, &format!("{tag}: execute"), work, false),
        )
        .await
        .map_err(|error| format!("turn {tag} failed: {error}"))?;
        turns.push(tool_result_data(&result));
    }
    Ok(turns)
}

fn assert_configured_prefix(turns: &[Vec<Value>], work: &Path) {
    assert_eq!(exit0_body(&tool_data_text(&turns[0][0])), "A".repeat(100));
    assert_eq!(
        exit0_body(&tool_data_text(&turns[1][0])),
        format!("{}{TRUNCATED_NOTE}", "A".repeat(99))
    );
    assert_eq!(
        exit0_body(&tool_data_text(&turns[2][0])),
        format!("{}😀{TRUNCATED_NOTE}", "A".repeat(98))
    );
    for turn in turns.iter().take(3).cloned() {
        assert_eq!(turn[0]["message"]["isError"], false);
        assert_eq!(turn[0]["error"], Value::Null);
    }

    let timeout_text = tool_data_text(&turns[3][0]);
    assert_eq!(turns[3][0]["message"]["isError"], false);
    assert!(
        timeout_text.contains(
            "Your command timed out after 5 seconds or experienced an OOM error. Below is partial output:"
        ),
        "{timeout_text}"
    );
    assert!(timeout_text.contains("TIMEOUT_PART"), "{timeout_text}");
    assert!(
        timeout_text.contains("[Command timed out or OOM]"),
        "{timeout_text}"
    );
    assert!(timeout_text.contains(SHELL_RESET_NOTE), "{timeout_text}");

    let after_timeout = tool_data_text(&turns[4][0]);
    assert_eq!(
        exit0_body(&after_timeout),
        format!("CLEAN_AFTER_TIMEOUT:{}:unset", work.display())
    );
}

async fn run_and_assert_cancel(
    worker: &WorkerHandle,
    work: &Path,
    session: &str,
    flag: &Path,
) -> TestResult<Vec<Value>> {
    if flag.exists() {
        std::fs::remove_file(flag)?;
    }
    let run_worker = worker.clone();
    let run_work = work.to_path_buf();
    let session_id = session.to_owned();
    let started = std::time::Instant::now();
    let mut handle = tokio::spawn(async move {
        run_agent(
            &run_worker,
            run_payload(&session_id, &format!("{TAG_CANCEL}: run"), &run_work, false),
        )
        .await
    });
    if tokio::time::timeout(Duration::from_secs(15), async {
        while !flag.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_err()
    {
        let _ = cancel_agent(worker, session).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), &mut handle).await;
        return Err(format!("bash command did not create cancel marker {flag:?}").into());
    }

    let cancel = cancel_agent(worker, session).await?;
    assert_eq!(cancel["cancelled"], true);
    let result = tokio::time::timeout(Duration::from_secs(20), &mut handle)
        .await
        .map_err(|_| "cancelled bash run did not settle within 20 seconds")???;
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "sleep 30 was not interrupted by caller cancel"
    );

    let data = tool_result_data(&result);
    assert_eq!(data.len(), 1);
    assert_eq!(data[0]["message"]["isError"], true);
    assert_eq!(
        data[0]["error"],
        json!({ "name": "AbortError", "code": "ABORTED" }),
        "caller cancel must preserve ABORTED tool result identity"
    );

    let after = run_agent(
        worker,
        run_payload(session, &format!("{TAG_AFTER_CANCEL}: clean"), work, false),
    )
    .await?;
    let after_data = tool_result_data(&after);
    assert_eq!(after_data.len(), 1);
    assert_eq!(
        exit0_body(&tool_data_text(&after_data[0])),
        format!("AFTER_CANCEL:{}:unset", work.display()),
        "next command after cancel must use a fresh shell with fresh cwd/env"
    );
    Ok(data)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_bash_configured_clip_timeout_and_replay() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let custom = json!({
        "backendType": "shell",
        "timeoutMs": 5000,
        "maxOutputChars": 100,
        "description": "Custom persistent bash for AIOS parity",
    });
    let native_rules = Value::Array(configured_rules(&temp.path().join("unused-native.flag")));
    let native_root = temp.path().join("n");
    let (native_interop, native_worker) = start_native_rule_worker(
        &native_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "native-configured",
            bash_config: Some(&custom),
            rules: &native_rules,
            scrollback_lines: None,
        },
    )
    .await?;
    let native_tools = describe_agents(&native_worker).await?;
    assert_eq!(
        native_tools["bashTool"]["description"],
        custom["description"]
    );
    let native_turns =
        run_configured_prefix(&native_worker, &work, "web-native-configured").await?;
    assert_configured_prefix(&native_turns, &work);
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;

    let split_rules = Value::Array(configured_rules(&temp.path().join("unused-split.flag")));
    let split_root = temp.path().join("s");
    let host = start_split_rule_host(
        &split_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "split-configured",
            bash_config: Some(&custom),
            rules: &split_rules,
            scrollback_lines: None,
        },
    )
    .await?;
    let plugin = host.plugin_worker();
    let description = host.describe_plugin().await?;
    assert_eq!(mounts(&description)[0]["config"], custom);
    let split_agents = describe_agents(&host.provider_handle().await).await?;
    assert_eq!(
        split_agents["bashTool"]["description"],
        custom["description"]
    );

    let split_turns =
        run_configured_prefix(&host.provider_handle().await, &work, "web-split-configured").await?;
    assert_configured_prefix(&split_turns, &work);
    let native_texts: Vec<Vec<_>> = native_turns
        .iter()
        .map(|t| {
            t.iter()
                .map(|data| normalize_pty_text(&tool_data_text(data)).to_owned())
                .collect()
        })
        .collect();
    let split_texts: Vec<Vec<_>> = split_turns
        .iter()
        .map(|t| {
            t.iter()
                .map(|data| normalize_pty_text(&tool_data_text(data)).to_owned())
                .collect()
        })
        .collect();
    assert_eq!(
        native_texts, split_texts,
        "configured native/split outputs diverged"
    );

    // Unmount + explicit remount replays the host's stored custom config.
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    let remounted = host.mount_plugin().await?;
    assert_eq!(remounted["config"], custom);
    assert_eq!(remounted["fiberState"], 2);
    let replayed = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-configured",
            &format!("{TAG_AFTER_REPLAY}: replay"),
            &work,
            false,
        ),
    )
    .await?;
    let replay_data = tool_result_data(&replayed);
    assert_eq!(replay_data.len(), 1);
    assert_eq!(exit0_body(&tool_data_text(&replay_data[0])), "REPLAY_OK");

    host.unmount_plugin().await?;
    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_bash_lost_start_marker_and_terminal_error_domain() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;

    // 1. Scrollback smaller than output drops the start marker; output stays bounded and marked lost.
    let big_clip = json!({
        "backendType": "shell",
        "timeoutMs": 300000,
        "maxOutputChars": 100000,
        "description": UPSTREAM_DEFAULT_DESCRIPTION,
    });
    let tag_lost = "AIOS_TAG_LOST_SCROLL_L8";
    let rules_lost = Value::Array(vec![bash_rule(tag_lost, &["seq 1 4000".to_owned()])]);

    let native_root = temp.path().join("ln");
    let (native_interop, native_worker) = start_native_rule_worker(
        &native_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "lost-native",
            bash_config: Some(&big_clip),
            rules: &rules_lost,
            scrollback_lines: Some(1500),
        },
    )
    .await?;
    let native_turn = run_agent(
        &native_worker,
        run_payload("lost-native-session", tag_lost, &work, false),
    )
    .await?;
    let native_data = tool_result_data(&native_turn);
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;

    let split_root = temp.path().join("ls");
    let host = start_split_rule_host(
        &split_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "lost-split",
            bash_config: Some(&big_clip),
            rules: &rules_lost,
            scrollback_lines: Some(1500),
        },
    )
    .await?;
    let reads_before = host.describe_provider().await?["calls"]["dsh.terminals.read"]
        .as_u64()
        .unwrap_or(0);
    let split_turn = run_agent(
        &host.provider_handle().await,
        run_payload("lost-split-session", tag_lost, &work, false),
    )
    .await?;
    let split_data = tool_result_data(&split_turn);
    let reads_after = host.describe_provider().await?["calls"]["dsh.terminals.read"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        reads_after > reads_before + 1,
        "multi-page scrollback must issue additional terminal.read calls"
    );

    for data in [&native_data[0], &split_data[0]] {
        assert_eq!(data["message"]["isError"], false);
        let text = tool_data_text(data);
        assert!(
            text.starts_with(LOST_PREFIX_NOTE),
            "missing lost-prefix note: {text}"
        );
        assert!(
            text.contains(TRUNCATED_NOTE),
            "incomplete output must append truncation note: {text}"
        );
    }
    let native_text = tool_data_text(&native_data[0]);
    let split_text = tool_data_text(&split_data[0]);
    assert_eq!(
        native_text, split_text,
        "lost-start output diverged between native and split"
    );
    let suffix = format!("{TRUNCATED_NOTE}\n[Command finished with exit code 0]");
    let middle = split_text
        .strip_prefix(LOST_PREFIX_NOTE)
        .expect("prefix checked")
        .strip_suffix(&suffix)
        .unwrap_or_else(|| panic!("incomplete output suffix structure: {split_text}"));
    let retained_lines: Vec<_> = middle
        .split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| line.parse::<u64>().is_ok())
        .collect();
    assert_eq!(retained_lines.last().copied(), Some("4000"));
    let first_retained: u64 = retained_lines[0]
        .parse()
        .expect("numeric first retained line");
    assert!(
        first_retained > 1,
        "start of command output must have been dropped"
    );

    host.unmount_plugin().await?;
    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;

    // 2. Unregistered backend type surfaces upstream TerminalError domain code NO_BACKEND on both sides.
    let bad_backend = json!({
        "backendType": "unified-adapter-missing-pty-backend",
        "timeoutMs": 300000,
        "maxOutputChars": 16000,
        "description": UPSTREAM_DEFAULT_DESCRIPTION,
    });
    let tag_no_backend = "AIOS_TAG_NO_BACKEND_L8";
    let rules_backend = Value::Array(vec![bash_rule(
        tag_no_backend,
        &["printf 'MUST_NOT_RUN\\n'".to_owned()],
    )]);
    let native_backend_root = temp.path().join("bn");
    let (backend_native_interop, backend_native_worker) = start_native_rule_worker(
        &native_backend_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "backend-native",
            bash_config: Some(&bad_backend),
            rules: &rules_backend,
            scrollback_lines: None,
        },
    )
    .await?;
    let native_err_turn = run_agent(
        &backend_native_worker,
        run_payload("backend-native-session", tag_no_backend, &work, false),
    )
    .await?;
    let native_err_data = tool_result_data(&native_err_turn);
    dispose_agents(&backend_native_worker).await?;
    backend_native_interop.shutdown().await?;

    let split_backend_root = temp.path().join("bs");
    let backend_host = start_split_rule_host(
        &split_backend_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "backend-split",
            bash_config: Some(&bad_backend),
            rules: &rules_backend,
            scrollback_lines: None,
        },
    )
    .await?;
    let split_err_turn = run_agent(
        &backend_host.provider_handle().await,
        run_payload("backend-split-session", tag_no_backend, &work, false),
    )
    .await?;
    let split_err_data = tool_result_data(&split_err_turn);
    for data in [&native_err_data[0], &split_err_data[0]] {
        assert_eq!(data["message"]["isError"], true);
        assert_eq!(
            data["error"],
            json!({ "name": "TerminalError", "code": "NO_BACKEND" }),
            "TerminalError domain code must survive: {data}"
        );
        assert!(
            tool_data_text(data)
                .contains("no PTY backend registered for \"unified-adapter-missing-pty-backend\""),
            "unexpected TerminalError message: {}",
            tool_data_text(data)
        );
        assert!(
            !tool_data_text(data).contains("MUST_NOT_RUN\n["),
            "command must not run"
        );
    }
    assert_eq!(
        backend_host.describe_plugin().await?["mounts"][0]["fiberState"],
        2,
        "domain TerminalError must not fail A's mounted fiber"
    );

    backend_host.unmount_plugin().await?;
    dispose_agents(&backend_host.provider_handle().await).await?;
    backend_host.stop_provider().await?;
    backend_host.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_bash_caller_cancel_and_fresh_shell_parity() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let custom = json!({
        "backendType": "shell",
        "timeoutMs": 60000,
        "maxOutputChars": 8000,
        "description": "Cancel parity persistent bash",
    });
    let native_flag = work.join("native-cancel.flag");
    let native_rules = Value::Array(configured_rules(&native_flag));
    let native_root = temp.path().join("cn");
    let (native_interop, native_worker) = start_native_rule_worker(
        &native_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "cancel-native",
            bash_config: Some(&custom),
            rules: &native_rules,
            scrollback_lines: None,
        },
    )
    .await?;
    let native_tools = describe_agents(&native_worker).await?;
    assert_eq!(
        native_tools["bashTool"]["description"],
        custom["description"]
    );
    let native_cancel =
        run_and_assert_cancel(&native_worker, &work, "web-native-cancel", &native_flag).await?;
    assert_eq!(
        tool_data_text(&native_cancel[0]),
        "Error: tool call aborted"
    );
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;

    let split_flag = work.join("split-cancel.flag");
    let split_rules = Value::Array(configured_rules(&split_flag));
    let split_root = temp.path().join("cs");
    let host = start_split_rule_host(
        &split_root,
        &node,
        &dsh_root,
        &work,
        temp.path(),
        &RuleWorkerOptions {
            name: "cancel-split",
            bash_config: Some(&custom),
            rules: &split_rules,
            scrollback_lines: None,
        },
    )
    .await?;
    let plugin = host.plugin_worker();
    assert_eq!(host.describe_plugin().await?["mounts"][0]["config"], custom);
    let spawns_before = spawn_count(&host).await?;
    let split_cancel = run_and_assert_cancel(
        &host.provider_handle().await,
        &work,
        "web-split-cancel",
        &split_flag,
    )
    .await?;
    assert_eq!(
        tool_data_text(&split_cancel[0]),
        tool_data_text(&native_cancel[0])
    );
    assert_eq!(split_cancel[0]["error"], native_cancel[0]["error"]);
    let spawns_after = spawn_count(&host).await?;
    assert!(
        spawns_after > spawns_before,
        "caller cancel must reset the cancelled shell PTY and spawn a fresh shell for next command (before={spawns_before}, after={spawns_after})"
    );
    assert_eq!(
        host.describe_plugin().await?["mounts"][0]["fiberState"],
        2,
        "caller cancel must not fail A's mounted fiber"
    );

    host.unmount_plugin().await?;
    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    Ok(())
}
