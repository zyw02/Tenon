//! Root-registration comparison for original `@deepseek-ai/dsh-tool-skill` in A
//! against native B's Web Agent, native SkillRegistry and native skill-filesystem.
//! Root comparison only: standard preset keeps native skill-filesystem and only
//! its `tool-skill` row moves to a root row (native enabled, split disabled).

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshHost, SplitComponent, TOOL_SKILL_MOUNT_ID, WEB_AGENT_TEST_CONTRACT,
    WebProviderWorkerOptions,
    contracts::{TOOL_SKILL_CONTRACTS, WORKER_MOUNT_CONTRACT},
    default_dsh_root, default_tool_skill_config, plugin_worker_spec, tool_skill_mount_payload,
    web_agent_test_contract, web_provider_worker_spec, worker_lifecycle_contract,
};
use unified_adapter_interop::{CallOptions, Interop, WorkerHandle, WorkerSpec};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const FINAL_TEXT: &str = "AIOS_DSH_WEB_SKILL_FINAL_4D81E2";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_SKILL_LOADER_DONE";
const ALPHA_SKILL: &str = "alpha-skill";
const ALPHA_BODY_MARKER: &str = "ALPHA_SKILL_BODY_MARKER_5C9A";
const USER_ONLY_SKILL: &str = "user-only-skill";
const USER_ONLY_BODY_MARKER: &str = "USER_ONLY_SKILL_BODY_MARKER_3B7F";
const EXCLUDED_SKILL: &str = "excluded-skill";
const EXCLUDED_BODY_MARKER: &str = "EXCLUDED_SKILL_BODY_MARKER_8A31D4";
const EXCLUDED_DESCRIPTION: &str = "Excluded skill description stays complete in native registry";
const WS_SKILL: &str = "whitespace-skill";
const WS_DESCRIPTION: &str = "  Alpha\tinternal\n  spacing   and trailing tail 0123456789abcdef  ";
const CONFIG_MAX_LENGTH: usize = 24;
const RUN_TIMEOUT: Duration = Duration::from_secs(180);

struct KillOnDrop(Vec<u32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for pid in self.0.drain(..) {
            let _ = Command::new("kill")
                .args(["-9", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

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

fn process_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    stat.get(close + 2..)?.chars().next()
}

fn call_options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

fn standard_preset_without_tool_skill(dsh_root: &Path) -> TestResult<String> {
    let source = std::fs::read_to_string(
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml"),
    )?;
    let selected = "          - id: tool-skill\n            name: '@deepseek-ai/dsh-tool-skill'\n";
    assert_eq!(
        source.matches(selected).count(),
        1,
        "pinned standard preset must have exactly one preset tool-skill row"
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
        patch.push_str(
            line.strip_prefix("    ")
                .ok_or("standard preset insert row lost its indentation")?,
        );
        patch.push('\n');
    }
    assert!(patch.starts_with("- id: preset-standard\n"));
    assert!(!patch.contains("- id: tool-skill\n"));
    assert!(!patch.contains("@deepseek-ai/dsh-tool-skill"));
    assert!(
        patch.contains("- id: skill-filesystem\n"),
        "native preset skill-filesystem provider stays in B"
    );
    assert!(patch.contains("- id: tool-fs\n"));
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

fn skill_mock_rules() -> Value {
    json!([
        {
            "when": "TURN_LOAD_ALPHA",
            "calls": [{ "name": "skill", "arguments": { "name": ALPHA_SKILL } }],
            "finalText": FINAL_TEXT
        },
        {
            "when": "TURN_UNKNOWN_SKILL",
            "calls": [{ "name": "skill", "arguments": { "name": "missing-skill" } }],
            "finalText": FINAL_TEXT
        },
        {
            "when": "TURN_MODEL_USER_ONLY",
            "calls": [{ "name": "skill", "arguments": { "name": USER_ONLY_SKILL } }],
            "finalText": FINAL_TEXT
        },
        {
            "when": "TURN_USER_ONLY_GESTURE",
            "calls": [],
            "finalText": FINAL_TEXT
        },
        {
            "when": "TURN_LOAD_EXCLUDED",
            "calls": [{ "name": "skill", "arguments": { "name": EXCLUDED_SKILL } }],
            "finalText": FINAL_TEXT
        },
        {
            "when": "TURN_PLAIN_CATALOG",
            "calls": [],
            "finalText": FINAL_TEXT
        }
    ])
}

fn write_web_overlay(
    overlay: &Path,
    dsh_root: &Path,
    native_root_tool: bool,
    real: bool,
    repeat_flag: &Path,
) -> TestResult<PathBuf> {
    write_web_overlay_with_tool_config(
        overlay,
        dsh_root,
        native_root_tool,
        real,
        repeat_flag,
        &default_tool_skill_config(),
    )
}

fn write_web_overlay_with_tool_config(
    overlay: &Path,
    dsh_root: &Path,
    native_root_tool: bool,
    real: bool,
    repeat_flag: &Path,
    tool_config: &Value,
) -> TestResult<PathBuf> {
    let max_length = tool_config["catalogDescriptionMaxLength"].clone();
    let excluded = serde_json::to_string(&tool_config["excludedSkills"])?;
    let mut yaml = standard_preset_without_tool_skill(dsh_root)?;
    yaml.push_str(&format!(
        "- insert:\n    - id: tool-skill\n      name: '@deepseek-ai/dsh-tool-skill'\n      disabled: {}\n      config:\n        catalogDescriptionMaxLength: {max_length}\n        excludedSkills: {excluded}\n",
        if native_root_tool { "false" } else { "true" }
    ));
    yaml.push_str(&format!(
        "- insert:\n    - id: pre-step-repeat-probe\n      name: '{}'\n      config:\n        flagFile: '{}'\n",
        manifest_path("tests/fixtures/pre-step-repeat-probe.mjs").display(),
        repeat_flag.display()
    ));
    yaml.push_str(&title_config(real));
    yaml.push_str(
        "- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n- id: api-remotes\n  disabled: true\n",
    );
    yaml.push_str(&format!(
        "- insert:\n    - id: dsh-web-test-driver\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        manifest_path("tests/fixtures/web-driver-plugin.mjs").display()
    ));
    if !real {
        yaml.push_str(&format!(
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          rules: {}\n          finalText: '{}'\n",
            manifest_path("tests/fixtures/mock-llm.mjs").display(),
            serde_json::to_string(&skill_mock_rules())?,
            FINAL_TEXT,
        ));
    } else {
        yaml.push_str(
            "- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n",
        );
    }
    std::fs::write(overlay, yaml)?;
    Ok(overlay.to_path_buf())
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

fn write_skill_fixture(
    work: &Path,
    name: &str,
    description: &str,
    extra_frontmatter: &str,
    body: &str,
) -> TestResult<()> {
    let dir = work.join(".dsh").join("skills").join(name);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("SKILL.md"),
        format!(
            "---\nname: {name}\ndescription: {description}\n{extra_frontmatter}---\n\n{body}\n"
        ),
    )?;
    Ok(())
}

fn prepare_workdir(work: &Path) -> TestResult<()> {
    std::fs::create_dir_all(work.join(".git"))?;
    write_skill_fixture(
        work,
        ALPHA_SKILL,
        "Alpha loader verification skill",
        "",
        &format!("# Alpha\n\n{ALPHA_BODY_MARKER}\n"),
    )?;
    let long_description = (0..60)
        .map(|i| format!("segment{i}"))
        .collect::<Vec<_>>()
        .join("  ");
    assert!(long_description.len() > 600);
    write_skill_fixture(work, "verbose-skill", &long_description, "", "VERBOSE_BODY")?;
    write_skill_fixture(
        work,
        USER_ONLY_SKILL,
        "User only invocation skill",
        "disable-model-invocation: true\n",
        &format!("# User only\n\n{USER_ONLY_BODY_MARKER}\n"),
    )?;
    Ok(())
}

fn prepare_configured_workdir(work: &Path) -> TestResult<()> {
    prepare_workdir(work)?;
    write_skill_fixture(
        work,
        EXCLUDED_SKILL,
        EXCLUDED_DESCRIPTION,
        "",
        &format!("# Excluded\n\n{EXCLUDED_BODY_MARKER}\n"),
    )?;
    let quoted_ws_description = serde_json::to_string(WS_DESCRIPTION)?;
    write_skill_fixture(
        work,
        WS_SKILL,
        &quoted_ws_description,
        "",
        "WHITESPACE_SKILL_BODY_MARKER",
    )?;
    Ok(())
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

async fn skills_snapshot(
    worker: &WorkerHandle,
    session_id: &str,
    work: &Path,
) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "skillsSnapshot",
            json!({ "sessionId": session_id, "cwd": work.display().to_string() }),
            call_options(Duration::from_secs(60)),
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

fn run_payload(session_id: &str, text: &str, work: &Path, real: bool) -> Value {
    let mut payload = json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": if real { "deepseek-official" } else { "mock" },
        "model": if real { "deepseek-flash" } else { "scripted-tool-skill" },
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

fn count_tool(visible: &[Value], name: &str) -> usize {
    visible
        .iter()
        .filter(|tool| tool.as_str() == Some(name))
        .count()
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

fn tool_result(result: &Value) -> &Value {
    let events = result["events"].as_array().expect("driver events array");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        1,
        "expected exactly one tool result: {results:?}"
    );
    &results[0]["data"]
}

fn tool_result_text(data: &Value) -> String {
    data["message"]["content"]
        .as_array()
        .expect("tool result content blocks")
        .iter()
        .filter(|block| block["type"] == "text")
        .map(|block| block["text"].as_str().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("")
}

fn normalized_tool_result(data: &Value) -> Value {
    let mut value = data.clone();
    if let Some(message) = value.get_mut("message").and_then(Value::as_object_mut) {
        message.remove("id");
    }
    value
}

fn catalog_messages(events: &[Value]) -> Vec<&Value> {
    events
        .iter()
        .filter(|event| {
            event["type"] == "user/message" && event["data"]["source"]["kind"] == "skill-catalog"
        })
        .collect()
}

fn expected_catalog_entries(snapshot: &Value) -> Vec<Value> {
    snapshot["skills"]
        .as_array()
        .expect("native snapshot skills array")
        .iter()
        .filter(|skill| skill["invocation"]["modelInvocable"] == true)
        .map(|skill| {
            let normalized = skill["description"]
                .as_str()
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let description = if normalized.chars().count() <= 500 {
                normalized
            } else {
                let prefix: String = normalized.chars().take(497).collect();
                format!("{prefix}...")
            };
            json!({ "name": skill["name"].clone(), "description": description })
        })
        .collect()
}

fn assert_catalog_message(message: &Value, expected_entries: &[Value]) {
    assert_eq!(message["data"]["source"]["kind"], "skill-catalog");
    assert_eq!(message["data"]["source"]["form"], "catalog");
    assert_eq!(
        message["data"]["source"]["entries"].as_array(),
        Some(&expected_entries.to_vec()),
        "catalog source entries must match exact native model-invocable skills"
    );
    let text = message["data"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(text.contains("<available_skills>") && text.contains("</available_skills>"));
    assert!(text.contains(&format!("- `{ALPHA_SKILL}`:")));
    assert!(
        !text.contains(&format!("- `{USER_ONLY_SKILL}`:")),
        "disable-model-invocation skill must not be advertised in model catalog"
    );
    let verbose = expected_entries
        .iter()
        .find(|entry| entry["name"] == "verbose-skill")
        .expect("verbose-skill entry");
    let verbose_description = verbose["description"].as_str().unwrap();
    assert_eq!(verbose_description.chars().count(), 500);
    assert!(verbose_description.ends_with("..."));
}

fn assert_successful_skill_turn(result: &Value, expected_requests: &[Value]) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert_eq!(
        count_tool(result["visibleTools"].as_array().unwrap(), "skill"),
        1
    );
    let events = result["events"].as_array().unwrap();
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["data"]["name"], "skill");
    let call_args: Value = serde_json::from_str(
        calls[0]["data"]["arguments"]
            .as_str()
            .expect("tool call arguments JSON string"),
    )
    .expect("valid tool arguments JSON");
    assert_eq!(call_args["name"], ALPHA_SKILL);
    let data = tool_result(result);
    assert_eq!(data["error"], Value::Null);
    assert_ne!(
        data["message"]["isError"], true,
        "skill tool failed: {result:?}"
    );
    let text = tool_result_text(data);
    assert!(
        text.contains("<skill_content"),
        "expected rendered skill frame: {text}"
    );
    assert!(
        text.contains(ALPHA_BODY_MARKER),
        "missing body marker: {text}"
    );
    assert_eq!(assistant_text(events), FINAL_TEXT);
    let last_request = expected_requests
        .last()
        .expect("model request after tool call");
    assert!(
        last_request.to_string().contains(ALPHA_BODY_MARKER),
        "model's follow-up request must include loaded skill body marker"
    );
}

fn non_title_requests(path: &Path) -> TestResult<Vec<Value>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    Ok(std::fs::read_to_string(path)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|request| request["purpose"] != "session-title")
        .collect())
}

fn message_index_containing(messages: &[Value], needle: &str) -> Option<usize> {
    messages
        .iter()
        .position(|message| message.to_string().contains(needle))
}

async fn start_native_web(root: &Path, spec: WorkerSpec) -> TestResult<(Interop, WorkerHandle)> {
    let interop = Interop::new(root)?;
    let worker = interop.spawn(spec).await?;
    interop.bind_remote(worker.id(), worker.id(), web_agent_test_contract())?;
    Ok((interop, worker))
}

fn mounts(description: &Value) -> &[Value] {
    description["mounts"].as_array().map_or(&[], Vec::as_slice)
}

fn assert_tool_skill_split_mount(description: &Value) {
    assert_tool_skill_split_mount_config(description, &default_tool_skill_config());
}

fn assert_tool_skill_split_mount_config(description: &Value, expected_config: &Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    let mount = &mounts(description)[0];
    assert_eq!(mount["instance"], TOOL_SKILL_MOUNT_ID);
    assert_eq!(mount["module"], "@deepseek-ai/dsh-tool-skill");
    assert_eq!(&mount["config"], expected_config);
    assert_eq!(mount["fiberState"], 2);
    assert_eq!(mount["exports"], json!([]));
    let mut services: Vec<_> = mount["services"]
        .as_array()
        .expect("mount services")
        .iter()
        .map(|service| service.as_str().expect("service name"))
        .collect();
    services.sort_unstable();
    assert_eq!(
        services,
        [
            "dsh.agent.preStep",
            "dsh.agents",
            "dsh.skills",
            "dsh.tools",
            "dsh.workingDirectory"
        ]
    );
}

fn assert_only_tool_skill_mirror_routes(description: &Value) {
    let mut mirrored: Vec<_> = description["mirror"]["mirroredServices"]
        .as_array()
        .expect("mirroredServices")
        .iter()
        .map(|item| item["service"].as_str().unwrap_or_default().to_owned())
        .collect();
    mirrored.sort();
    assert_eq!(
        mirrored,
        [
            "dsh.agent.preStep",
            "dsh.agents",
            "dsh.skills",
            "dsh.tools",
            "dsh.workingDirectory"
        ]
    );
}

async fn wait_fiber_state(host: &DshHost, state: u64) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let description = host.describe_plugin().await?;
            if description["mounts"]
                .as_array()
                .and_then(|mounts| mounts.first())
                .and_then(|mount| mount["fiberState"].as_u64())
                == Some(state)
            {
                if state == 2 {
                    assert_tool_skill_split_mount(&description);
                }
                return Ok(description);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("A did not enter native Cordis fiber state {state}"))?
}

async fn wait_fiber_state_tool_config(
    host: &DshHost,
    state: u64,
    expected_config: &Value,
) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let description = host.describe_plugin().await?;
            if description["mounts"]
                .as_array()
                .and_then(|mounts| mounts.first())
                .and_then(|mount| mount["fiberState"].as_u64())
                == Some(state)
            {
                if state == 2 {
                    assert_tool_skill_split_mount_config(&description, expected_config);
                }
                return Ok(description);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("A did not enter native Cordis fiber state {state}"))?
}

async fn skills_snapshot_for_skill(
    worker: &WorkerHandle,
    session_id: &str,
    work: &Path,
    skill_name: &str,
) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "skillsSnapshot",
            json!({
                "sessionId": session_id,
                "cwd": work.display().to_string(),
                "skillName": skill_name,
            }),
            call_options(Duration::from_secs(60)),
        )
        .await?)
}

async fn mirror_references(host: &DshHost) -> TestResult<(Value, Value)> {
    let a = host.describe_plugin().await?["mirror"]["references"].clone();
    let b = host.describe_provider().await?["references"].clone();
    Ok((a, b))
}

/// Without a `dsh.tools.result` bridge (PR09), a mirrored tool execution keeps
/// exactly one peer-side remote entry: the lazily decoded agent child of the
/// re-encoded exec snapshot. It is created once per distinct child tag and
/// survives the turn loop, so post-turn `remoteReferences` may exceed the warm
/// baseline by that bounded, non-growing amount. Every other reference count
/// must still match the baseline exactly.
fn assert_post_turn_reference_counts(actual: &Value, baseline: &Value, label: &str, gap_key: &str) {
    for key in [
        "localSignals",
        "remoteSignals",
        "localReferences",
        "pinnedRemoteHandles",
        "pendingContinuationReleases",
        "failedContinuationReleases",
        "pendingReleases",
        "failedReleases",
    ] {
        if key == gap_key {
            continue;
        }
        assert_eq!(
            actual[key], baseline[key],
            "{label} {key} changed: actual={actual} baseline={baseline}"
        );
    }
    let actual_gap = actual[gap_key].as_u64().unwrap_or(0);
    let baseline_gap = baseline[gap_key].as_u64().unwrap_or(0);
    assert!(
        actual_gap == baseline_gap || actual_gap == baseline_gap + 1,
        "{label} {gap_key} grew beyond the known exec-agent-child gap: \
         actual={actual} baseline={baseline}"
    );
}

fn assert_reference_leq(actual: &Value, baseline: &Value, label: &str) {
    for key in [
        "localSignals",
        "remoteSignals",
        "localReferences",
        "remoteReferences",
        "pinnedRemoteHandles",
        "pendingReleases",
        "failedReleases",
    ] {
        assert!(
            actual[key].as_u64().unwrap_or(0) <= baseline[key].as_u64().unwrap_or(0),
            "{label} {key} grew: actual={actual} baseline={baseline}"
        );
    }
}

async fn assert_repeated_next_bridge(
    worker: &WorkerHandle,
    repeat_flag: &Path,
    work: &Path,
) -> TestResult<()> {
    std::fs::write(repeat_flag, "repeat")?;
    let outcome = run_agent(
        worker,
        run_payload(
            &format!("repeat-next-{}", std::process::id()),
            "TURN_PLAIN_CATALOG with repeated next probe.",
            work,
            false,
        ),
    )
    .await;
    std::fs::remove_file(repeat_flag)?;
    let error = outcome.expect_err("repeated next must reject the turn");
    assert!(
        error.to_string().contains("next() called multiple times"),
        "unexpected repeated-next error: {error}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_tool_skill_parity_restart_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-tool-skill/lib/index.js")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    prepare_workdir(&work)?;
    let repeat_flag_native = temp.path().join("repeat-native.flag");
    let repeat_flag_split = temp.path().join("repeat-split.flag");

    // Native B baseline: standard preset minus only tool-skill row, root original enabled.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay(
        &temp.path().join("web-tool-skill-native.patch.yml"),
        &dsh_root,
        true,
        false,
        &repeat_flag_native,
    )?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_root = temp.path().join("native-interop");
    let (native_interop, native_worker) = start_native_web(
        &native_root,
        web_spec(
            &node,
            &dsh_root,
            &native_overlay,
            &native_home,
            &work,
            &native_requests,
        ),
    )
    .await?;
    let native_pid = native_worker.pid();
    let native_id = native_worker.id().to_owned();
    let mut native_guard = KillOnDrop(vec![native_pid]);

    let native_before = non_title_requests(&native_requests)?.len();
    let native_ok = run_agent(
        &native_worker,
        run_payload(
            "web-native-skill-alpha",
            "TURN_LOAD_ALPHA load alpha.",
            &work,
            false,
        ),
    )
    .await?;
    let native_reqs = non_title_requests(&native_requests)?;
    let native_turn_reqs = &native_reqs[native_before..];
    assert_eq!(native_turn_reqs.len(), 2);
    assert_successful_skill_turn(&native_ok, native_turn_reqs);
    let native_initial_entries = {
        let snapshot = skills_snapshot(&native_worker, "web-native-skill-alpha", &work).await?;
        let expected = expected_catalog_entries(&snapshot["snapshot"]);
        let messages = catalog_messages(native_ok["events"].as_array().unwrap());
        assert!(
            !messages.is_empty(),
            "initial skill catalog must be emitted"
        );
        assert_catalog_message(messages[0], &expected);
        messages[0]["data"]["source"]["entries"].clone()
    };
    assert!(
        !native_ok["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["data"]["source"]["kind"] == "skill-invocation")
    );

    let native_user_before = non_title_requests(&native_requests)?.len();
    let native_user = run_agent(
        &native_worker,
        run_payload(
            "web-native-skill-user-only",
            &format!("TURN_USER_ONLY_GESTURE invoke now /{USER_ONLY_SKILL}"),
            &work,
            false,
        ),
    )
    .await?;
    let native_user_reqs = non_title_requests(&native_requests)?;
    assert_eq!(native_user_reqs.len() - native_user_before, 1);
    assert!(events_of_kind(native_user["events"].as_array().unwrap(), "tool/call").is_empty());
    let native_injection_text =
        run_payload_injection_text(&native_user, &native_user_reqs[native_user_before..])?;

    let native_unknown = run_agent(
        &native_worker,
        run_payload(
            "web-native-skill-unknown",
            "TURN_UNKNOWN_SKILL missing.",
            &work,
            false,
        ),
    )
    .await?;
    assert_eq!(tool_result(&native_unknown)["message"]["isError"], true);
    assert!(
        tool_result_text(tool_result(&native_unknown)).contains("unknown or no longer available")
    );

    let native_not_invocable = run_agent(
        &native_worker,
        run_payload(
            "web-native-skill-user-model",
            "TURN_MODEL_USER_ONLY user only.",
            &work,
            false,
        ),
    )
    .await?;
    assert_eq!(
        tool_result(&native_not_invocable)["message"]["isError"],
        true
    );
    assert!(
        tool_result_text(tool_result(&native_not_invocable))
            .contains("not available for model invocation")
    );

    assert_repeated_next_bridge(&native_worker, &repeat_flag_native, &work).await?;
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split: B root tool-skill disabled; A mounts original with exact default config.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = write_web_overlay(
        &temp.path().join("web-tool-skill-split.patch.yml"),
        &dsh_root,
        false,
        false,
        &repeat_flag_split,
    )?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &split_requests,
    );
    let stop_before_skill_get = temp.path().join("stop-before-skill-get.flag");
    provider.env.insert(
        "AIOS_DSH_TEST_STOP_BEFORE_SKILL_GET".into(),
        stop_before_skill_get.display().to_string(),
    );
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolSkill,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let stale_provider = host.provider_handle().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_tool_skill_split_mount(&host.describe_plugin().await?);
    assert_only_tool_skill_mirror_routes(&host.describe_plugin().await?);
    let b_initial = host.describe_provider().await?;
    assert!(
        b_initial["nativeServices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|service| service["service"] == "dsh.skills"),
        "B keeps native SkillRegistry"
    );
    assert!(
        b_initial["nativeServices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|service| service["service"] == "dsh.skills.provider"),
        "B also retains native skill provider registration surface"
    );
    assert_eq!(
        b_initial["calls"]["dsh.skills.provider.registerProvider"],
        Value::Null
    );
    assert_eq!(b_initial["nativeRegistrations"], json!(3));
    assert_eq!(b_initial["calls"]["dsh.agent.preStep.subscribe"], json!(2));

    let split_before = non_title_requests(&split_requests)?.len();
    let split_ok = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-skill-alpha",
            "TURN_LOAD_ALPHA load alpha via split.",
            &work,
            false,
        ),
    )
    .await?;
    let split_reqs = non_title_requests(&split_requests)?;
    let split_turn_reqs = &split_reqs[split_before..];
    assert_eq!(split_turn_reqs.len(), 2);
    assert_successful_skill_turn(&split_ok, split_turn_reqs);
    assert_eq!(
        normalized_tool_result(tool_result(&split_ok)),
        normalized_tool_result(tool_result(&native_ok)),
        "split skill tool output must match native exactly"
    );
    {
        let snapshot = skills_snapshot(
            &host.provider_handle().await,
            "web-split-skill-alpha",
            &work,
        )
        .await?;
        let expected = expected_catalog_entries(&snapshot["snapshot"]);
        let messages = catalog_messages(split_ok["events"].as_array().unwrap());
        assert!(!messages.is_empty());
        assert_catalog_message(messages[0], &expected);
        assert_eq!(
            messages[0]["data"]["source"]["entries"], native_initial_entries,
            "native and split initial catalog entries are identical"
        );
    }
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(3)
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        json!(3)
    );

    // /user-only gesture: first listener injects body, second catalog listener composes next.
    let split_user_before = non_title_requests(&split_requests)?.len();
    let split_user = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-skill-user-only",
            &format!("TURN_USER_ONLY_GESTURE invoke via split /{USER_ONLY_SKILL}"),
            &work,
            false,
        ),
    )
    .await?;
    let split_user_reqs = non_title_requests(&split_requests)?;
    assert_eq!(split_user_reqs.len() - split_user_before, 1);
    assert!(events_of_kind(split_user["events"].as_array().unwrap(), "tool/call").is_empty());
    let split_injection_text =
        run_payload_injection_text(&split_user, &split_user_reqs[split_user_before..])?;
    assert_eq!(
        split_injection_text, native_injection_text,
        "injected user-only skill content must match native exactly"
    );

    // Unknown and not-model-invocable tool errors retain native SkillError parity.
    let split_unknown = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-skill-unknown",
            "TURN_UNKNOWN_SKILL missing.",
            &work,
            false,
        ),
    )
    .await?;
    assert_eq!(tool_result(&split_unknown)["message"]["isError"], true);
    assert_eq!(
        normalized_tool_result(tool_result(&split_unknown)),
        normalized_tool_result(tool_result(&native_unknown)),
        "unknown skill tool result must match native"
    );
    let split_not_invocable = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-skill-user-model",
            "TURN_MODEL_USER_ONLY user only.",
            &work,
            false,
        ),
    )
    .await?;
    assert_eq!(
        tool_result(&split_not_invocable)["message"]["isError"],
        true
    );
    assert_eq!(
        normalized_tool_result(tool_result(&split_not_invocable)),
        normalized_tool_result(tool_result(&native_not_invocable)),
        "non-model-invocable skill error must match native"
    );

    // Repeated next in a waterfall listener runs downstream A bridges once only.
    std::fs::write(&repeat_flag_split, "repeat")?;
    let snap_calls_before = host.describe_provider().await?["calls"]["dsh.skills.snapshot"]
        .as_u64()
        .unwrap_or(0);
    let repeated_outcome = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-skill-repeat-next",
            "TURN_PLAIN_CATALOG repeat next.",
            &work,
            false,
        ),
    )
    .await;
    std::fs::remove_file(&repeat_flag_split)?;
    let repeated_error = repeated_outcome.expect_err("repeated next must fail the split turn");
    assert!(
        repeated_error
            .to_string()
            .contains("next() called multiple times")
    );
    let snap_calls_after = host.describe_provider().await?["calls"]["dsh.skills.snapshot"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(
        snap_calls_after - snap_calls_before,
        1,
        "A catalog listener must execute exactly once when next() is called twice"
    );

    // Per-call references and canonical Agent handles return to exact warm baseline.
    for round in 0..2 {
        let warm = run_agent(
            &host.provider_handle().await,
            run_payload(
                "web-split-skill-ref-loop",
                &format!("TURN_PLAIN_CATALOG warm {round}"),
                &work,
                false,
            ),
        )
        .await?;
        assert_eq!(
            assistant_text(warm["events"].as_array().unwrap()),
            FINAL_TEXT
        );
    }
    host.drain_mirror_releases().await?;
    let (a_refs_baseline, b_refs_baseline) = mirror_references(&host).await?;
    for round in 0..3 {
        let repeat = run_agent(
            &host.provider_handle().await,
            run_payload(
                "web-split-skill-ref-loop",
                &format!("TURN_LOAD_ALPHA repeat {round}"),
                &work,
                false,
            ),
        )
        .await?;
        let reqs = non_title_requests(&split_requests)?;
        assert_successful_skill_turn(&repeat, &reqs[reqs.len() - 2..]);
    }
    host.drain_mirror_releases().await?;
    let (a_refs_after, b_refs_after) = mirror_references(&host).await?;
    assert_post_turn_reference_counts(
        &a_refs_after,
        &a_refs_baseline,
        "A post-turn",
        "remoteReferences",
    );
    assert_post_turn_reference_counts(
        &b_refs_after,
        &b_refs_baseline,
        "B post-turn",
        "localReferences",
    );

    // Genuine in-flight dsh.skills.get stop via dedicated SIGSTOP flag.
    std::fs::write(&stop_before_skill_get, "stop")?;
    let held_provider = host.provider_handle().await;
    let held_work = work.clone();
    let mut held = tokio::spawn(async move {
        run_agent(
            &held_provider,
            run_payload(
                "web-split-skill-inflight",
                "TURN_LOAD_ALPHA hold get.",
                &held_work,
                false,
            ),
        )
        .await
    });
    let flag_wait = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::select! {
            result = &mut held => Err(format!("in-flight skill turn finished before get SIGSTOP: {result:?}")),
            _ = async {
                while stop_before_skill_get.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => Ok(()),
        }
    })
    .await;
    match flag_wait {
        Ok(Ok(())) => {}
        Ok(Err(message)) => return Err(message.into()),
        Err(_) => return Err("B never entered dsh.skills.get SIGSTOP hook".into()),
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while process_state(first_provider.pid) != Some('T') {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "B process did not enter SIGSTOP state inside dsh.skills.get")?;
    assert!(process_alive(first_provider.pid));
    host.stop_provider().await?;
    assert!(
        held.await?.is_err(),
        "in-flight skills.get turn must fail when B is killed"
    );
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(first_provider.pid));
    let pending = wait_fiber_state(&host, 0).await?;
    assert_eq!(pending["mounts"][0]["config"], default_tool_skill_config());

    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert_tool_skill_split_mount(&wait_fiber_state(&host, 2).await?);
    assert_only_tool_skill_mirror_routes(&host.describe_plugin().await?);
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(3)
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        json!(3)
    );

    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-skill-after-restart",
            "TURN_LOAD_ALPHA fresh after restart.",
            &work,
            false,
        ),
    )
    .await?;
    let all_split_reqs = non_title_requests(&split_requests)?;
    assert_successful_skill_turn(&after_restart, &all_split_reqs[all_split_reqs.len() - 2..]);

    // Stale epoch, forged/stale refs and out-of-contract methods are denied.
    let stale_error = stale_provider
        .call(
            "dsh.skills",
            "1",
            "get",
            json!({ "args": [ALPHA_SKILL, {}] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale_error.code(),
        "binding_retired" | "worker_stopped" | "permission_denied" | "dependency_unavailable"
    ));
    for (service, method) in [
        ("dsh.skills", "registerProvider"),
        ("dsh.skills", "register"),
        ("dsh.skills", "listSync"),
        ("dsh.agent.preStep", "publish"),
        ("dsh.agent.preStep", "waterfall"),
        ("dsh.agent.preStep", "emit"),
        ("agent/pre-step", "subscribe"),
        ("dsh.tools", "setRoot"),
    ] {
        let error = host
            .plugin_handle()
            .call(
                service,
                "1",
                method,
                json!({ "args": [] }),
                CallOptions::default(),
            )
            .await
            .expect_err("out-of-contract method must be denied");
        assert_eq!(
            error.code(),
            "permission_denied",
            "{service}.{method}: {error}"
        );
    }
    for (epoch, token, method, args) in [
        (
            restarted.epoch,
            "forged-skills-signal",
            "get",
            json!([ALPHA_SKILL, { "signal": null }]),
        ),
        (
            first_provider.epoch,
            "stale-skills-signal",
            "get",
            json!([ALPHA_SKILL, { "signal": null }]),
        ),
    ] {
        let mut args = args.clone();
        args[1]["signal"] = json!({ "$aiosRef": {
            "kind": "signal",
            "owner": restarted.id,
            "ownerEpoch": epoch,
            "token": token,
            "sync": false,
        } });
        let error = host
            .plugin_handle()
            .call(
                "dsh.skills",
                "1",
                method,
                json!({ "args": args }),
                CallOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.code(),
                "permission_denied" | "binding_retired" | "invalid_request"
            ),
            "forged/stale signal error was {error}"
        );
    }
    for (epoch, token) in [
        (restarted.epoch, "forged-pre-step-cb"),
        (first_provider.epoch, "stale-pre-step-cb"),
    ] {
        let error = host
            .plugin_handle()
            .call(
                "dsh.agent.preStep",
                "1",
                "subscribe",
                json!({ "args": [{ "$aiosRef": {
                    "kind": "callback",
                    "owner": restarted.id,
                    "ownerEpoch": epoch,
                    "token": token,
                    "sync": false,
                } }] }),
                CallOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.code(),
                "permission_denied" | "binding_retired" | "invalid_request"
            ),
            "forged/stale callback error was {error}"
        );
    }
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(3)
    );

    // Unmount disposes tool and both original preStep listeners.
    dispose_agents(&host.provider_handle().await).await?;
    host.drain_mirror_releases().await?;
    let (a_refs_pre_unmount, b_refs_pre_unmount) = mirror_references(&host).await?;
    host.unmount_plugin().await?;
    let a_unmounted = host.describe_plugin().await?;
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["nativeDependencies"], json!([]));
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], json!(0));
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], json!(0));
    let b_unmounted = host.describe_provider().await?;
    assert_eq!(b_unmounted["nativeRegistrations"], json!(0));
    assert_eq!(
        count_tool(
            b_unmounted["visibleTools"]
                .as_array()
                .map_or(&[][..], Vec::as_slice),
            "skill"
        ),
        0
    );
    assert_reference_leq(
        &a_unmounted["mirror"]["references"],
        &a_refs_pre_unmount,
        "A unmount",
    );
    assert_reference_leq(&b_unmounted["references"], &b_refs_pre_unmount, "B unmount");
    for key in ["pinnedRemoteHandles", "pendingReleases", "failedReleases"] {
        assert_eq!(a_unmounted["mirror"]["references"][key], json!(0));
        assert_eq!(b_unmounted["references"][key], json!(0));
    }

    let after_unmount = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-skill-after-unmount",
            "TURN_LOAD_ALPHA after unmount.",
            &work,
            false,
        ),
    )
    .await?;
    assert_eq!(
        count_tool(after_unmount["visibleTools"].as_array().unwrap(), "skill"),
        0
    );
    assert_eq!(tool_result(&after_unmount)["message"]["isError"], true);
    assert!(
        catalog_messages(after_unmount["events"].as_array().unwrap()).is_empty(),
        "unmounted preStep catalog listener must no longer inject catalogs"
    );

    let restarted_pid = restarted.pid;
    let restarted_id = restarted.id.clone();
    host.stop_provider().await?;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted_pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted_id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_tool_skill_rejects_invalid_config_and_provider_descriptors() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let interop = Interop::new(temp.path())?;
    let spec = plugin_worker_spec(
        &node,
        &manifest_path("node/worker.mjs"),
        temp.path(),
        &dsh_root,
    );
    let worker = interop.spawn(spec).await?;
    interop.bind_remote(worker.id(), worker.id(), worker_lifecycle_contract())?;
    let pid = worker.pid();
    let worker_id = worker.id().to_owned();

    for bad_config in [
        json!({ "catalogDescriptionMaxLength": 2 }),
        json!({ "catalogDescriptionMaxLength": "500" }),
        json!({ "catalogDescriptionMaxLength": null }),
        json!({ "excludedSkills": null }),
        json!({ "excludedSkills": ["Not A Skill Name"] }),
        json!({ "excludedSkills": "alpha-skill" }),
        json!({ "registerProvider": true }),
        json!(42),
    ] {
        let mut payload = tool_skill_mount_payload(&default_tool_skill_config());
        payload["config"] = bad_config;
        let error = worker
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                payload,
                call_options(Duration::from_secs(15)),
            )
            .await
            .expect_err("invalid tool-skill config must be rejected");
        assert_eq!(error.code(), "invalid_request", "unexpected error: {error}");
    }

    let mut bad_descriptor = tool_skill_mount_payload(&default_tool_skill_config());
    bad_descriptor["descriptors"][2]["service"] = json!("dsh.skills.provider");
    let error = worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            "mount",
            bad_descriptor,
            call_options(Duration::from_secs(15)),
        )
        .await
        .expect_err("provider descriptor must not be accepted for tool-skill");
    assert_eq!(error.code(), "invalid_request");

    let described = worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            "describe",
            json!({}),
            call_options(Duration::from_secs(15)),
        )
        .await?;
    assert_eq!(
        described["mounts"],
        json!([]),
        "failed mounts leave no fibers"
    );
    assert_eq!(described["nativeDependencies"], json!([]));

    interop.shutdown().await?;
    assert!(!process_alive(pid));
    assert!(!temp.path().join(&worker_id).exists());
    Ok(())
}

fn expected_catalog_entries_for(
    snapshot: &Value,
    max_length: usize,
    excluded: &[&str],
) -> Vec<Value> {
    snapshot["skills"]
        .as_array()
        .expect("native snapshot skills array")
        .iter()
        .filter(|skill| {
            skill["invocation"]["modelInvocable"] == true
                && !excluded.contains(&skill["name"].as_str().unwrap_or_default())
        })
        .map(|skill| {
            let normalized = skill["description"]
                .as_str()
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let description = if normalized.chars().count() <= max_length {
                normalized
            } else {
                let prefix: String = normalized.chars().take(max_length - 3).collect();
                format!("{prefix}...")
            };
            json!({ "name": skill["name"].clone(), "description": description })
        })
        .collect()
}

async fn exercise_configured_tool_skill(
    worker: &WorkerHandle,
    requests_path: &Path,
    session_prefix: &str,
    work: &Path,
) -> TestResult<Value> {
    let catalog_sid = format!("{session_prefix}-catalog");
    let before_catalog = non_title_requests(requests_path)?.len();
    let catalog_turn = run_agent(
        worker,
        run_payload(
            &catalog_sid,
            "TURN_PLAIN_CATALOG configured catalog",
            work,
            false,
        ),
    )
    .await?;
    assert_eq!(
        count_tool(catalog_turn["visibleTools"].as_array().unwrap(), "skill"),
        1
    );
    let all_reqs = non_title_requests(requests_path)?;
    assert_eq!(all_reqs.len() - before_catalog, 1);
    let events = catalog_turn["events"].as_array().unwrap();
    assert!(
        events_of_kind(events, "tool/call").is_empty(),
        "catalog turn must not call tools"
    );
    assert_eq!(assistant_text(events), FINAL_TEXT);
    let messages = catalog_messages(events);
    assert_eq!(
        messages.len(),
        1,
        "expected one initial catalog: {messages:?}"
    );
    let catalog = messages[0];

    let snapshot = skills_snapshot(worker, &catalog_sid, work).await?["snapshot"].clone();
    let expected = expected_catalog_entries_for(&snapshot, CONFIG_MAX_LENGTH, &[EXCLUDED_SKILL]);
    assert_eq!(
        catalog["data"]["source"]["entries"].as_array(),
        Some(&expected),
        "catalog entries must apply exact config length and exclusions"
    );
    let entry_description = |name: &str| -> &str {
        expected
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("missing {name} entry in {expected:?}"))["description"]
            .as_str()
            .unwrap()
    };
    assert_eq!(entry_description(ALPHA_SKILL), "Alpha loader verifica...");
    assert_eq!(entry_description(WS_SKILL), "Alpha internal spacin...");
    assert_eq!(
        entry_description(WS_SKILL).chars().count(),
        CONFIG_MAX_LENGTH
    );
    assert_eq!(
        entry_description("verbose-skill").chars().count(),
        CONFIG_MAX_LENGTH
    );
    assert!(entry_description("verbose-skill").ends_with("..."));
    assert!(
        !expected
            .iter()
            .any(|entry| entry["name"] == EXCLUDED_SKILL || entry["name"] == USER_ONLY_SKILL)
    );
    let catalog_text = catalog["data"]["content"][0]["text"].as_str().unwrap();
    assert!(catalog_text.contains("- `alpha-skill`: Alpha loader verifica..."));
    assert!(catalog_text.contains("- `whitespace-skill`: Alpha internal spacin..."));
    assert!(!catalog_text.contains("`excluded-skill`"));
    assert!(!catalog_text.contains("`user-only-skill`"));

    // B's native SkillRegistry is untouched: it still lists and loads the excluded skill,
    // with its original untruncated description.
    let registry_excluded = snapshot["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|skill| skill["name"] == EXCLUDED_SKILL)
        .expect("native SkillRegistry must still list excluded skill");
    assert_eq!(registry_excluded["description"], EXCLUDED_DESCRIPTION);
    let native_lookup =
        skills_snapshot_for_skill(worker, &catalog_sid, work, EXCLUDED_SKILL).await?;
    assert_eq!(native_lookup["skill"]["name"], EXCLUDED_SKILL);
    assert_eq!(native_lookup["skill"]["description"], EXCLUDED_DESCRIPTION);
    assert!(
        native_lookup["skill"]["content"]
            .as_str()
            .unwrap_or_default()
            .contains(EXCLUDED_BODY_MARKER),
        "native SkillRegistry must still load excluded skill body: {native_lookup}"
    );

    // Model loading of the excluded skill returns exact SkillError SKILL_NOT_FOUND.
    let before_load = non_title_requests(requests_path)?.len();
    let excluded_load = run_agent(
        worker,
        run_payload(
            &format!("{session_prefix}-load-excluded"),
            "TURN_LOAD_EXCLUDED load excluded skill.",
            work,
            false,
        ),
    )
    .await?;
    let load_reqs = non_title_requests(requests_path)?;
    assert_eq!(load_reqs.len() - before_load, 2);
    let load_data = tool_result(&excluded_load);
    assert_eq!(load_data["message"]["isError"], true);
    assert_eq!(
        load_data["error"],
        json!({ "name": "SkillError", "code": "SKILL_NOT_FOUND" }),
        "excluded load must fail with SKILL_NOT_FOUND: {load_data}"
    );
    assert!(tool_result_text(load_data).contains("unknown or no longer available"));
    assert!(
        !load_reqs[load_reqs.len() - 1]
            .to_string()
            .contains(EXCLUDED_BODY_MARKER),
        "excluded skill body must never reach the model"
    );

    // Direct /<excluded> user invocation is filtered before lookup/injection.
    let before_gesture = non_title_requests(requests_path)?.len();
    let excluded_gesture = run_agent(
        worker,
        run_payload(
            &format!("{session_prefix}-gesture-excluded"),
            &format!("TURN_USER_ONLY_GESTURE direct /{EXCLUDED_SKILL} gesture"),
            work,
            false,
        ),
    )
    .await?;
    let gesture_reqs = non_title_requests(requests_path)?;
    assert_eq!(gesture_reqs.len() - before_gesture, 1);
    let gesture_events = excluded_gesture["events"].as_array().unwrap();
    assert!(events_of_kind(gesture_events, "tool/call").is_empty());
    assert!(
        gesture_events
            .iter()
            .all(|event| event["data"]["source"]["kind"] != "skill-invocation"),
        "excluded /name gesture must not inject skill-invocation: {gesture_events:?}"
    );
    assert_eq!(catalog_messages(gesture_events).len(), 1);
    let gesture_req_text = gesture_reqs[before_gesture]["messages"].to_string();
    assert!(gesture_req_text.contains("<available_skills>"));
    assert!(!gesture_req_text.contains(EXCLUDED_BODY_MARKER));

    // Mixed /<excluded> /<alpha> gesture: invocation listener's next() composes the
    // catalog first, then appends only alpha-skill instructions after it.
    let before_mixed = non_title_requests(requests_path)?.len();
    let mixed = run_agent(
        worker,
        run_payload(
            &format!("{session_prefix}-gesture-mixed"),
            &format!("TURN_USER_ONLY_GESTURE mixed /{EXCLUDED_SKILL} and /{ALPHA_SKILL}"),
            work,
            false,
        ),
    )
    .await?;
    let mixed_reqs = non_title_requests(requests_path)?;
    assert_eq!(mixed_reqs.len() - before_mixed, 1);
    let mixed_events = mixed["events"].as_array().unwrap();
    assert!(events_of_kind(mixed_events, "tool/call").is_empty());
    let injections: Vec<_> = mixed_events
        .iter()
        .filter(|event| event["data"]["source"]["kind"] == "skill-invocation")
        .collect();
    assert_eq!(
        injections.len(),
        1,
        "only alpha-skill may inject: {injections:?}"
    );
    assert_eq!(injections[0]["data"]["source"]["name"], ALPHA_SKILL);
    let injection_text = injections[0]["data"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "text")
        .map(|block| block["text"].as_str().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("");
    assert!(injection_text.contains(ALPHA_BODY_MARKER));
    assert!(!injection_text.contains(EXCLUDED_BODY_MARKER));
    let mixed_messages = &mixed_reqs[before_mixed]["messages"];
    let catalog_idx =
        message_index_containing(mixed_messages.as_array().unwrap(), "<available_skills>")
            .expect("mixed request contains catalog");
    let invocation_idx =
        message_index_containing(mixed_messages.as_array().unwrap(), ALPHA_BODY_MARKER)
            .expect("mixed request contains alpha skill body");
    assert!(
        catalog_idx < invocation_idx,
        "catalog must compose inside next() before invocation append: {catalog_idx} vs {invocation_idx}"
    );
    assert!(!mixed_messages.to_string().contains(EXCLUDED_BODY_MARKER));

    Ok(json!({
        "catalogEntries": catalog["data"]["source"]["entries"].clone(),
        "excludedToolResult": normalized_tool_result(load_data),
        "mixedInjectionText": injection_text,
        "mixedCatalogBeforeInvocation": catalog_idx < invocation_idx,
    }))
}

fn any_process_args_contain(fragment: &str) -> bool {
    let output = Command::new("ps")
        .args(["-eo", "args="])
        .output()
        .expect("ps must execute for process leak checks");
    assert!(
        output.status.success(),
        "ps failed during process leak check"
    );
    String::from_utf8(output.stdout)
        .expect("ps output must be UTF-8")
        .lines()
        .any(|line| line.contains(fragment) && !line.contains("ps -eo args="))
}

fn any_process_with_cwd(dir: &Path) -> bool {
    let target = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str() else { continue };
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(cwd) = std::fs::read_link(entry.path().join("cwd")) {
            let resolved = std::fs::canonicalize(&cwd).unwrap_or(cwd);
            if resolved == target {
                return true;
            }
        }
    }
    false
}

async fn assert_tool_skill_worker_unmounted_clean(host: &DshHost) -> TestResult<()> {
    host.drain_mirror_releases().await?;
    let plugin = host.describe_plugin().await?;
    assert_eq!(plugin["mounts"], json!([]), "stale mount left: {plugin}");
    assert_eq!(plugin["nativeDependencies"], json!([]));
    assert_eq!(plugin["mirror"]["callerRegistrations"], json!(0));
    assert_eq!(plugin["mirror"]["callerRegistrationOwners"], json!(0));
    let provider = host.describe_provider().await?;
    assert_eq!(provider["nativeRegistrations"], json!(0));
    assert_eq!(
        count_tool(
            provider["visibleTools"]
                .as_array()
                .map_or(&[][..], Vec::as_slice),
            "skill"
        ),
        0
    );
    for (label, refs) in [
        ("A", &plugin["mirror"]["references"]),
        ("B", &provider["references"]),
    ] {
        for key in [
            "localSignals",
            "remoteSignals",
            "pinnedRemoteHandles",
            "pendingReleases",
            "failedReleases",
        ] {
            assert_eq!(refs[key], json!(0), "{label} {key} leaked: {refs}");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_tool_skill_configured_native_split_restart_remount_and_references()
-> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    prepare_configured_workdir(&work)?;
    let config = json!({
        "catalogDescriptionMaxLength": CONFIG_MAX_LENGTH,
        "excludedSkills": [EXCLUDED_SKILL],
    });

    // Native baseline: original tool-skill runs in B with the exact same custom config.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay_with_tool_config(
        &temp.path().join("web-tool-skill-config-native.patch.yml"),
        &dsh_root,
        true,
        false,
        &temp.path().join("native-repeat.flag"),
        &config,
    )?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_root = temp.path().join("native-interop");
    let (native_interop, native_worker) = start_native_web(
        &native_root,
        web_spec(
            &node,
            &dsh_root,
            &native_overlay,
            &native_home,
            &work,
            &native_requests,
        ),
    )
    .await?;
    let native_pid = native_worker.pid();
    let native_id = native_worker.id().to_owned();
    let mut native_guard = KillOnDrop(vec![native_pid]);

    let native_obs = exercise_configured_tool_skill(
        &native_worker,
        &native_requests,
        "web-native-config",
        &work,
    )
    .await?;
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split: B root tool-skill disabled, A mounts original with custom config.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let repeat_flag_split = temp.path().join("repeat-split.flag");
    let split_overlay = write_web_overlay_with_tool_config(
        &temp.path().join("web-tool-skill-config-split.patch.yml"),
        &dsh_root,
        false,
        false,
        &repeat_flag_split,
        &config,
    )?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component_configured(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        web_spec(
            &node,
            &dsh_root,
            &split_overlay,
            &split_home,
            &work,
            &split_requests,
        ),
        SplitComponent::ToolSkill,
        config.clone(),
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_tool_skill_split_mount_config(&host.describe_plugin().await?, &config);
    assert_only_tool_skill_mirror_routes(&host.describe_plugin().await?);
    let b_initial = host.describe_provider().await?;
    assert!(
        b_initial["nativeServices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|service| service["service"] == "dsh.skills"),
        "B keeps native SkillRegistry"
    );
    assert_eq!(
        b_initial["calls"]["dsh.skills.provider.registerProvider"],
        Value::Null
    );
    assert_eq!(b_initial["nativeRegistrations"], json!(3));

    let split_obs = exercise_configured_tool_skill(
        &host.provider_handle().await,
        &split_requests,
        "web-split-config",
        &work,
    )
    .await?;
    assert_eq!(
        split_obs, native_obs,
        "native and split configured behavior must match"
    );

    // Reference baselines after warm-up: repeating custom-config turns must not leak handles.
    for round in 0..2 {
        run_agent(
            &host.provider_handle().await,
            run_payload(
                "web-split-config-ref-loop",
                &format!("TURN_LOAD_EXCLUDED warm {round}"),
                &work,
                false,
            ),
        )
        .await?;
    }
    host.drain_mirror_releases().await?;
    let (a_refs_baseline, b_refs_baseline) = mirror_references(&host).await?;
    for round in 0..3 {
        let repeat = run_agent(
            &host.provider_handle().await,
            run_payload(
                "web-split-config-ref-loop",
                &format!("TURN_LOAD_EXCLUDED repeat {round}"),
                &work,
                false,
            ),
        )
        .await?;
        assert_eq!(
            tool_result(&repeat)["error"],
            json!({ "name": "SkillError", "code": "SKILL_NOT_FOUND" })
        );
    }
    host.drain_mirror_releases().await?;
    let (a_refs_after, b_refs_after) = mirror_references(&host).await?;
    assert_post_turn_reference_counts(
        &a_refs_after,
        &a_refs_baseline,
        "A post-config-turn",
        "remoteReferences",
    );
    assert_post_turn_reference_counts(
        &b_refs_after,
        &b_refs_baseline,
        "B post-config-turn",
        "localReferences",
    );

    // Repeated next() in a waterfall listener still invokes A listeners once only.
    std::fs::write(&repeat_flag_split, "repeat")?;
    let snap_before = host.describe_provider().await?["calls"]["dsh.skills.snapshot"]
        .as_u64()
        .unwrap_or(0);
    let repeated = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-config-repeat-next",
            "TURN_PLAIN_CATALOG repeat next.",
            &work,
            false,
        ),
    )
    .await;
    std::fs::remove_file(&repeat_flag_split)?;
    assert!(
        repeated
            .expect_err("repeated next must reject configured turn")
            .to_string()
            .contains("next() called multiple times")
    );
    let snap_after = host.describe_provider().await?["calls"]["dsh.skills.snapshot"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(snap_after - snap_before, 1);

    // B restart replays custom config and exclusions on A and fresh B native registry.
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    wait_fiber_state_tool_config(&host, 0, &config).await?;
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_tool_skill_split_mount_config(
        &wait_fiber_state_tool_config(&host, 2, &config).await?,
        &config,
    );
    assert_only_tool_skill_mirror_routes(&host.describe_plugin().await?);
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(3)
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        json!(3)
    );
    let after_restart_obs = exercise_configured_tool_skill(
        &host.provider_handle().await,
        &split_requests,
        "web-split-config-restarted",
        &work,
    )
    .await?;
    assert_eq!(
        after_restart_obs, native_obs,
        "B restart must replay custom tool-skill config"
    );

    // Explicit A unmount/remount also replays the stored custom config.
    host.unmount_plugin().await?;
    assert_tool_skill_worker_unmounted_clean(&host).await?;
    host.mount_plugin().await?;
    assert_tool_skill_split_mount_config(
        &wait_fiber_state_tool_config(&host, 2, &config).await?,
        &config,
    );
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(3)
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        json!(3)
    );
    let after_remount_obs = exercise_configured_tool_skill(
        &host.provider_handle().await,
        &split_requests,
        "web-split-config-remounted",
        &work,
    )
    .await?;
    assert_eq!(
        after_remount_obs, native_obs,
        "A remount must replay custom tool-skill config"
    );

    // Final disposal and cleanup leave no handles, processes or socket dirs.
    dispose_agents(&host.provider_handle().await).await?;
    host.drain_mirror_releases().await?;
    let (a_pre_unmount, b_pre_unmount) = mirror_references(&host).await?;
    host.unmount_plugin().await?;
    let a_unmounted = host.describe_plugin().await?;
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["nativeDependencies"], json!([]));
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], json!(0));
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], json!(0));
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(0)
    );
    assert_reference_leq(
        &a_unmounted["mirror"]["references"],
        &a_pre_unmount,
        "A unmount",
    );
    let b_unmounted = host.describe_provider().await?;
    assert_reference_leq(&b_unmounted["references"], &b_pre_unmount, "B unmount");
    for key in ["pinnedRemoteHandles", "pendingReleases", "failedReleases"] {
        assert_eq!(a_unmounted["mirror"]["references"][key], json!(0));
        assert_eq!(b_unmounted["references"][key], json!(0));
    }

    let restarted_pid = restarted.pid;
    host.stop_provider().await?;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted_pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&first_provider.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_tool_skill_config_admission_descriptors_and_invalid_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    prepare_configured_workdir(&work)?;
    let home = temp.path().join("home");
    std::fs::create_dir(&home)?;
    let overlay = write_web_overlay_with_tool_config(
        &temp.path().join("tool-skill-admission.patch.yml"),
        &dsh_root,
        false,
        false,
        &temp.path().join("repeat.flag"),
        &default_tool_skill_config(),
    )?;
    let host = DshHost::start_component_unmounted(
        temp.path().join("interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        web_spec(
            &node,
            &dsh_root,
            &overlay,
            &home,
            &work,
            &temp.path().join("requests.jsonl"),
        ),
        SplitComponent::ToolSkill,
    )
    .await?;
    let plugin = host.plugin_handle();
    let plugin_pid = host.plugin_worker().pid;
    let provider_pid = host.provider_worker().await.pid;
    let mut guard = KillOnDrop(vec![plugin_pid, provider_pid]);

    assert_tool_skill_worker_unmounted_clean(&host).await?;

    // Partial configs fill exact upstream defaults; boundary values mount and unmount cleanly.
    for (supplied, expected) in [
        (json!({}), default_tool_skill_config()),
        (
            json!({ "catalogDescriptionMaxLength": 24 }),
            json!({ "catalogDescriptionMaxLength": 24, "excludedSkills": [] }),
        ),
        (
            json!({ "excludedSkills": [EXCLUDED_SKILL] }),
            json!({ "catalogDescriptionMaxLength": 500, "excludedSkills": [EXCLUDED_SKILL] }),
        ),
        (
            json!({ "catalogDescriptionMaxLength": 3, "excludedSkills": ["a", "skill-2"] }),
            json!({ "catalogDescriptionMaxLength": 3, "excludedSkills": ["a", "skill-2"] }),
        ),
        (
            json!({ "catalogDescriptionMaxLength": 9007199254740991i64 }),
            json!({ "catalogDescriptionMaxLength": 9007199254740991i64, "excludedSkills": [] }),
        ),
    ] {
        let mounted = plugin
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                tool_skill_mount_payload(&supplied),
                call_options(Duration::from_secs(30)),
            )
            .await?;
        assert_eq!(mounted["config"], expected, "normalized config mismatch");
        wait_fiber_state_tool_config(&host, 2, &expected).await?;
        host.unmount_plugin().await?;
        assert_tool_skill_worker_unmounted_clean(&host).await?;
    }

    let invalid_configs = vec![
        json!({ "catalogDescriptionMaxLength": 2 }),
        json!({ "catalogDescriptionMaxLength": 1 }),
        json!({ "catalogDescriptionMaxLength": 0 }),
        json!({ "catalogDescriptionMaxLength": -3 }),
        json!({ "catalogDescriptionMaxLength": 2.5 }),
        json!({ "catalogDescriptionMaxLength": "24" }),
        json!({ "catalogDescriptionMaxLength": null }),
        json!({ "catalogDescriptionMaxLength": true }),
        json!({ "catalogDescriptionMaxLength": [] }),
        json!({ "catalogDescriptionMaxLength": {} }),
        json!({ "catalogDescriptionMaxLength": 9007199254740992i64 }),
        json!({ "catalogDescriptionMaxLength": 1e21 }),
        json!({ "excludedSkills": null }),
        json!({ "excludedSkills": "alpha-skill" }),
        json!({ "excludedSkills": {} }),
        json!({ "excludedSkills": [""] }),
        json!({ "excludedSkills": ["-alpha"] }),
        json!({ "excludedSkills": ["alpha-"] }),
        json!({ "excludedSkills": ["alpha--beta"] }),
        json!({ "excludedSkills": ["Alpha"] }),
        json!({ "excludedSkills": ["alpha_beta"] }),
        json!({ "excludedSkills": ["alpha beta"] }),
        json!({ "excludedSkills": ["alpha/beta"] }),
        json!({ "excludedSkills": ["alpha.skill"] }),
        json!({ "excludedSkills": ["alpha\n"] }),
        json!({ "excludedSkills": [" alpha"] }),
        json!({ "excludedSkills": ["中文-skill"] }),
        json!({ "excludedSkills": [123] }),
        json!({ "excludedSkills": [null] }),
        json!({ "excludedSkills": [true] }),
        json!({ "excludedSkills": ["alpha-skill", 42] }),
        json!({ "unknownField": true }),
        json!({ "maxFiles": 1 }),
        json!({ "catalogDescriptionMaxLength": 24, "extra": 0 }),
        json!(42),
        json!([]),
        json!("tool-skill"),
        json!(true),
        Value::Null,
    ];
    for bad in invalid_configs {
        let error = plugin
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                tool_skill_mount_payload(&bad),
                call_options(Duration::from_secs(15)),
            )
            .await
            .expect_err("invalid tool-skill config must be rejected");
        assert_eq!(
            error.code(),
            "invalid_request",
            "config {bad} returned {error}"
        );
        assert_tool_skill_worker_unmounted_clean(&host).await?;
    }

    // Bad descriptor sets and non-empty exports are rejected without fibers or B registrations.
    let mut bad_descriptors = Vec::new();
    let mut missing_one = tool_skill_mount_payload(&default_tool_skill_config());
    missing_one["descriptors"] = json!(TOOL_SKILL_CONTRACTS[..4].to_vec());
    bad_descriptors.push(missing_one);
    let mut provider_descriptor = tool_skill_mount_payload(&default_tool_skill_config());
    provider_descriptor["descriptors"][2]["service"] = json!("dsh.skills.provider");
    bad_descriptors.push(provider_descriptor);
    let mut duplicate_service = tool_skill_mount_payload(&default_tool_skill_config());
    duplicate_service["descriptors"][4] = duplicate_service["descriptors"][0].clone();
    bad_descriptors.push(duplicate_service);
    let mut null_descriptors = tool_skill_mount_payload(&default_tool_skill_config());
    null_descriptors["descriptors"] = Value::Null;
    bad_descriptors.push(null_descriptors);
    let mut bad_exports = tool_skill_mount_payload(&default_tool_skill_config());
    bad_exports["exports"] = json!([{ "service": "dsh.skills" }]);
    bad_descriptors.push(bad_exports);
    bad_descriptors.push(json!({
        "instance": TOOL_SKILL_MOUNT_ID,
        "config": { "catalogDescriptionMaxLength": 24 },
        "descriptors": [
            { "service": "dsh.tools", "version": 1, "methods": [] }
        ]
    }));

    for payload in bad_descriptors {
        let error = plugin
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                payload,
                call_options(Duration::from_secs(15)),
            )
            .await
            .expect_err("invalid tool-skill descriptors must be rejected");
        assert_eq!(error.code(), "invalid_request", "descriptor error: {error}");
        assert_tool_skill_worker_unmounted_clean(&host).await?;
    }

    // Duplicate mount while live fails and leaves the original custom mount intact.
    let live_config =
        json!({ "catalogDescriptionMaxLength": 24, "excludedSkills": [EXCLUDED_SKILL] });
    plugin
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            "mount",
            tool_skill_mount_payload(&live_config),
            call_options(Duration::from_secs(30)),
        )
        .await?;
    for duplicate_config in [
        json!({ "catalogDescriptionMaxLength": 30 }),
        json!({ "catalogDescriptionMaxLength": 0 }),
    ] {
        let error = plugin
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                tool_skill_mount_payload(&duplicate_config),
                call_options(Duration::from_secs(15)),
            )
            .await
            .expect_err("duplicate mount must be rejected");
        assert_eq!(error.code(), "invalid_request");
        assert_tool_skill_split_mount_config(&host.describe_plugin().await?, &live_config);
    }
    host.unmount_plugin().await?;
    assert_tool_skill_worker_unmounted_clean(&host).await?;

    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin_pid));
    assert!(!process_alive(provider_pid));

    // Host-level configured start rejects invalid configs and cleans up both A and B.
    for (index, bad_config) in [
        json!({ "catalogDescriptionMaxLength": 2 }),
        json!({ "catalogDescriptionMaxLength": 9007199254740992i64 }),
        json!({ "excludedSkills": ["Bad Name"] }),
        json!({ "excludedSkills": ["ok-skill", "bad_name"] }),
        json!({ "unknownConfigField": 1 }),
        json!("not-an-object"),
    ]
    .into_iter()
    .enumerate()
    {
        let bad_temp = tempfile::tempdir()?;
        let bad_work = bad_temp.path().join("work");
        std::fs::create_dir(&bad_work)?;
        let bad_home = bad_temp.path().join("home");
        std::fs::create_dir(&bad_home)?;
        let bad_overlay_name = format!(
            "tool-skill-bad-config-{index}-{}.patch.yml",
            std::process::id()
        );
        let bad_overlay = write_web_overlay_with_tool_config(
            &bad_temp.path().join(&bad_overlay_name),
            &dsh_root,
            false,
            false,
            &bad_temp.path().join("repeat.flag"),
            &default_tool_skill_config(),
        )?;
        let bad_interop_root = bad_temp.path().join("interop");
        let error = DshHost::start_component_configured(
            &bad_interop_root,
            plugin_worker_spec(
                &node,
                &manifest_path("node/worker.mjs"),
                &bad_work,
                &dsh_root,
            ),
            web_spec(
                &node,
                &dsh_root,
                &bad_overlay,
                &bad_home,
                &bad_work,
                &bad_temp.path().join("requests.jsonl"),
            ),
            SplitComponent::ToolSkill,
            bad_config.clone(),
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("start_component_configured accepted bad config {bad_config}"));
        assert!(
            error.to_string().contains("invalid_request")
                || error.to_string().contains("tool-skill"),
            "unexpected configured mount error for {bad_config}: {error}"
        );
        assert!(
            !any_process_args_contain(&bad_overlay_name),
            "failed configured host start left B process running for {bad_overlay_name}"
        );
        assert!(
            !any_process_with_cwd(&bad_work),
            "failed configured host start left a worker process with cwd {bad_work:?}"
        );
        let remaining = std::fs::read_dir(&bad_interop_root)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(
            remaining, 0,
            "failed configured host start left interop sockets/dirs behind"
        );
    }
    Ok(())
}

fn run_payload_injection_text(result: &Value, turn_requests: &[Value]) -> TestResult<String> {
    assert_eq!(turn_requests.len(), 1);
    let messages = turn_requests[0]["messages"]
        .as_array()
        .expect("request messages");
    let invocation_idx = message_index_containing(messages, USER_ONLY_BODY_MARKER)
        .ok_or("model request missing injected user-only body marker")?;
    let catalog_idx = message_index_containing(messages, "<available_skills>")
        .ok_or("model request missing composed available_skills catalog")?;
    assert!(
        catalog_idx < invocation_idx,
        "catalog listener must run inside first listener's next() and compose before its appended injection: catalog={catalog_idx} invocation={invocation_idx}"
    );
    assert_eq!(
        assistant_text(result["events"].as_array().unwrap()),
        FINAL_TEXT
    );
    let events = result["events"].as_array().unwrap();
    let injection_event = events
        .iter()
        .find(|event| event["data"]["source"]["kind"] == "skill-invocation")
        .expect("session must record skill-invocation message");
    assert_eq!(injection_event["data"]["source"]["name"], USER_ONLY_SKILL);
    assert_eq!(
        injection_event["data"]["source"]["form"], "instructions",
        "user-only injection uses instructions form"
    );
    Ok(injection_event["data"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "text")
        .map(|block| block["text"].as_str().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(""))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in live DeepSeek API skill loader check"]
async fn real_deepseek_web_native_split_and_restarted_tool_skill() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    prepare_workdir(&work)?;
    let prompt = format!(
        "Call the skill tool exactly once with name \"{ALPHA_SKILL}\" and no other tool. After receiving the skill body, reply exactly {REAL_FINAL_TEXT}."
    );
    let unused_requests = temp.path().join("unused-real-requests.jsonl");
    let repeat_flag = temp.path().join("unused-repeat.flag");

    let native_home = temp.path().join("real-native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay(
        &temp.path().join("real-tool-skill-native.patch.yml"),
        &dsh_root,
        true,
        true,
        &repeat_flag,
    )?;
    assert!(!std::fs::read_to_string(&native_overlay)?.contains("mock-llm"));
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
    let native_root = temp.path().join("real-native-interop");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let native_id = native_worker.id().to_owned();
    let native = run_agent(
        &native_worker,
        run_payload("web-real-native-skill", &prompt, &work, true),
    )
    .await?;
    assert_real_skill_turn(&native);
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    let split_home = temp.path().join("real-split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = write_web_overlay(
        &temp.path().join("real-tool-skill-split.patch.yml"),
        &dsh_root,
        false,
        true,
        &repeat_flag,
    )?;
    assert!(!std::fs::read_to_string(&split_overlay)?.contains("mock-llm"));
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &unused_requests,
    );
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let split_root = temp.path().join("real-split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolSkill,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    assert_tool_skill_split_mount(&host.describe_plugin().await?);

    let first = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-skill", &prompt, &work, true),
    )
    .await?;
    assert_real_skill_turn(&first);

    host.stop_provider().await?;
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_tool_skill_split_mount(&wait_fiber_state(&host, 2).await?);
    let after = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-skill-restarted", &prompt, &work, true),
    )
    .await?;
    assert_real_skill_turn(&after);

    dispose_agents(&host.provider_handle().await).await?;
    host.unmount_plugin().await?;
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
    host.stop_provider().await?;
    let restarted_pid = restarted.pid;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted_pid));
    Ok(())
}

fn assert_real_skill_turn(result: &Value) {
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(
        calls.len(),
        1,
        "expected exactly one real skill tool call: {calls:?}"
    );
    assert_eq!(calls[0]["data"]["name"], "skill");
    let call_args: Value = serde_json::from_str(
        calls[0]["data"]["arguments"]
            .as_str()
            .expect("tool call arguments JSON string"),
    )
    .expect("valid tool arguments JSON");
    assert_eq!(call_args["name"], ALPHA_SKILL);
    let data = tool_result(result);
    assert_ne!(data["message"]["isError"], true);
    assert!(tool_result_text(data).contains(ALPHA_BODY_MARKER));
    assert!(
        assistant_text(events).contains(REAL_FINAL_TEXT),
        "real final text should match requested marker: {}",
        assistant_text(events)
    );
}
