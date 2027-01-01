//! Root-registration comparison for original `@deepseek-ai/dsh-tool-ask-user`
//! legacy mode in A against native B's Web Agent and native UserQuestionService.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshHost, SplitComponent, TOOL_ASK_USER_MOUNT_ID, WEB_AGENT_TEST_CONTRACT,
    WebProviderWorkerOptions,
    contracts::{TOOL_ASK_USER_CONTRACTS, USER_QUESTIONS_CONTRACT},
    default_dsh_root, default_tool_ask_user_config, plugin_worker_spec, web_agent_test_contract,
    web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, Interop, InteropError, WorkerHandle, WorkerSpec};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const FINAL_TEXT: &str = "AIOS_DSH_WEB_ASK_USER_FINAL_7B2C4D";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_ASK_USER_DONE";
const RUN_TIMEOUT: Duration = Duration::from_secs(180);
const EXPECTED_STRUCTURED_JSON: &str = "{\"answers\":[{\"id\":\"color\",\"selected\":[\"Blue\"]},{\"id\":\"toppings\",\"selected\":[\"Cheese\",\"Basil\"]},{\"id\":\"style\",\"selected\":[],\"custom\":\"custom-note\"},{\"id\":\"skipme\",\"selected\":[]}]}";
const EXPECTED_AUTO_JSON: &str = "{\"answers\":[{\"id\":\"color\",\"selected\":[\"Red\"]},{\"id\":\"toppings\",\"selected\":[\"Cheese\",\"Olives\"]},{\"id\":\"style\",\"selected\":[\"Compact\"]},{\"id\":\"skipme\",\"selected\":[],\"custom\":\"AIOS scripted custom answer\"}]}";
const PENDING_NOTICE: &str = "No answer batch arrived before the timeout. This is pending, not a skipped answer. Continue useful independent work. The user can still answer; their reply will be a user message identified as answer_to_pending_question with this callId and the original questions. Do not treat this as permission.";
const TIMED_DESCRIPTION: &str = "Ask brief, direct, self-contained questions about missing information, preferences, or decisions. Use user-facing terms; assume no knowledge of background work or internal names. Use distinct stable question IDs. An answer item with empty selected and no custom means the user skipped that question: continue without it, do not ask it again, and do not treat the skip as permission. A pending result instead means no answer batch arrived before the timeout and the user can still answer.";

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

fn standard_preset_without_ask_user(dsh_root: &Path) -> TestResult<String> {
    let source = std::fs::read_to_string(
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml"),
    )?;
    let selected =
        "          - id: tool-ask-user\n            name: '@deepseek-ai/dsh-tool-ask-user'\n";
    assert_eq!(
        source.matches(selected).count(),
        1,
        "the pinned Web standard preset must contain exactly one tool-ask-user row"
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
    assert!(!patch.contains("- id: tool-ask-user\n"));
    assert!(!patch.contains("@deepseek-ai/dsh-tool-ask-user"));
    assert!(patch.contains("- id: tool-todo\n"));
    assert!(patch.contains("- id: present\n"));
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

fn write_web_overlay(
    overlay: &Path,
    dsh_root: &Path,
    native_root_ask_user: bool,
    real: bool,
    calls: &[Value],
) -> TestResult<PathBuf> {
    write_web_overlay_full(
        overlay,
        dsh_root,
        native_root_ask_user,
        real,
        Some(json!({ "calls": calls })),
        "legacy",
        120,
    )
}

fn write_web_overlay_full(
    overlay: &Path,
    dsh_root: &Path,
    native_root_ask_user: bool,
    real: bool,
    script: Option<Value>,
    ask_mode: &str,
    ask_timeout: i64,
) -> TestResult<PathBuf> {
    let mut yaml = standard_preset_without_ask_user(dsh_root)?;
    yaml.push_str(&format!(
        "- insert:\n    - id: tool-ask-user\n      name: '@deepseek-ai/dsh-tool-ask-user'\n      disabled: {}\n      config:\n        mode: {ask_mode}\n        timeout: {ask_timeout}\n",
        if native_root_ask_user { "false" } else { "true" }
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
        let script = script.unwrap_or_else(|| json!({ "calls": [] }));
        let script_body = if let Some(rules) = script.get("rules") {
            format!("rules: {}", serde_json::to_string(rules)?)
        } else {
            format!("calls: {}", serde_json::to_string(&script["calls"])?)
        };
        yaml.push_str(&format!(
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          {script_body}\n          finalText: '{}'\n",
            manifest_path("tests/fixtures/mock-llm.mjs").display(),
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

fn ask_questions_arguments() -> Value {
    json!({
        "questions": [
            {
                "id": "color",
                "question": "Pick a color",
                "header": "Color",
                "options": [{ "label": "Red" }, { "label": "Blue" }],
                "multi_select": false
            },
            {
                "id": "toppings",
                "question": "Pick toppings",
                "options": [{ "label": "Cheese" }, { "label": "Olives" }, { "label": "Basil" }],
                "multi_select": true
            },
            {
                "id": "style",
                "question": "Pick style",
                "options": [{ "label": "Compact" }, { "label": "Detailed" }]
            },
            { "id": "skipme", "question": "Skip this one" }
        ]
    })
}

fn scripted_calls() -> Vec<Value> {
    vec![json!({
        "name": "ask_user_question",
        "arguments": ask_questions_arguments(),
    })]
}

fn structured_answers() -> Value {
    json!([
        { "id": "color", "selected": ["Blue"] },
        { "id": "toppings", "selected": ["Cheese", "Basil"] },
        { "id": "style", "selected": [], "custom": "custom-note" },
        { "id": "skipme", "selected": [] }
    ])
}

fn answer_mode() -> Value {
    json!({ "mode": "answer", "answers": structured_answers() })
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

async fn cancel_agent(
    worker: &WorkerHandle,
    session_id: &str,
    payload: Value,
) -> TestResult<Value> {
    let payload = if payload.is_null() {
        json!({ "sessionId": session_id })
    } else {
        payload
    };
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "cancel",
            payload,
            CallOptions {
                timeout: Some(Duration::from_secs(30)),
                parent_request_id: None,
            },
        )
        .await?)
}

fn run_payload(
    session_id: &str,
    text: &str,
    work: &Path,
    real: bool,
    question_answerer: Value,
) -> Value {
    let mut payload = json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": if real { "deepseek-official" } else { "mock" },
        "model": if real { "deepseek-flash" } else { "scripted-ask-user" },
        "preset": "standard",
        "maxTokens": if real { 512 } else { 128 },
    });
    if real {
        payload["reasoningEffort"] = "off".into();
    }
    if !question_answerer.is_null() {
        payload["questionAnswerer"] = question_answerer;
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

fn count_tool(visible: &[Value], name: &str) -> usize {
    visible
        .iter()
        .filter(|tool| tool.as_str() == Some(name))
        .count()
}

fn tool_result(result: &Value) -> &Value {
    let events = result["events"].as_array().expect("driver events array");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 1, "expected one tool result: {results:?}");
    &results[0]["data"]
}

fn normalized_tool_result(data: &Value) -> Value {
    let mut value = data.clone();
    if let Some(message) = value.get_mut("message").and_then(Value::as_object_mut) {
        message.remove("id");
    }
    value
}

fn tool_result_text(data: &Value) -> String {
    let blocks = data["message"]["content"]
        .as_array()
        .expect("tool result content blocks");
    blocks
        .iter()
        .filter(|block| block["type"] == "text")
        .map(|block| block["text"].as_str().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("")
}

fn assert_common_envelope(result: &Value) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
    let visible = result["visibleTools"].as_array().expect("visible tools");
    assert_eq!(
        count_tool(visible, "ask_user_question"),
        1,
        "Agent must see exactly one ask_user_question tool: {visible:?}"
    );
}

fn assert_structured_turn(
    result: &Value,
    expected_answers: &Value,
    expected_json_text: &str,
    expected_final: &str,
) {
    assert_common_envelope(result);
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected one tool call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "ask_user_question");

    let data = tool_result(result);
    assert_eq!(data["error"], Value::Null);
    assert_ne!(data["message"]["isError"], true, "ask failed: {result:?}");
    assert_eq!(
        tool_result_text(data),
        expected_json_text,
        "tool output JSON text must match exact native serialization including key order"
    );
    let parsed: Value =
        serde_json::from_str(&tool_result_text(data)).expect("tool output must be JSON");
    assert_eq!(parsed, json!({ "answers": expected_answers }));
    assert_eq!(
        assistant_text(events),
        expected_final,
        "final assistant response must be exact"
    );
}

fn assert_observation(observation: &Value, session_id: &str, expected_answers: &Value) {
    assert_eq!(observation["sessionId"], session_id);
    assert_eq!(observation["agentId"], session_id, "real Agent id expected");
    assert_eq!(
        observation["exactAgent"], true,
        "exact native Agent instance expected"
    );
    assert_eq!(
        observation["waitPresent"], false,
        "legacy ask must not carry wait"
    );
    assert_eq!(observation["wait"], Value::Null);
    assert_eq!(
        observation["timeoutPresent"], false,
        "legacy ask must not carry timeout"
    );
    assert_eq!(observation["timeout"], Value::Null);
    assert_eq!(
        observation["multiSelect"],
        json!([false, true, null, null]),
        "multi_select must map to multiSelect and omitted stays absent"
    );
    assert_eq!(observation["questions"][1]["multiSelect"], true);
    assert_eq!(observation["signal"]["present"], true);
    assert_eq!(observation["signal"]["isAbortSignal"], true);
    assert_eq!(observation["signal"]["abortedAtEntry"], false);
    assert_eq!(observation["answers"], *expected_answers);
}

async fn session_observations(worker: &WorkerHandle, session_id: &str) -> TestResult<Vec<Value>> {
    let described = describe_agents(worker).await?;
    Ok(described["questionObservations"]
        .as_array()
        .expect("questionObservations array")
        .iter()
        .filter(|item| item["sessionId"] == session_id)
        .cloned()
        .collect())
}

async fn wait_for_observation(worker: &WorkerHandle, session_id: &str) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let observations = session_observations(worker, session_id).await?;
            if let Some(first) = observations.first() {
                return Ok(first.clone());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("answerer observation for {session_id} did not appear"))?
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

fn assert_ask_user_split_mount(description: &Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    let mount = &mounts(description)[0];
    assert_eq!(mount["instance"], TOOL_ASK_USER_MOUNT_ID);
    assert_eq!(mount["module"], "@deepseek-ai/dsh-tool-ask-user");
    assert_eq!(mount["config"], json!({ "mode": "legacy", "timeout": 120 }));
    assert_eq!(mount["fiberState"], 2);
    let mut services: Vec<_> = mount["services"]
        .as_array()
        .expect("mount services")
        .iter()
        .map(|service| service.as_str().expect("service name"))
        .collect();
    services.sort_unstable();
    assert_eq!(services, ["dsh.tools", "dsh.userQuestions"]);
    assert_eq!(mount["exports"], json!([]));
}

fn assert_only_ask_user_mirror_routes(description: &Value) {
    let mut mirrored: Vec<_> = description["mirror"]["mirroredServices"]
        .as_array()
        .expect("mirroredServices")
        .iter()
        .map(|item| item["service"].as_str().unwrap_or_default().to_owned())
        .collect();
    mirrored.sort();
    assert_eq!(mirrored, ["dsh.tools", "dsh.userQuestions"]);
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
                    assert_ask_user_split_mount(&description);
                }
                return Ok(description);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("A did not enter native Cordis fiber state {state}"))?
}

async fn mirror_references(host: &DshHost) -> TestResult<(Value, Value)> {
    let a = host.describe_plugin().await?["mirror"]["references"].clone();
    let b = host.describe_provider().await?["references"].clone();
    Ok((a, b))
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

/// Run native hold + cancel and return (run Ok?, error info or null, content text or null, observation).
async fn native_hold_and_cancel(
    worker: &WorkerHandle,
    work: &Path,
) -> TestResult<(bool, Value, String, Value)> {
    let session_id = "web-native-ask-hold-cancel";
    let held_worker = worker.clone();
    let held_work = work.to_path_buf();
    let mut held = tokio::spawn(async move {
        run_agent(
            &held_worker,
            run_payload(
                session_id,
                "Ask and hold until I cancel.",
                &held_work,
                false,
                json!({ "mode": "hold" }),
            ),
        )
        .await
    });
    let observation = tokio::select! {
        result = &mut held => return Err(format!("native hold run finished before cancel: {result:?}").into()),
        value = wait_for_observation(worker, session_id) => value?,
    };
    assert_eq!(observation["answers"], Value::Null);
    cancel_agent(worker, session_id, Value::Null).await?;
    let outcome = tokio::time::timeout(Duration::from_secs(30), &mut held)
        .await
        .map_err(|_| "native hold run did not finish after cancel")??;
    let (ok, error_info, text) = match &outcome {
        Ok(result) => {
            let data = tool_result(result);
            (true, data["error"].clone(), tool_result_text(data))
        }
        Err(error) => (false, Value::String(error.to_string()), String::new()),
    };
    let after = session_observations(worker, session_id).await?;
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0]["answers"],
        Value::Null,
        "hold+cancel must never fabricate an answer"
    );
    assert_eq!(
        after[0]["signal"]["abortedDuringHold"], true,
        "answerer must observe real signal abort"
    );
    Ok((ok, error_info, text, after[0].clone()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_ask_user_parity_cancel_restart_and_cleanup() -> TestResult<()>
{
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-tool-ask-user/lib/index.js")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;

    // Native B baseline: standard preset minus tool-ask-user row, root original enabled.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay(
        &temp.path().join("web-ask-user-native.patch.yml"),
        &dsh_root,
        true,
        false,
        &scripted_calls(),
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

    let native_ok = run_agent(
        &native_worker,
        run_payload(
            "web-native-ask-ok",
            "Ask the user these questions.",
            &work,
            false,
            answer_mode(),
        ),
    )
    .await?;
    assert_structured_turn(
        &native_ok,
        &structured_answers(),
        EXPECTED_STRUCTURED_JSON,
        FINAL_TEXT,
    );
    let native_obs = session_observations(&native_worker, "web-native-ask-ok").await?;
    assert_eq!(native_obs.len(), 1);
    assert_observation(&native_obs[0], "web-native-ask-ok", &structured_answers());
    assert_eq!(native_obs[0]["signal"]["abortedDuringHold"], false);
    assert_eq!(
        describe_agents(&native_worker).await?["rootTools"]
            .as_array()
            .map(|tools| count_tool(tools, "ask_user_question")),
        Some(1)
    );

    // Auto-answer mode (also used by the opt-in live test) selects structured options natively.
    let native_auto = run_agent(
        &native_worker,
        run_payload(
            "web-native-ask-auto",
            "Ask automatically.",
            &work,
            false,
            json!({ "mode": "answer" }),
        ),
    )
    .await?;
    let auto_expected = json!([
        { "id": "color", "selected": ["Red"] },
        { "id": "toppings", "selected": ["Cheese", "Olives"] },
        { "id": "style", "selected": ["Compact"] },
        { "id": "skipme", "selected": [], "custom": "AIOS scripted custom answer" }
    ]);
    assert_structured_turn(&native_auto, &auto_expected, EXPECTED_AUTO_JSON, FINAL_TEXT);

    // NO_PROVIDER parity.
    let native_no_provider = run_agent(
        &native_worker,
        run_payload(
            "web-native-ask-noprovider",
            "No provider case.",
            &work,
            false,
            json!({ "mode": "no-provider" }),
        ),
    )
    .await?;
    let native_np_data = tool_result(&native_no_provider);
    assert_eq!(native_np_data["message"]["isError"], true);
    assert_eq!(native_np_data["error"]["name"], "UserQuestionError");
    assert_eq!(native_np_data["error"]["code"], "NO_PROVIDER");
    assert_eq!(
        tool_result_text(native_np_data),
        "Error: no user-questions answerer accepted the request"
    );
    assert!(
        session_observations(&native_worker, "web-native-ask-noprovider")
            .await?
            .is_empty(),
        "no-provider must run without any test answerer listener"
    );

    // Provider error parity: answerer throws plain Error, native service wraps into UserQuestionError PROVIDER_ERROR.
    let native_provider_err = run_agent(
        &native_worker,
        run_payload(
            "web-native-ask-proverror",
            "Provider error case.",
            &work,
            false,
            json!({ "mode": "provider-error" }),
        ),
    )
    .await?;
    let native_pe_data = tool_result(&native_provider_err);
    assert_eq!(native_pe_data["message"]["isError"], true);
    assert_eq!(native_pe_data["error"]["name"], "UserQuestionError");
    assert_eq!(native_pe_data["error"]["code"], "PROVIDER_ERROR");

    let native_cancel = native_hold_and_cancel(&native_worker, &work).await?;
    let native_desc = describe_agents(&native_worker).await?;
    assert_eq!(native_desc["questionAnswerers"], json!(4));
    assert_eq!(
        native_desc["questionAnswererScopes"],
        json!([
            { "sessionId": "web-native-ask-auto", "mode": "answer", "scopeMatchesAgent": true },
            { "sessionId": "web-native-ask-hold-cancel", "mode": "hold", "scopeMatchesAgent": true },
            { "sessionId": "web-native-ask-ok", "mode": "answer", "scopeMatchesAgent": true },
            { "sessionId": "web-native-ask-proverror", "mode": "provider-error", "scopeMatchesAgent": true }
        ])
    );
    assert_eq!(
        dispose_agents(&native_worker).await?["disposed"]
            .as_array()
            .map(Vec::len),
        Some(5)
    );
    assert_eq!(
        describe_agents(&native_worker).await?["questionAnswerers"],
        json!(0),
        "answerer listeners must be disposed with their Agent"
    );
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split: B root tool-ask-user disabled; A mounts original with default {mode:'legacy',timeout:120}.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = temp.path().join("web-ask-user-split.patch.yml");
    write_web_overlay(&split_overlay, &dsh_root, false, false, &scripted_calls())?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &split_requests,
    );
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolAskUser,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let stale_provider = host.provider_handle().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    let initial_description = host.describe_plugin().await?;
    assert_ask_user_split_mount(&initial_description);
    assert_only_ask_user_mirror_routes(&initial_description);
    assert_eq!(
        host.describe_provider().await?["nativeServices"]
            .as_array()
            .map(|services| services
                .iter()
                .any(|item| item["service"] == "dsh.userQuestions")),
        Some(true),
        "B keeps native UserQuestionService"
    );

    let split_ok = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-ask-ok",
            "Ask the user through split A.",
            &work,
            false,
            answer_mode(),
        ),
    )
    .await?;
    assert_structured_turn(
        &split_ok,
        &structured_answers(),
        EXPECTED_STRUCTURED_JSON,
        FINAL_TEXT,
    );
    // Exact tool output and final response parity against native B root tool.
    assert_eq!(
        tool_result_text(tool_result(&split_ok)),
        tool_result_text(tool_result(&native_ok)),
        "native vs split exact tool JSON text must match"
    );
    assert_eq!(
        normalized_tool_result(tool_result(&split_ok)),
        normalized_tool_result(tool_result(&native_ok)),
        "split tool/result must match native tool/result"
    );
    assert_eq!(
        assistant_text(split_ok["events"].as_array().unwrap()),
        FINAL_TEXT
    );
    let split_obs = session_observations(&host.provider_handle().await, "web-split-ask-ok").await?;
    assert_eq!(split_obs.len(), 1);
    assert_observation(&split_obs[0], "web-split-ask-ok", &structured_answers());
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(1)
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        json!(1)
    );

    let split_auto = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-ask-auto",
            "Ask automatically through split.",
            &work,
            false,
            json!({ "mode": "answer" }),
        ),
    )
    .await?;
    assert_structured_turn(&split_auto, &auto_expected, EXPECTED_AUTO_JSON, FINAL_TEXT);
    assert_eq!(
        normalized_tool_result(tool_result(&split_auto)),
        normalized_tool_result(tool_result(&native_auto))
    );

    let split_no_provider = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-ask-noprovider",
            "No provider through split.",
            &work,
            false,
            json!({ "mode": "no-provider" }),
        ),
    )
    .await?;
    let split_np_data = tool_result(&split_no_provider);
    assert_eq!(split_np_data["message"]["isError"], true);
    assert_eq!(split_np_data["error"]["name"], "UserQuestionError");
    assert_eq!(split_np_data["error"]["code"], "NO_PROVIDER");
    assert_eq!(split_np_data["error"], native_np_data["error"]);
    assert_eq!(
        tool_result_text(split_np_data),
        tool_result_text(native_np_data)
    );
    assert_eq!(
        split_np_data["error"]["code"],
        native_np_data["error"]["code"]
    );
    assert_eq!(
        normalized_tool_result(split_np_data),
        normalized_tool_result(native_np_data),
        "NO_PROVIDER must retain native UserQuestionError name/code/text through real split"
    );
    assert!(
        session_observations(&host.provider_handle().await, "web-split-ask-noprovider")
            .await?
            .is_empty(),
        "split no-provider must also run without any test answerer listener"
    );

    let split_provider_err = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-ask-proverror",
            "Provider error through split.",
            &work,
            false,
            json!({ "mode": "provider-error" }),
        ),
    )
    .await?;
    let split_pe_data = tool_result(&split_provider_err);
    assert_eq!(split_pe_data["message"]["isError"], true);
    assert_eq!(split_pe_data["error"]["name"], "UserQuestionError");
    assert_eq!(split_pe_data["error"]["code"], "PROVIDER_ERROR");
    assert_eq!(split_pe_data["error"], native_pe_data["error"]);
    assert_eq!(
        tool_result_text(split_pe_data),
        tool_result_text(native_pe_data)
    );
    assert_eq!(
        normalized_tool_result(split_pe_data),
        normalized_tool_result(native_pe_data),
        "provider error must retain native UserQuestionError name/code/text through real split"
    );
    let pe_obs =
        session_observations(&host.provider_handle().await, "web-split-ask-proverror").await?;
    let split_scopes_desc = describe_agents(&host.provider_handle().await).await?;
    assert_eq!(split_scopes_desc["questionAnswerers"], json!(3));
    assert_eq!(
        split_scopes_desc["questionAnswererScopes"],
        json!([
            { "sessionId": "web-split-ask-auto", "mode": "answer", "scopeMatchesAgent": true },
            { "sessionId": "web-split-ask-ok", "mode": "answer", "scopeMatchesAgent": true },
            { "sessionId": "web-split-ask-proverror", "mode": "provider-error", "scopeMatchesAgent": true }
        ])
    );
    assert_eq!(pe_obs.len(), 1);
    assert_eq!(pe_obs[0]["answers"], Value::Null);
    assert_eq!(pe_obs[0]["mode"], "provider-error");

    // Strict questionAnswerer and cancel validation on B's test driver.
    for bad_answerer in [
        json!({ "mode": "forward" }),
        json!({ "mode": "answer", "unknown": true }),
        json!({ "mode": "answer", "answers": [{ "id": "x" }] }),
        json!({ "mode": "hold", "delayMs": 10 }),
    ] {
        let error = run_agent(
            &host.provider_handle().await,
            run_payload("bad-answerer", "bad", &work, false, bad_answerer),
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("invalid_request"),
            "unexpected error: {error}"
        );
    }
    for bad_cancel in [
        json!({}),
        json!({ "sessionId": "web-split-ask-ok", "extra": 1 }),
        json!({ "sessionId": "does-not-exist" }),
    ] {
        let error = cancel_agent(&host.provider_handle().await, "", bad_cancel)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("invalid_request"),
            "unexpected cancel error: {error}"
        );
    }

    // Split hold + real agent.cancel({kind:'user'}) parity with native hold+cancel.
    let held_provider = host.provider_handle().await;
    let held_work = work.clone();
    let mut split_held = tokio::spawn(async move {
        run_agent(
            &held_provider,
            run_payload(
                "web-split-ask-hold-cancel",
                "Ask and hold until split cancel.",
                &held_work,
                false,
                json!({ "mode": "hold" }),
            ),
        )
        .await
    });
    let poll_provider = host.provider_handle().await;
    let held_observation = tokio::select! {
        result = &mut split_held => return Err(format!("split hold run finished before cancel: {result:?}").into()),
        value = wait_for_observation(&poll_provider, "web-split-ask-hold-cancel") => value?,
    };
    assert_eq!(held_observation["answers"], Value::Null);
    assert_eq!(held_observation["signal"]["abortedAtEntry"], false);
    cancel_agent(
        &host.provider_handle().await,
        "web-split-ask-hold-cancel",
        Value::Null,
    )
    .await?;
    let split_cancel_outcome = match tokio::time::timeout(Duration::from_secs(30), &mut split_held)
        .await
    {
        Ok(inner) => inner?,
        Err(_) => {
            let split_observations =
                session_observations(&host.provider_handle().await, "web-split-ask-hold-cancel")
                    .await?;
            let b_references = host.describe_provider().await?["references"].clone();
            let a_references = host.describe_plugin().await?["mirror"]["references"].clone();
            return Err(format!(
                    "split hold run did not finish after cancel; native cancel ok={} err={} text={}; split observations={split_observations:?}; B references={b_references}; A references={a_references}",
                    native_cancel.0, native_cancel.1, native_cancel.2
                )
                .into());
        }
    };
    let (split_ok_flag, split_err_info, split_text) = match &split_cancel_outcome {
        Ok(result) => {
            let data = tool_result(result);
            (true, data["error"].clone(), tool_result_text(data))
        }
        Err(error) => (false, Value::String(error.to_string()), String::new()),
    };
    assert_eq!(
        (split_ok_flag, split_err_info.clone(), split_text.clone()),
        (
            native_cancel.0,
            native_cancel.1.clone(),
            native_cancel.2.clone()
        ),
        "native/split hold+cancel outcome parity"
    );
    let after_cancel_obs =
        session_observations(&host.provider_handle().await, "web-split-ask-hold-cancel").await?;
    assert_eq!(after_cancel_obs.len(), 1);
    assert_eq!(after_cancel_obs[0]["answers"], Value::Null);
    assert_eq!(after_cancel_obs[0]["signal"]["abortedDuringHold"], true);

    // Genuine in-flight B stop while legacy ask is held in B's answerer.
    let in_flight_provider = host.provider_handle().await;
    let in_flight_work = work.clone();
    let mut in_flight = tokio::spawn(async move {
        run_agent(
            &in_flight_provider,
            run_payload(
                "web-split-ask-inflight",
                "Ask and hold across a B crash.",
                &in_flight_work,
                false,
                json!({ "mode": "hold" }),
            ),
        )
        .await
    });
    let in_flight_poll = host.provider_handle().await;
    tokio::select! {
        result = &mut in_flight => return Err(format!("in-flight ask finished before B stop: {result:?}").into()),
        _ = wait_for_observation(&in_flight_poll, "web-split-ask-inflight") => {}
    }
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    let _ = tokio::time::timeout(Duration::from_secs(30), &mut in_flight).await;
    let pending = wait_fiber_state(&host, 0).await?;
    assert_eq!(
        pending["mounts"][0]["config"],
        json!({ "mode": "legacy", "timeout": 120 })
    );

    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    let active_after_restart = wait_fiber_state(&host, 2).await?;
    assert_ask_user_split_mount(&active_after_restart);
    assert_only_ask_user_mirror_routes(&active_after_restart);
    assert!(
        session_observations(&host.provider_handle().await, "web-split-ask-inflight")
            .await?
            .is_empty(),
        "restart must never replay the interrupted question"
    );
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(1)
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        json!(1)
    );

    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-ask-after-restart",
            "Fresh question after restart.",
            &work,
            false,
            answer_mode(),
        ),
    )
    .await?;
    assert_structured_turn(
        &after_restart,
        &structured_answers(),
        EXPECTED_STRUCTURED_JSON,
        FINAL_TEXT,
    );
    let restart_obs =
        session_observations(&host.provider_handle().await, "web-split-ask-after-restart").await?;
    assert_eq!(restart_obs.len(), 1);
    assert_observation(
        &restart_obs[0],
        "web-split-ask-after-restart",
        &structured_answers(),
    );
    assert_eq!(
        describe_agents(&host.provider_handle().await).await?["questionObservations"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "only the fresh post-restart question may be observed on the new epoch"
    );

    // Per-turn reference/signal cleanup returns to baseline after warm-up turns.
    for index in 0..2 {
        let warm = run_agent(
            &host.provider_handle().await,
            run_payload(
                &format!("web-split-ask-warm-{index}"),
                "Warm-up reference turn.",
                &work,
                false,
                answer_mode(),
            ),
        )
        .await?;
        assert_structured_turn(
            &warm,
            &structured_answers(),
            EXPECTED_STRUCTURED_JSON,
            FINAL_TEXT,
        );
    }
    host.drain_mirror_releases().await?;
    let (a_refs_baseline, b_refs_baseline) = mirror_references(&host).await?;
    for index in 0..2 {
        let repeat = run_agent(
            &host.provider_handle().await,
            run_payload(
                &format!("web-split-ask-ref-{index}"),
                "Repeat reference cleanup turn.",
                &work,
                false,
                answer_mode(),
            ),
        )
        .await?;
        assert_structured_turn(
            &repeat,
            &structured_answers(),
            EXPECTED_STRUCTURED_JSON,
            FINAL_TEXT,
        );
    }
    host.drain_mirror_releases().await?;
    let (a_refs_after, b_refs_after) = mirror_references(&host).await?;
    // fetch fresh after drain

    // Per-turn signals, pins and release queues return exactly to baseline; the
    // only allowed delta is one canonical Agent handle per newly created live Agent.
    assert_eq!(
        a_refs_after["localReferences"],
        a_refs_baseline["localReferences"]
    );
    assert_eq!(
        b_refs_after["remoteReferences"],
        b_refs_baseline["remoteReferences"]
    );
    let b_local_before = b_refs_baseline["localReferences"].as_u64().unwrap();
    let b_local_after = b_refs_after["localReferences"].as_u64().unwrap();
    let a_remote_before = a_refs_baseline["remoteReferences"].as_u64().unwrap();
    let a_remote_after = a_refs_after["remoteReferences"].as_u64().unwrap();
    assert_eq!(
        b_local_after - b_local_before,
        2,
        "one canonical Agent handle per new live Agent on B"
    );
    assert_eq!(
        a_remote_after - a_remote_before,
        2,
        "one canonical Agent proxy per new live Agent on A"
    );

    // Stale provider epoch, forged/stale references and out-of-contract methods are denied.
    let stale_error = stale_provider
        .call(
            "dsh.userQuestions",
            "1",
            "ask",
            json!({ "args": [{ "questions": [] }] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale_error.code(),
        "binding_retired" | "worker_stopped" | "permission_denied" | "dependency_unavailable"
    ));
    for (service, method) in [
        ("dsh.userQuestions", "answer"),
        ("dsh.userQuestions", "attachWait"),
        ("dsh.userQuestions", "watchTimeout"),
        ("dsh.userQuestions", "holdTimeout"),
        ("dsh.userQuestions", "request"),
        ("dsh.userQuestions", "waterfall"),
        ("user-questions/request", "ask"),
        ("dsh.tools", "setRoot"),
    ] {
        let error = host
            .plugin_handle()
            .call(
                service,
                "1",
                method,
                json!({ "args": [{ "questions": [] }] }),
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
    let forged_signal = host
        .plugin_handle()
        .call(
            "dsh.userQuestions",
            "1",
            "ask",
            json!({ "args": [{
                "questions": [{ "id": "forged", "question": "forged" }],
                "signal": { "$aiosRef": {
                    "kind": "signal",
                    "owner": restarted.id,
                    "ownerEpoch": restarted.epoch,
                    "token": "forged-ask-signal",
                    "sync": false,
                } }
            }] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        forged_signal.code(),
        "permission_denied" | "binding_retired" | "invalid_request"
    ));
    let stale_signal = host
        .plugin_handle()
        .call(
            "dsh.userQuestions",
            "1",
            "ask",
            json!({ "args": [{
                "questions": [{ "id": "stale", "question": "stale" }],
                "signal": { "$aiosRef": {
                    "kind": "signal",
                    "owner": restarted.id,
                    "ownerEpoch": first_provider.epoch,
                    "token": "stale-epoch-signal",
                    "sync": false,
                } }
            }] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale_signal.code(),
        "permission_denied" | "binding_retired"
    ));

    // Agent disposal removes Agent-scope answerer listeners; unmount disposes tool registration.
    let pre_cleanup_desc = describe_agents(&host.provider_handle().await).await?;
    assert!(pre_cleanup_desc["questionAnswerers"].as_u64().unwrap_or(0) > 0);
    dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        describe_agents(&host.provider_handle().await).await?["questionAnswerers"],
        json!(0)
    );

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
            "ask_user_question",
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
    let obs_before_unmounted_turn =
        describe_agents(&host.provider_handle().await).await?["questionObservations"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0);
    let after_unmount = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-ask-after-unmount",
            "Attempt ask_user_question after unmount.",
            &work,
            false,
            answer_mode(),
        ),
    )
    .await?;
    assert_eq!(
        after_unmount["visibleTools"]
            .as_array()
            .map(|tools| count_tool(tools, "ask_user_question")),
        Some(0)
    );
    assert_eq!(
        tool_result(&after_unmount)["message"]["isError"],
        json!(true),
        "after unmount the model's ask_user_question call must not reach A's disposed tool"
    );
    assert_eq!(
        describe_agents(&host.provider_handle().await).await?["questionObservations"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        obs_before_unmounted_turn,
        "unmounted tool must not produce further question requests"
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

/// Opt-in 31s human-wait proof: no 30s cutoff on codec, endpoint or kernel routes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in 31s human wait check"]
async fn scripted_ask_user_answer_after_thirty_one_seconds() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let overlay = write_web_overlay(
        &temp.path().join("web-ask-user-31s.patch.yml"),
        &dsh_root,
        false,
        false,
        &scripted_calls(),
    )?;
    let home = temp.path().join("home");
    std::fs::create_dir(&home)?;
    let host = DshHost::start_component(
        &temp.path().join("interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        web_spec(
            &node,
            &dsh_root,
            &overlay,
            &home,
            &work,
            &temp.path().join("requests.jsonl"),
        ),
        SplitComponent::ToolAskUser,
    )
    .await?;
    let pid_b = host.provider_worker().await.pid;
    let mut guard = KillOnDrop(vec![host.plugin_worker().pid, pid_b]);

    let started = Instant::now();
    let result = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-ask-31s",
            "Hold answer for 31 seconds.",
            &work,
            false,
            json!({ "mode": "answer", "answers": structured_answers(), "delayMs": 31_000 }),
        ),
    )
    .await?;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(31),
        "ask returned before 31s: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(120),
        "ask took unexpectedly long: {elapsed:?}"
    );
    assert_structured_turn(
        &result,
        &structured_answers(),
        EXPECTED_STRUCTURED_JSON,
        FINAL_TEXT,
    );
    let observations =
        session_observations(&host.provider_handle().await, "web-split-ask-31s").await?;
    assert_eq!(observations.len(), 1);
    assert_observation(&observations[0], "web-split-ask-31s", &structured_answers());
    assert_eq!(observations[0]["signal"]["abortedAfterDelay"], json!(false));

    host.drain_mirror_releases().await?;
    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(pid_b));
    Ok(())
}

fn assert_real_ask_turn(result: &Value) {
    assert_common_envelope(result);
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(
        calls.len(),
        1,
        "real model must call ask_user_question exactly once: {calls:?}"
    );
    assert_eq!(calls[0]["data"]["name"], "ask_user_question");
    assert_ne!(
        tool_result(result)["message"]["isError"],
        true,
        "real ask_user_question result must succeed: {}",
        tool_result(result)
    );
    let parsed: Value = serde_json::from_str(&tool_result_text(tool_result(result)))
        .expect("ask_user_question output must be JSON");
    assert!(
        parsed["answers"]
            .as_array()
            .is_some_and(|answers| !answers.is_empty())
    );
    assert!(
        assistant_text(events).contains(REAL_FINAL_TEXT),
        "real final marker missing: {}",
        assistant_text(events)
    );
}

/// Opt-in live API evidence: native, split and restarted split with auto-answered
/// structured question, reasoning off, maxTokens 512 and no mock provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_split_and_restarted_ask_user() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let prompt = format!(
        "Use the ask_user_question tool exactly once with one question id 'choice', header 'Choice', question 'Which option do you prefer?', options=[{{\"label\":\"Option A\"}},{{\"label\":\"Option B\"}}] and no multi_select. Do not call any other tool. After receiving the tool result, reply exactly {REAL_FINAL_TEXT}."
    );
    let unused_requests = temp.path().join("unused-real-requests.jsonl");

    let native_home = temp.path().join("real-native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay(
        &temp.path().join("real-ask-native.patch.yml"),
        &dsh_root,
        true,
        true,
        &[],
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
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-real-native-ask",
            &prompt,
            &work,
            true,
            json!({ "mode": "answer" }),
        ),
    )
    .await?;
    assert_real_ask_turn(&native);
    dispose_agents(&native_worker).await?;
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    let split_home = temp.path().join("real-split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = write_web_overlay(
        &temp.path().join("real-ask-split.patch.yml"),
        &dsh_root,
        false,
        true,
        &[],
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
        SplitComponent::ToolAskUser,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut split_guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_ask_user_split_mount(&host.describe_plugin().await?);

    let first = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-real-split-ask",
            &prompt,
            &work,
            true,
            json!({ "mode": "answer" }),
        ),
    )
    .await?;
    assert_real_ask_turn(&first);

    host.stop_provider().await?;
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    split_guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_ask_user_split_mount(&wait_fiber_state(&host, 2).await?);
    let after = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-real-split-ask-restarted",
            &prompt,
            &work,
            true,
            json!({ "mode": "answer" }),
        ),
    )
    .await?;
    assert_real_ask_turn(&after);

    dispose_agents(&host.provider_handle().await).await?;
    host.unmount_plugin().await?;
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(0)
    );
    host.stop_provider().await?;
    let restarted_pid = restarted.pid;
    host.shutdown().await?;
    split_guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted_pid));
    Ok(())
}

fn timed_case_calls() -> Value {
    let with_timeout = |timeout: Value| {
        let mut args = ask_questions_arguments();
        args["timeout"] = timeout;
        json!({ "name": "ask_user_question", "arguments": args })
    };
    let base_call = || {
        json!({
            "name": "ask_user_question",
            "arguments": ask_questions_arguments(),
        })
    };
    let rules = [
        ("TIMED_CASE_IMMEDIATE", base_call()),
        ("TIMED_CASE_KEYED", with_timeout(json!(-1))),
        ("TIMED_CASE_SHORT", with_timeout(json!(1))),
        ("TIMED_CASE_BAD_ZERO", with_timeout(json!(0))),
        ("TIMED_CASE_BAD_MAX", with_timeout(json!(2147484))),
        ("TIMED_CASE_BAD_FLOAT", with_timeout(json!(1.5))),
        ("TIMED_CASE_HOLD", with_timeout(json!(60))),
    ]
    .into_iter()
    .map(|(when, call)| json!({ "when": when, "calls": [call] }))
    .collect::<Vec<_>>();
    json!({ "rules": rules })
}

fn assert_ask_user_mount_config(description: &Value, expected_config: Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    let mount = &mounts(description)[0];
    assert_eq!(mount["instance"], TOOL_ASK_USER_MOUNT_ID);
    assert_eq!(mount["module"], "@deepseek-ai/dsh-tool-ask-user");
    assert_eq!(mount["config"], expected_config);
    assert_eq!(mount["fiberState"], 2);
    let mut services: Vec<_> = mount["services"]
        .as_array()
        .expect("mount services")
        .iter()
        .map(|service| service.as_str().expect("service name"))
        .collect();
    services.sort_unstable();
    assert_eq!(services, ["dsh.tools", "dsh.userQuestions"]);
    assert_eq!(mount["exports"], json!([]));
    let uq_descriptor = description["mirror"]["mirroredServices"]
        .as_array()
        .expect("mirrored services")
        .iter()
        .find(|item| item["service"] == "dsh.userQuestions")
        .expect("dsh.userQuestions mirrored descriptor");
    assert_eq!(
        uq_descriptor["methods"],
        json!([{ "name": "ask", "sync": false }, { "name": "askTimed", "sync": false }])
    );
}

async fn wait_fiber_state_ask_config(
    host: &DshHost,
    state: u64,
    config: Value,
) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let description = host.describe_plugin().await?;
            let fiber_state = description["mounts"]
                .as_array()
                .and_then(|mounts| mounts.first())
                .and_then(|mount| mount["fiberState"].as_u64());
            if fiber_state == Some(state) {
                if state == 2 {
                    assert_ask_user_mount_config(&description, config.clone());
                }
                return Ok(description);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("A did not enter native Cordis fiber state {state}"))?
}

async fn question_probe(worker: &WorkerHandle, payload: Value) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "questionProbe",
            payload,
            CallOptions {
                timeout: Some(Duration::from_secs(60)),
                parent_request_id: None,
            },
        )
        .await?)
}

fn session_entry<'a>(description: &'a Value, session_id: &str) -> TestResult<&'a Value> {
    description["sessions"]
        .as_array()
        .and_then(|sessions| sessions.iter().find(|entry| entry["id"] == session_id))
        .ok_or_else(|| format!("session {session_id} missing from describe: {description}").into())
}

async fn question_projection(worker: &WorkerHandle, session_id: &str) -> TestResult<Value> {
    let described = describe_agents(worker).await?;
    Ok(session_entry(&described, session_id)?["userQuestionProjection"].clone())
}

async fn wait_for_settled_question(
    worker: &WorkerHandle,
    session_id: &str,
    call_id: &str,
) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let projection = question_projection(worker, session_id).await?;
            if projection["questions"]["settled"]
                .as_array()
                .is_some_and(|settled| settled.iter().any(|item| item["callId"] == call_id))
            {
                return Ok(projection);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("question {call_id} never settled in projection"))?
}

fn expected_projection_questions() -> Value {
    json!([
        {
            "id": "color",
            "question": "Pick a color",
            "header": "Color",
            "options": [{ "label": "Red" }, { "label": "Blue" }],
            "multiSelect": false,
        },
        {
            "id": "toppings",
            "question": "Pick toppings",
            "options": [{ "label": "Cheese" }, { "label": "Olives" }, { "label": "Basil" }],
            "multiSelect": true,
        },
        {
            "id": "style",
            "question": "Pick style",
            "options": [{ "label": "Compact" }, { "label": "Detailed" }],
        },
        { "id": "skipme", "question": "Skip this one" }
    ])
}

fn assert_timed_observation(
    observation: &Value,
    session_id: &str,
    expected_wait: Value,
    answers: Value,
    aborted_during_hold: bool,
) {
    assert_eq!(observation["sessionId"], session_id);
    assert_eq!(observation["agentId"], session_id);
    assert_eq!(observation["exactAgent"], true);
    assert_eq!(observation["waitPresent"], true);
    assert_eq!(observation["wait"], expected_wait);
    assert_eq!(observation["timeoutPresent"], false);
    assert_eq!(observation["timeout"], Value::Null);
    assert_eq!(observation["multiSelect"], json!([false, true, null, null]));
    assert_eq!(observation["signal"]["present"], true);
    assert_eq!(observation["signal"]["isAbortSignal"], true);
    assert_eq!(observation["signal"]["abortedAtEntry"], false);
    assert_eq!(
        observation["signal"]["abortedDuringHold"],
        aborted_during_hold
    );
    assert_eq!(observation["answers"], answers);
}

fn clean_observation(observation: &Value) -> Value {
    json!({
        "agentId": observation["agentId"],
        "exactAgent": observation["exactAgent"],
        "questions": observation["questions"],
        "wait": observation["wait"],
        "waitPresent": observation["waitPresent"],
        "timeout": observation["timeout"],
        "timeoutPresent": observation["timeoutPresent"],
        "multiSelect": observation["multiSelect"],
        "signal": {
            "present": observation["signal"]["present"],
            "isAbortSignal": observation["signal"]["isAbortSignal"],
            "abortedAtEntry": observation["signal"]["abortedAtEntry"],
            "abortedDuringHold": observation["signal"]["abortedDuringHold"],
        },
        "answers": observation["answers"],
    })
}

fn single_tool_call_id(result: &Value) -> TestResult<String> {
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected one tool call: {calls:?}");
    calls[0]["data"]["callId"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "tool/call missing callId".into())
}

async fn assert_timed_tool_schema(
    worker: &WorkerHandle,
    default_timeout: u64,
) -> TestResult<Value> {
    let schema = question_probe(worker, json!({ "op": "toolSchema" })).await?;
    assert_eq!(schema["name"], "ask_user_question");
    assert_eq!(schema["description"], TIMED_DESCRIPTION);
    assert_eq!(
        schema["parameters"]["properties"]["timeout"]["type"],
        "integer"
    );
    assert_eq!(
        schema["parameters"]["properties"]["timeout"]["description"],
        format!(
            "Wait seconds for the entire batch (default {default_timeout}); omit unless the user specifies a duration. Use -1 only when an answer is required before proceeding."
        )
    );
    assert_eq!(
        schema["outputSchema"]["oneOf"].as_array().map(Vec::len),
        Some(2),
        "timed output schema must be the two-branch oneOf: {schema:?}"
    );
    assert_eq!(
        schema["renderPending"],
        json!([{ "type": "text", "text": "{\"pending\":true,\"callId\":\"sample-call\",\"message\":\"sample pending message\"}" }])
    );
    assert_eq!(
        schema["renderAnswers"],
        json!([{ "type": "text", "text": "{\"answers\":[{\"id\":\"q1\",\"selected\":[\"A\"],\"custom\":\"note\"}]}" }])
    );
    Ok(schema)
}

/// Runs the identical scripted timed scenarios on one B Web runtime. For the
/// native baseline B owns the timed tool row; for split B's root row is disabled
/// and A supplies the original timed tool through the mirror.
async fn run_timed_parity_suite(
    worker: &WorkerHandle,
    work: &Path,
    requests_file: &Path,
) -> TestResult<Value> {
    let schema = assert_timed_tool_schema(worker, 30).await?;

    // 1. Immediate timed answer via native askTimed waterfall.
    let immediate_session = "timed-suite-immediate";
    let immediate = run_agent(
        worker,
        run_payload(
            immediate_session,
            "TIMED_CASE_IMMEDIATE",
            work,
            false,
            answer_mode(),
        ),
    )
    .await?;
    assert_structured_turn(
        &immediate,
        &structured_answers(),
        EXPECTED_STRUCTURED_JSON,
        FINAL_TEXT,
    );
    let immediate_call_id = single_tool_call_id(&immediate)?;
    let immediate_obs = session_observations(worker, immediate_session).await?;
    assert_eq!(immediate_obs.len(), 1);
    assert_timed_observation(
        &immediate_obs[0],
        immediate_session,
        json!({ "callId": immediate_call_id, "timed": true }),
        structured_answers(),
        false,
    );
    let immediate_projection = question_projection(worker, immediate_session).await?;
    assert_eq!(immediate_projection["timed"], true);
    assert_eq!(
        immediate_projection["questions"],
        json!({ "active": [], "settled": [{ "callId": immediate_call_id, "answers": structured_answers() }] })
    );

    // 2. timeout: -1 keyed indefinite wait via native ask({wait:{callId}}).
    let keyed_session = "timed-suite-minus-one";
    let keyed = run_agent(
        worker,
        run_payload(
            keyed_session,
            "TIMED_CASE_KEYED",
            work,
            false,
            answer_mode(),
        ),
    )
    .await?;
    assert_structured_turn(
        &keyed,
        &structured_answers(),
        EXPECTED_STRUCTURED_JSON,
        FINAL_TEXT,
    );
    let keyed_call_id = single_tool_call_id(&keyed)?;
    let keyed_obs = session_observations(worker, keyed_session).await?;
    assert_eq!(keyed_obs.len(), 1);
    assert!(
        keyed_obs[0]["wait"].get("timed").is_none(),
        "timeout:-1 wait must not set timed:true"
    );
    assert_timed_observation(
        &keyed_obs[0],
        keyed_session,
        json!({ "callId": keyed_call_id }),
        structured_answers(),
        false,
    );
    let keyed_projection = question_projection(worker, keyed_session).await?;
    assert_eq!(keyed_projection["timed"], true);
    assert_eq!(
        keyed_projection["questions"],
        json!({ "active": [], "settled": [{ "callId": keyed_call_id, "answers": structured_answers() }] })
    );

    // 3. Short foreground timeout -> {pending:true,callId,message}, native continued
    // projection, and late answer through real native UserQuestionService.answer.
    let late_session = "timed-suite-late";
    let started = Instant::now();
    let late = run_agent(
        worker,
        run_payload(
            late_session,
            "TIMED_CASE_SHORT",
            work,
            false,
            json!({ "mode": "hold" }),
        ),
    )
    .await?;
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "short timed wait exceeded bound"
    );
    assert_common_envelope(&late);
    let late_data = tool_result(&late);
    assert_eq!(late_data["error"], Value::Null);
    assert_ne!(
        late_data["message"]["isError"], true,
        "pending is not a tool error: {late_data:?}"
    );
    let late_call_id = single_tool_call_id(&late)?;
    let expected_pending_text = format!(
        "{{\"pending\":true,\"callId\":\"{late_call_id}\",\"message\":{}}}",
        serde_json::to_string(PENDING_NOTICE)?
    );
    assert_eq!(tool_result_text(late_data), expected_pending_text);
    assert_eq!(
        serde_json::from_str::<Value>(&expected_pending_text)?,
        json!({ "pending": true, "callId": late_call_id, "message": PENDING_NOTICE })
    );
    assert_eq!(
        assistant_text(late["events"].as_array().unwrap()),
        FINAL_TEXT
    );

    let late_obs = session_observations(worker, late_session).await?;
    assert_eq!(late_obs.len(), 1);
    assert_timed_observation(
        &late_obs[0],
        late_session,
        json!({ "callId": late_call_id, "timed": true }),
        Value::Null,
        true,
    );
    let pending_projection = question_projection(worker, late_session).await?;
    assert_eq!(pending_projection["timed"], true);
    assert_eq!(
        pending_projection["questions"],
        json!({
            "active": [{ "callId": late_call_id, "questions": expected_projection_questions(), "state": "continued" }],
            "settled": [],
        })
    );

    // Real native answer() gates on the continued projection and validates batch.
    let unknown_answer = question_probe(
        worker,
        json!({
            "op": "answer", "sessionId": late_session, "callId": "no-such-call",
            "answer": { "answers": structured_answers() },
        }),
    )
    .await?;
    assert_eq!(unknown_answer, json!({ "ok": true, "result": false }));

    let bad_answer = question_probe(
        worker,
        json!({
            "op": "answer", "sessionId": late_session, "callId": late_call_id,
            "answer": { "answers": [{ "id": "color", "selected": ["Blue"] }] },
        }),
    )
    .await?;
    assert_eq!(bad_answer["ok"], false);
    assert_eq!(bad_answer["error"]["name"], "UserQuestionError");
    assert_eq!(bad_answer["error"]["code"], "BAD_ANSWER");
    assert_eq!(
        question_projection(worker, late_session).await?,
        pending_projection
    );

    let late_answers = json!([
        { "id": "color", "selected": ["Red"] },
        { "id": "toppings", "selected": ["Olives"] },
        { "id": "style", "selected": ["Detailed"] },
        { "id": "skipme", "selected": [], "custom": "late custom" }
    ]);
    let accepted = question_probe(
        worker,
        json!({
            "op": "answer", "sessionId": late_session, "callId": late_call_id,
            "answer": { "answers": late_answers },
        }),
    )
    .await?;
    assert_eq!(accepted, json!({ "ok": true, "result": true }));
    let settled_projection = wait_for_settled_question(worker, late_session, &late_call_id).await?;
    assert_eq!(
        settled_projection["questions"],
        json!({ "active": [], "settled": [{ "callId": late_call_id, "answers": late_answers }] })
    );
    assert_eq!(
        question_probe(
            worker,
            json!({ "op": "waitIdle", "sessionId": late_session })
        )
        .await?,
        json!({ "ok": true })
    );
    let repeat_answer = question_probe(
        worker,
        json!({
            "op": "answer", "sessionId": late_session, "callId": late_call_id,
            "answer": { "answers": late_answers },
        }),
    )
    .await?;
    assert_eq!(repeat_answer, json!({ "ok": true, "result": false }));
    let logged_requests = std::fs::read_to_string(requests_file)?;
    assert!(
        logged_requests.contains("answer_to_pending_question")
            && logged_requests.contains(&late_call_id),
        "steered late reply must reach a real model request as answer_to_pending_question"
    );

    // 4. Model-supplied invalid timeout argument cases fail before asking service.
    let mut invalid_tool_timeouts = Vec::new();
    for (marker, session_id) in [
        ("TIMED_CASE_BAD_ZERO", "timed-suite-bad-zero"),
        ("TIMED_CASE_BAD_MAX", "timed-suite-bad-max"),
        ("TIMED_CASE_BAD_FLOAT", "timed-suite-bad-float"),
    ] {
        let result = run_agent(
            worker,
            run_payload(session_id, marker, work, false, answer_mode()),
        )
        .await?;
        let data = tool_result(&result);
        assert_eq!(
            data["message"]["isError"], true,
            "invalid timeout must be error result: {data:?}"
        );
        // B's native error metadata checks local ToolArgsError class identity: native
        // B omits `error` for A's cross-process ToolArgsError, while model text is exact.
        assert!(
            data["error"].is_null()
                || (data["error"]["name"] == "ToolArgsError"
                    && data["error"]["code"] == "INVALID_ARGS"),
            "unexpected optional diagnostic error metadata: {data}"
        );
        let text = tool_result_text(data);
        if marker != "TIMED_CASE_BAD_FLOAT" {
            assert_eq!(
                text,
                "Error: invalid arguments: timeout must be -1 or a positive integer up to 2147483 seconds"
            );
        } else {
            assert!(
                text.starts_with("Error: invalid arguments:"),
                "unexpected float error text: {text}"
            );
        }
        assert!(
            session_observations(worker, session_id).await?.is_empty(),
            "invalid timeout must never reach userQuestions answerer"
        );
        let projection = question_projection(worker, session_id).await?;
        assert_eq!(projection["timed"], true);
        assert_eq!(
            projection["questions"],
            json!({ "active": [], "settled": [] })
        );
        invalid_tool_timeouts.push(json!({ "marker": marker, "isError": true, "text": text }));
    }

    // 5. Native UserQuestionService BAD_TIMEOUT taxonomy via narrow probe.
    let mut service_bad_timeouts = Vec::new();
    for timeout_ms in [json!(0), json!(-1), json!(1.5), json!(2147483648i64)] {
        let outcome = question_probe(
            worker,
            json!({ "op": "badTimeout", "sessionId": immediate_session, "timeoutMs": timeout_ms }),
        )
        .await?;
        assert_eq!(
            outcome,
            json!({
                "ok": false,
                "error": {
                    "name": "UserQuestionError",
                    "code": "BAD_TIMEOUT",
                    "message": "timeout must fit a positive platform timer",
                },
            })
        );
        service_bad_timeouts.push(outcome);
    }

    // 6. Duplicate foreground wait rejects with native DUPLICATE_WAIT and cleans up.
    let dup_session = "timed-suite-dup";
    // Create the dup session with a hold answerer via a short ask that will be superseded by direct probe.
    let dup_session_created = run_agent(
        worker,
        run_payload(
            dup_session,
            "TIMED_CASE_SHORT",
            work,
            false,
            json!({ "mode": "hold" }),
        ),
    )
    .await?;
    assert!(tool_result(&dup_session_created)["message"]["isError"] != true);
    let dup = question_probe(
        worker,
        json!({
            "op": "duplicateWait", "sessionId": dup_session,
            "callId": "timed-dup-foreground-wait", "timeoutMs": 30_000,
        }),
    )
    .await?;
    assert_eq!(dup["ok"], true, "duplicateWait probe failed: {dup}");
    assert_eq!(
        dup["secondError"],
        json!({
            "name": "UserQuestionError",
            "code": "DUPLICATE_WAIT",
            "message": "the question call already has a foreground wait",
        })
    );
    assert_eq!(dup["firstOutcome"]["ok"], false);
    assert_eq!(dup["firstOutcome"]["error"]["code"], "ASK_ABORTED");
    assert_eq!(
        dup["third"],
        json!({ "ok": true, "value": { "pending": true, "callId": "timed-dup-foreground-wait" } })
    );

    // 7. Caller cancellation aborts the native foreground wait without pending fabrication.
    let cancel_session = "timed-suite-cancel";
    let cancel_worker = worker.clone();
    let cancel_work = work.to_path_buf();
    let mut cancel_run = tokio::spawn(async move {
        run_agent(
            &cancel_worker,
            run_payload(
                cancel_session,
                "TIMED_CASE_HOLD",
                &cancel_work,
                false,
                json!({ "mode": "hold" }),
            ),
        )
        .await
    });
    let cancel_observation = tokio::select! {
        result = &mut cancel_run => return Err(format!("timed cancel run finished before cancel: {result:?}").into()),
        value = wait_for_observation(worker, cancel_session) => value?,
    };
    assert_eq!(cancel_observation["waitPresent"], true);
    cancel_agent(worker, cancel_session, Value::Null).await?;
    let cancel_outcome = tokio::time::timeout(Duration::from_secs(30), &mut cancel_run)
        .await
        .map_err(|_| "timed run did not finish after caller cancel")??;
    let (cancel_ok, cancel_error_info, cancel_text) = match &cancel_outcome {
        Ok(result) => {
            let data = tool_result(result);
            (true, data["error"].clone(), tool_result_text(data))
        }
        Err(error) => (false, Value::String(error.to_string()), String::new()),
    };
    assert!(
        !cancel_text.contains("\"pending\":true"),
        "caller cancellation must not fabricate a pending result: {cancel_text}"
    );
    let cancel_obs_after = session_observations(worker, cancel_session).await?;
    assert_eq!(cancel_obs_after.len(), 1);
    assert_eq!(cancel_obs_after[0]["answers"], Value::Null);
    assert_eq!(cancel_obs_after[0]["signal"]["abortedDuringHold"], true);
    let cancel_projection = question_projection(worker, cancel_session).await?;
    assert_eq!(cancel_projection["timed"], true);
    assert_eq!(
        cancel_projection["questions"]["settled"],
        json!([]),
        "cancelled question must never settle with fabricated answers"
    );

    Ok(json!({
        "schema": schema,
        "immediate": {
            "tool": normalized_tool_result(tool_result(&immediate)),
            "obs": clean_observation(&immediate_obs[0]),
            "questions": immediate_projection["questions"],
        },
        "keyed": {
            "tool": normalized_tool_result(tool_result(&keyed)),
            "obs": clean_observation(&keyed_obs[0]),
            "questions": keyed_projection["questions"],
        },
        "late": {
            "text": expected_pending_text,
            "obs": clean_observation(&late_obs[0]),
            "settled": settled_projection["questions"],
        },
        "invalidToolTimeouts": invalid_tool_timeouts,
        "serviceBadTimeouts": service_bad_timeouts,
        "duplicateWait": dup,
        "cancel": {
            "ok": cancel_ok,
            "errorInfo": cancel_error_info,
            "text": cancel_text,
            "projectionQuestions": cancel_projection["questions"],
        },
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_timed_ask_user_parity() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;

    // Native B baseline: original timed root tool with timeout 30.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay_full(
        &temp.path().join("web-ask-user-timed-native.patch.yml"),
        &dsh_root,
        true,
        false,
        Some(timed_case_calls()),
        "timed",
        30,
    )?;
    let native_requests = temp.path().join("native-timed-requests.jsonl");
    let native_root = temp.path().join("native-timed-interop");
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

    let native_summary = run_timed_parity_suite(&native_worker, &work, &native_requests).await?;
    assert_eq!(
        describe_agents(&native_worker).await?["questionAnswerers"],
        json!(8)
    );
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split: A mounts original timed tool with configured {mode:'timed',timeout:30}.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = write_web_overlay_full(
        &temp.path().join("web-ask-user-timed-split.patch.yml"),
        &dsh_root,
        false,
        false,
        Some(timed_case_calls()),
        "timed",
        30,
    )?;
    let split_requests = temp.path().join("split-timed-requests.jsonl");
    let host = DshHost::start_component_configured(
        temp.path().join("split-timed-interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        web_spec(
            &node,
            &dsh_root,
            &split_overlay,
            &split_home,
            &work,
            &split_requests,
        ),
        SplitComponent::ToolAskUser,
        json!({ "mode": "timed", "timeout": 30 }),
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, provider.pid]);
    assert_ask_user_mount_config(
        &host.describe_plugin().await?,
        json!({ "mode": "timed", "timeout": 30 }),
    );
    assert_only_ask_user_mirror_routes(&host.describe_plugin().await?);

    let split_provider = host.provider_handle().await;
    let split_summary = run_timed_parity_suite(&split_provider, &work, &split_requests).await?;
    assert_eq!(
        split_summary, native_summary,
        "native and split timed ask_user_question behavior, render and native projections must match exactly"
    );

    // A's mirrored userQuestions proxy actually carried askTimed and keyed ask calls.
    let plugin_description = host.describe_plugin().await?;
    let ask_timed_calls = plugin_description["mirror"]["calls"]["dsh.userQuestions.askTimed"]
        .as_u64()
        .unwrap_or(0);
    let ask_calls = plugin_description["mirror"]["calls"]["dsh.userQuestions.ask"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        ask_timed_calls >= 3,
        "A must invoke mirrored askTimed: {ask_timed_calls}"
    );
    assert!(
        ask_calls >= 1,
        "A must invoke mirrored ask for timeout:-1: {ask_calls}"
    );
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(1)
    );
    assert_eq!(
        plugin_description["mirror"]["callerRegistrations"],
        json!(1)
    );

    // askTimed is authorized on the mirror, while native-only methods stay denied.
    for method in ["answer", "attachWait", "watchTimeout", "holdTimeout"] {
        let error = host
            .plugin_handle()
            .call(
                "dsh.userQuestions",
                "1",
                method,
                json!({ "args": [] }),
                CallOptions::default(),
            )
            .await
            .expect_err("native-only userQuestions method must stay unauthorized");
        assert_eq!(error.code(), "permission_denied", "{method}: {error}");
    }
    for signal_ref in [
        json!({ "kind": "signal", "owner": provider.id, "ownerEpoch": provider.epoch, "token": "forged-timed-signal", "sync": false }),
        json!({ "kind": "signal", "owner": provider.id, "ownerEpoch": provider.epoch - 1, "token": "stale-timed-signal", "sync": false }),
    ] {
        let error = host
            .plugin_handle()
            .call(
                "dsh.userQuestions",
                "1",
                "askTimed",
                json!({ "args": [{
                    "questions": [{ "id": "q", "question": "Q" }],
                    "signal": { "$aiosRef": signal_ref },
                }, "forged-call", 1000] }),
                CallOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.code(),
                "permission_denied"
                    | "binding_retired"
                    | "invalid_request"
                    | "dependency_unavailable"
            ),
            "forged/stale signal on askTimed must be denied: {error}"
        );
    }
    let contract = unified_adapter_dsh::contracts::TOOL_ASK_USER_CONTRACTS;
    assert_eq!(contract[1], USER_QUESTIONS_CONTRACT);

    dispose_agents(&split_provider).await?;
    assert_eq!(
        describe_agents(&split_provider).await?["questionAnswerers"],
        json!(0)
    );
    host.drain_mirror_releases().await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider.pid));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_split_timed_config_replay_restart_remount_and_references() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let home = temp.path().join("home");
    std::fs::create_dir(&home)?;
    let config = json!({ "mode": "timed", "timeout": 7 });
    let overlay = write_web_overlay_full(
        &temp.path().join("timed-replay-split.patch.yml"),
        &dsh_root,
        false,
        false,
        Some(timed_case_calls()),
        "timed",
        30,
    )?;
    let requests = temp.path().join("timed-replay-requests.jsonl");
    let host = DshHost::start_component_configured(
        temp.path().join("interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        web_spec(&node, &dsh_root, &overlay, &home, &work, &requests),
        SplitComponent::ToolAskUser,
        config.clone(),
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_ask_user_mount_config(&host.describe_plugin().await?, config.clone());
    assert_eq!(
        assert_timed_tool_schema(&host.provider_handle().await, 7).await?["parameters"]["properties"]
            ["timeout"]["description"],
        "Wait seconds for the entire batch (default 7); omit unless the user specifies a duration. Use -1 only when an answer is required before proceeding."
    );

    // Warm up reference counters with immediate and short-timeout timed turns.
    for index in 0..2 {
        let warm = run_agent(
            &host.provider_handle().await,
            run_payload(
                &format!("timed-ref-warm-{index}"),
                "TIMED_CASE_IMMEDIATE",
                &work,
                false,
                answer_mode(),
            ),
        )
        .await?;
        assert_structured_turn(
            &warm,
            &structured_answers(),
            EXPECTED_STRUCTURED_JSON,
            FINAL_TEXT,
        );
    }
    let short_warm = run_agent(
        &host.provider_handle().await,
        run_payload(
            "timed-ref-warm-short",
            "TIMED_CASE_SHORT",
            &work,
            false,
            json!({ "mode": "hold" }),
        ),
    )
    .await?;
    assert_ne!(tool_result(&short_warm)["message"]["isError"], true);
    host.drain_mirror_releases().await?;
    let (a_refs_baseline, b_refs_baseline) = mirror_references(&host).await?;

    for index in 0..2 {
        let repeat = run_agent(
            &host.provider_handle().await,
            run_payload(
                &format!("timed-ref-repeat-{index}"),
                "TIMED_CASE_IMMEDIATE",
                &work,
                false,
                answer_mode(),
            ),
        )
        .await?;
        assert_structured_turn(
            &repeat,
            &structured_answers(),
            EXPECTED_STRUCTURED_JSON,
            FINAL_TEXT,
        );
    }
    let short_repeat = run_agent(
        &host.provider_handle().await,
        run_payload(
            "timed-ref-repeat-short",
            "TIMED_CASE_SHORT",
            &work,
            false,
            json!({ "mode": "hold" }),
        ),
    )
    .await?;
    assert_ne!(tool_result(&short_repeat)["message"]["isError"], true);
    host.drain_mirror_releases().await?;
    let (a_refs_after, b_refs_after) = mirror_references(&host).await?;
    for key in [
        "localSignals",
        "remoteSignals",
        "pinnedRemoteHandles",
        "pendingReleases",
        "failedReleases",
    ] {
        assert_eq!(
            a_refs_after[key], a_refs_baseline[key],
            "A ref {key}: {a_refs_after}"
        );
        assert_eq!(
            b_refs_after[key], b_refs_baseline[key],
            "B ref {key}: {b_refs_after}"
        );
    }
    assert_eq!(a_refs_after["pinnedRemoteHandles"], json!(0));
    assert_eq!(b_refs_after["pinnedRemoteHandles"], json!(0));
    assert_eq!(a_refs_after["pendingReleases"], json!(0));
    assert_eq!(b_refs_after["pendingReleases"], json!(0));
    assert_eq!(
        a_refs_after["localReferences"].as_u64().unwrap(),
        a_refs_baseline["localReferences"].as_u64().unwrap()
    );
    assert_eq!(
        b_refs_after["remoteReferences"].as_u64().unwrap(),
        b_refs_baseline["remoteReferences"].as_u64().unwrap()
    );
    assert_eq!(
        b_refs_after["localReferences"].as_u64().unwrap()
            - b_refs_baseline["localReferences"].as_u64().unwrap(),
        3,
        "three new live Agents contribute one canonical Agent handle each on B"
    );
    assert_eq!(
        a_refs_after["remoteReferences"].as_u64().unwrap()
            - a_refs_baseline["remoteReferences"].as_u64().unwrap(),
        3,
        "three new live Agents contribute one canonical Agent proxy each on A"
    );

    // In-flight timed ask is not replayed across B restart, and configured mount replays.
    let inflight_provider = host.provider_handle().await;
    let inflight_work = work.clone();
    let mut inflight = tokio::spawn(async move {
        run_agent(
            &inflight_provider,
            run_payload(
                "timed-inflight-restart",
                "TIMED_CASE_HOLD",
                &inflight_work,
                false,
                json!({ "mode": "hold" }),
            ),
        )
        .await
    });
    let poll_provider = host.provider_handle().await;
    tokio::select! {
        result = &mut inflight => return Err(format!("timed restart hold finished early: {result:?}").into()),
        _ = wait_for_observation(&poll_provider, "timed-inflight-restart") => {}
    }
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    let _ = tokio::time::timeout(Duration::from_secs(30), &mut inflight).await;
    wait_fiber_state_ask_config(&host, 0, config.clone()).await?;

    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_ask_user_mount_config(
        &wait_fiber_state_ask_config(&host, 2, config.clone()).await?,
        config.clone(),
    );
    assert!(
        session_observations(&host.provider_handle().await, "timed-inflight-restart")
            .await?
            .is_empty(),
        "restart must not replay interrupted timed question"
    );
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(1)
    );

    let keyed_after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            "timed-after-restart-keyed",
            "TIMED_CASE_KEYED",
            &work,
            false,
            answer_mode(),
        ),
    )
    .await?;
    assert_structured_turn(
        &keyed_after_restart,
        &structured_answers(),
        EXPECTED_STRUCTURED_JSON,
        FINAL_TEXT,
    );

    // Explicit unmount/remount replays configured timed mode and timeout.
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(0)
    );
    host.mount_plugin().await?;
    assert_ask_user_mount_config(
        &wait_fiber_state_ask_config(&host, 2, config.clone()).await?,
        config.clone(),
    );
    assert_eq!(
        assert_timed_tool_schema(&host.provider_handle().await, 7).await?["outputSchema"]["oneOf"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );

    dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        describe_agents(&host.provider_handle().await).await?["questionAnswerers"],
        json!(0)
    );
    host.drain_mirror_releases().await?;
    let (a_refs_pre_unmount, b_refs_pre_unmount) = mirror_references(&host).await?;
    host.unmount_plugin().await?;
    let a_unmounted = host.describe_plugin().await?;
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], json!(0));
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], json!(0));
    let b_unmounted = host.describe_provider().await?;
    assert_eq!(b_unmounted["nativeRegistrations"], json!(0));
    assert_eq!(
        count_tool(
            b_unmounted["visibleTools"]
                .as_array()
                .map_or(&[][..], Vec::as_slice),
            "ask_user_question"
        ),
        0
    );
    assert_reference_leq(
        &a_unmounted["mirror"]["references"],
        &a_refs_pre_unmount,
        "A timed unmount",
    );
    assert_reference_leq(
        &b_unmounted["references"],
        &b_refs_pre_unmount,
        "B timed unmount",
    );

    let restarted_pid = restarted.pid;
    let restarted_id = restarted.id.clone();
    host.stop_provider().await?;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted_pid));
    assert!(!temp.path().join("interop").join(&plugin.id).exists());
    assert!(!temp.path().join("interop").join(&restarted_id).exists());
    Ok(())
}

async fn worker_mount_ask_user(
    worker: &WorkerHandle,
    config: Value,
) -> Result<Value, InteropError> {
    worker_mount_ask_user_descriptors(worker, config, json!(&TOOL_ASK_USER_CONTRACTS)).await
}

async fn worker_mount_ask_user_descriptors(
    worker: &WorkerHandle,
    config: Value,
    descriptors: Value,
) -> Result<Value, InteropError> {
    worker
        .call(
            "adapter.dsh.worker",
            "1",
            "mount",
            json!({
                "instance": TOOL_ASK_USER_MOUNT_ID,
                "config": config,
                "descriptors": descriptors,
            }),
            CallOptions {
                timeout: Some(Duration::from_secs(60)),
                parent_request_id: None,
            },
        )
        .await
}

async fn assert_ask_user_worker_unmounted_clean(host: &DshHost) -> TestResult<()> {
    let plugin = host.describe_plugin().await?;
    assert_eq!(plugin["mounts"], json!([]), "stale mount left: {plugin}");
    assert_eq!(plugin["mirror"]["callerRegistrations"], 0);
    assert_eq!(plugin["mirror"]["callerRegistrationOwners"], 0);
    let provider = host.describe_provider().await?;
    assert_eq!(provider["nativeRegistrations"], 0);
    assert_eq!(
        count_tool(
            provider["visibleTools"]
                .as_array()
                .map_or(&[][..], Vec::as_slice),
            "ask_user_question"
        ),
        0
    );
    Ok(())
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_ask_user_timed_config_admission_and_invalid_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let home = temp.path().join("home");
    std::fs::create_dir(&home)?;
    let overlay = write_web_overlay_full(
        &temp.path().join("timed-admission.patch.yml"),
        &dsh_root,
        false,
        false,
        Some(timed_case_calls()),
        "timed",
        30,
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
        SplitComponent::ToolAskUser,
    )
    .await?;
    let mut guard = KillOnDrop(vec![
        host.plugin_worker().pid,
        host.provider_worker().await.pid,
    ]);
    let plugin = host.plugin_handle();
    assert_ask_user_worker_unmounted_clean(&host).await?;

    let invalid_configs = vec![
        (
            json!({ "mode": "timed", "timeout": 0 }),
            "timed zero timeout",
        ),
        (json!({ "mode": "timed", "timeout": -2 }), "timed below -1"),
        (
            json!({ "mode": "timed", "timeout": 1.5 }),
            "fractional timeout",
        ),
        (json!({ "mode": "timed", "timeout": "5" }), "string timeout"),
        (json!({ "mode": "timed", "timeout": null }), "null timeout"),
        (
            json!({ "mode": "timed", "timeout": true }),
            "boolean timeout",
        ),
        (
            json!({ "mode": "timed", "timeout": 2147484 }),
            "above max timeout",
        ),
        (
            json!({ "mode": "legacy", "timeout": 0 }),
            "legacy invalid timeout",
        ),
        (
            json!({ "mode": "legacy", "timeout": 2147484 }),
            "legacy above max",
        ),
        (json!({ "mode": "TIMED" }), "uppercase mode"),
        (json!({ "mode": null }), "null mode"),
        (json!({ "mode": "timed", "unknown": true }), "unknown field"),
        (json!([]), "array config"),
        (json!("timed"), "string config"),
        (Value::Null, "null config"),
    ];
    for (config, label) in invalid_configs {
        let error = worker_mount_ask_user(&plugin, config.clone())
            .await
            .err()
            .unwrap_or_else(|| panic!("invalid ask-user config accepted ({label}): {config}"));
        assert_eq!(error.code(), "invalid_request", "{label}: {error}");
        assert_ask_user_worker_unmounted_clean(&host).await?;
    }

    for descriptors in [
        json!([TOOL_ASK_USER_CONTRACTS[0]]),
        json!([
            TOOL_ASK_USER_CONTRACTS[0],
            TOOL_ASK_USER_CONTRACTS[1],
            unified_adapter_dsh::contracts::FS_CONTRACT,
        ]),
    ] {
        let error = worker_mount_ask_user_descriptors(
            &plugin,
            json!({ "mode": "timed", "timeout": 5 }),
            descriptors,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.code(),
            "invalid_request",
            "bad descriptor set: {error}"
        );
        assert_ask_user_worker_unmounted_clean(&host).await?;
    }

    for (config, expected) in [
        (json!({}), default_tool_ask_user_config()),
        (
            json!({ "mode": "timed" }),
            json!({ "mode": "timed", "timeout": 120 }),
        ),
        (
            json!({ "mode": "timed", "timeout": -1 }),
            json!({ "mode": "timed", "timeout": -1 }),
        ),
        (
            json!({ "mode": "timed", "timeout": 1 }),
            json!({ "mode": "timed", "timeout": 1 }),
        ),
        (
            json!({ "mode": "timed", "timeout": 2147483 }),
            json!({ "mode": "timed", "timeout": 2147483 }),
        ),
        (
            json!({ "mode": "legacy", "timeout": -1 }),
            json!({ "mode": "legacy", "timeout": -1 }),
        ),
    ] {
        let mounted = worker_mount_ask_user(&plugin, config).await?;
        assert_eq!(mounted["config"], expected);
        wait_fiber_state_ask_config(&host, 2, expected).await?;
        host.unmount_plugin().await?;
        assert_ask_user_worker_unmounted_clean(&host).await?;
    }

    worker_mount_ask_user(&plugin, json!({ "mode": "timed", "timeout": 5 })).await?;
    for duplicate_config in [
        json!({ "mode": "timed", "timeout": 9 }),
        json!({ "mode": "timed", "timeout": 0 }),
    ] {
        let error = worker_mount_ask_user(&plugin, duplicate_config)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_request");
        assert_eq!(
            host.describe_plugin().await?["mounts"][0]["config"],
            json!({ "mode": "timed", "timeout": 5 })
        );
    }
    host.unmount_plugin().await?;
    assert_ask_user_worker_unmounted_clean(&host).await?;

    host.shutdown().await?;
    assert!(!process_alive(guard.0[0]));
    assert!(!process_alive(guard.0[1]));
    guard.0.clear();

    // Host-level configured start admission rejects invalid timed config and cleans A and B.
    for (index, bad_config) in [
        json!({ "mode": "timed", "timeout": 0 }),
        json!({ "mode": "unknown", "timeout": 120 }),
        json!({ "mode": "timed", "timeout": 2147484 }),
    ]
    .into_iter()
    .enumerate()
    {
        let bad_temp = tempfile::tempdir()?;
        let bad_work = bad_temp.path().join("work");
        std::fs::create_dir(&bad_work)?;
        let bad_home = bad_temp.path().join("home");
        std::fs::create_dir(&bad_home)?;
        let bad_overlay = write_web_overlay_full(
            &bad_temp
                .path()
                .join(format!("bad-timed-config-{index}.patch.yml")),
            &dsh_root,
            false,
            false,
            Some(timed_case_calls()),
            "timed",
            30,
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
            SplitComponent::ToolAskUser,
            bad_config,
        )
        .await
        .err()
        .expect("start_component_configured must reject invalid timed ask-user config");
        assert!(
            error.to_string().contains("invalid_request")
                || error.to_string().contains("timeout")
                || error.to_string().contains("mode"),
            "unexpected configured mount error: {error}"
        );
        let fragment = bad_overlay
            .file_name()
            .expect("bad overlay filename")
            .to_string_lossy()
            .into_owned();
        assert!(
            !any_process_args_contain(&fragment),
            "failed configured host start left a B process running"
        );
        let remaining_entries = std::fs::read_dir(&bad_interop_root)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(
            remaining_entries, 0,
            "failed configured host start left sockets behind"
        );
    }
    Ok(())
}

/// Opt-in live timed evidence: native timed row and configured split timed mount
/// with real DeepSeek, auto-answered question, and B restart config replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_and_split_timed_ask_user() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let prompt = format!(
        "Use the ask_user_question tool exactly once with one question id 'choice', header 'Choice', question 'Which option do you prefer?', options=[{{\"label\":\"Option A\"}},{{\"label\":\"Option B\"}}] and no multi_select. Do not pass timeout. Do not call any other tool. After receiving the tool result, reply exactly {REAL_FINAL_TEXT}."
    );
    let unused_requests = temp.path().join("unused-real-timed-requests.jsonl");

    let native_home = temp.path().join("real-timed-native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay_full(
        &temp.path().join("real-timed-native.patch.yml"),
        &dsh_root,
        true,
        true,
        None,
        "timed",
        30,
    )?;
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
    let native_root = temp.path().join("real-timed-native-interop");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-real-native-timed",
            &prompt,
            &work,
            true,
            json!({ "mode": "answer" }),
        ),
    )
    .await?;
    assert_real_ask_turn(&native);
    let native_call_id = single_tool_call_id(&native)?;
    let native_questions =
        question_projection(&native_worker, "web-real-native-timed").await?["questions"].clone();
    assert_eq!(native_questions["active"], json!([]));
    assert_eq!(
        native_questions["settled"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        native_questions["settled"][0]["callId"],
        json!(native_call_id)
    );
    dispose_agents(&native_worker).await?;
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    let split_home = temp.path().join("real-timed-split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = write_web_overlay_full(
        &temp.path().join("real-timed-split.patch.yml"),
        &dsh_root,
        false,
        true,
        None,
        "timed",
        30,
    )?;
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &unused_requests,
    );
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let host = DshHost::start_component_configured(
        temp.path().join("real-timed-split-interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolAskUser,
        json!({ "mode": "timed", "timeout": 30 }),
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut split_guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_ask_user_mount_config(
        &host.describe_plugin().await?,
        json!({ "mode": "timed", "timeout": 30 }),
    );

    let first = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-real-split-timed",
            &prompt,
            &work,
            true,
            json!({ "mode": "answer" }),
        ),
    )
    .await?;
    assert_real_ask_turn(&first);

    host.stop_provider().await?;
    wait_fiber_state_ask_config(&host, 0, json!({ "mode": "timed", "timeout": 30 })).await?;
    let restarted = host.restart_provider().await?;
    split_guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_ask_user_mount_config(
        &wait_fiber_state_ask_config(&host, 2, json!({ "mode": "timed", "timeout": 30 })).await?,
        json!({ "mode": "timed", "timeout": 30 }),
    );
    let after = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-real-split-timed-restarted",
            &prompt,
            &work,
            true,
            json!({ "mode": "answer" }),
        ),
    )
    .await?;
    assert_real_ask_turn(&after);

    dispose_agents(&host.provider_handle().await).await?;
    host.unmount_plugin().await?;
    assert_eq!(
        host.describe_provider().await?["nativeRegistrations"],
        json!(0)
    );
    host.stop_provider().await?;
    let restarted_pid = restarted.pid;
    host.shutdown().await?;
    split_guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted_pid));
    Ok(())
}
