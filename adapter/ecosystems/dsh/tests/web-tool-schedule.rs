//! Native `web` profile (`dsh-base` + `dsh-web-app`) Schedule tool split.
//!
//! Both sides run a Web Agent on the `standard` preset with its nested
//! `tool-schedule` row removed. Native B enables root `tool-schedule`; split B
//! disables root `tool-schedule` and A mounts only the original
//! `@deepseek-ai/dsh-tool-schedule` module while B's root `schedule` service
//! stays native. Tool calls still traverse `dsh.tools` / `dsh.schedule` mirror
//! contracts and the test-only Web Agent driver.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use unified_adapter_dsh::{
    DshHost, SplitComponent, TOOL_SCHEDULE_MOUNT_ID, WEB_AGENT_TEST_CONTRACT,
    WebProviderWorkerOptions, default_dsh_root, plugin_worker_spec, web_agent_test_contract,
    web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, Interop, WorkerHandle, WorkerSpec};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const FINAL_TEXT: &str = "AIOS_DSH_WEB_SCHEDULE_FINAL_5E21B7";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_SCHEDULE_DONE";
const SCHEDULE_RRULE: &str = "DTSTART:20991231T000000Z\nRRULE:FREQ=YEARLY";
const EDITED_SCHEDULE_RRULE: &str = "DTSTART:20991230T120000Z\nRRULE:FREQ=YEARLY";
const SCHEDULE_GUIDANCE: &str = "Only create or modify scheduled tasks at the user's explicit request; prior explicit user authorization for the running scheduled task remains valid.";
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

fn standard_preset_without_tool_schedule(dsh_root: &Path) -> TestResult<String> {
    let source = std::fs::read_to_string(
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml"),
    )?;
    let selected =
        "          - id: tool-schedule\n            name: '@deepseek-ai/dsh-tool-schedule'\n";
    assert_eq!(
        source.matches(selected).count(),
        1,
        "the pinned Web standard preset must contain exactly one simple tool-schedule row"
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
    assert!(!patch.contains("- id: tool-schedule\n"));
    assert!(patch.contains("- id: tool-bash\n"));
    assert!(patch.contains("- id: tool-fs\n"));
    assert!(patch.contains("- id: tool-web\n"));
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
    native_root_schedule: bool,
    real: bool,
    name: &str,
) -> TestResult<PathBuf> {
    generate_web_overlay_inner(directory, dsh_root, native_root_schedule, real, name, false)
}

fn generate_manual_web_overlay(
    directory: &Path,
    dsh_root: &Path,
    name: &str,
) -> TestResult<PathBuf> {
    generate_web_overlay_inner(directory, dsh_root, false, true, name, true)
}

fn generate_web_overlay_inner(
    directory: &Path,
    dsh_root: &Path,
    native_root_schedule: bool,
    real: bool,
    name: &str,
    manual: bool,
) -> TestResult<PathBuf> {
    assert!(!manual || real, "manual Web overlays use the real provider");
    let mut yaml = standard_preset_without_tool_schedule(dsh_root)?;
    yaml.push_str(&format!(
        "- insert:\n    - id: tool-schedule\n      name: '@deepseek-ai/dsh-tool-schedule'\n      disabled: {}\n",
        if native_root_schedule {
            "false"
        } else {
            "true"
        }
    ));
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
        yaml.push_str(&format!(
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          calls: !!js JSON.parse(process.env.AIOS_DSH_MOCK_SCHEDULE_CALLS)\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT ?? '{FINAL_TEXT}'\n",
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

fn scripted_schedule_calls(title: &str, task_prompt: &str) -> String {
    serde_json::to_string(&json!([
        {
            "name": "schedule_create",
            "arguments": {
                "title": title,
                "prompt": task_prompt,
                "rrule": SCHEDULE_RRULE,
                "target": "this_session"
            }
        },
        {
            "name": "schedule_list",
            "arguments": { "limit": 50, "offset": 0 }
        }
    ]))
    .expect("schedule script serializes")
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
        "model": if real { "deepseek-flash" } else { "scripted-schedule" },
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

fn result_text_and_json(result_event: &Value) -> (String, Value) {
    let message = &result_event["data"]["message"];
    let mut text = String::new();
    if let Some(blocks) = message["content"].as_array() {
        for block in blocks {
            if block["type"] == "text" {
                text.push_str(block["text"].as_str().unwrap_or_default());
            }
        }
    }
    assert!(
        !text.is_empty(),
        "tool result had no text content: {result_event}"
    );
    let value: Value = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("tool result text was not JSON ({error}): {text}"));
    (text, value)
}

fn count_tool(visible: &[Value], name: &str) -> usize {
    visible
        .iter()
        .filter(|tool| tool.as_str() == Some(name))
        .count()
}

fn assert_created_task(value: &Value, session_id: &str, title: &str, task_prompt: &str) {
    assert_eq!(value["title"], title, "unexpected task title: {value}");
    assert_eq!(
        value["prompt"], task_prompt,
        "unexpected task prompt: {value}"
    );
    assert_eq!(value["kind"], "rrule");
    assert_eq!(value["status"], "active");
    assert_eq!(value["target"]["kind"], "session");
    assert_eq!(
        value["target"]["sessionId"], session_id,
        "this_session target must resolve to the calling Agent session: {value}"
    );
    let rrule = value["rrule"].as_str().unwrap_or_default();
    assert!(
        rrule.contains("DTSTART:20991231T000000Z"),
        "rrule lost DTSTART: {value}"
    );
    assert!(
        rrule.contains("RRULE:FREQ=YEARLY"),
        "rrule lost FREQ=YEARLY: {value}"
    );
    assert!(
        value["scheduledAt"]
            .as_str()
            .is_some_and(|at| at.starts_with("2099-12-31T00:00:00")),
        "scheduledAt should be the 2099 UTC occurrence: {value}"
    );
    assert!(
        value["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("schedule-"))
    );
    assert!(
        value.get("code").is_none(),
        "create returned an error body: {value}"
    );
}

fn assert_schedule_tools_visible(result: &Value) -> &Vec<Value> {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
    let visible = result["visibleTools"].as_array().expect("visible tools");
    assert_eq!(
        count_tool(visible, "schedule_create"),
        1,
        "Agent must see exactly one schedule_create: {visible:?}"
    );
    assert_eq!(
        count_tool(visible, "schedule_list"),
        1,
        "Agent must see exactly one schedule_list: {visible:?}"
    );
    assert_eq!(
        count_tool(visible, "schedule_view"),
        1,
        "Agent must see exactly one schedule_view: {visible:?}"
    );
    assert_eq!(
        count_tool(visible, "schedule_edit"),
        1,
        "Agent must see exactly one schedule_edit: {visible:?}"
    );
    assert!(visible.iter().any(|name| name == "bash"));
    assert!(visible.iter().any(|name| name == "read"));
    assert!(visible.iter().any(|name| name == "web_fetch"));
    visible
}

fn assert_schedule_turn(
    result: &Value,
    session_id: &str,
    title: &str,
    task_prompt: &str,
    expected_final: &str,
) -> Value {
    assert_schedule_tools_visible(result);
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 2, "expected create and list calls: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "schedule_create");
    assert_eq!(calls[1]["data"]["name"], "schedule_list");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        2,
        "expected two real schedule tool results: {results:?}"
    );
    for result_event in &results {
        assert_eq!(
            result_event["data"]["error"],
            Value::Null,
            "schedule tool event error: {result_event}"
        );
        assert_ne!(
            result_event["data"]["message"]["isError"], true,
            "schedule tool returned isError: {result_event}"
        );
    }
    let (_, created) = result_text_and_json(results[0]);
    assert_created_task(&created, session_id, title, task_prompt);
    let (_, listed) = result_text_and_json(results[1]);
    let items = listed["items"]
        .as_array()
        .unwrap_or_else(|| panic!("schedule_list did not return an items array: {listed}"));
    assert!(listed["shown"].as_u64().unwrap_or(0) >= 1);
    assert!(listed["total"].as_u64().unwrap_or(0) >= 1);
    let created_id = created["id"].as_str().expect("created id checked");
    let matching = items
        .iter()
        .find(|item| item["id"].as_str() == Some(created_id))
        .unwrap_or_else(|| {
            panic!("schedule_list did not contain created task {created_id}: {listed}")
        });
    assert_eq!(matching["title"], title);
    assert_eq!(matching["target"]["kind"], "session");
    assert_eq!(matching["target"]["sessionId"], session_id);
    assert!(
        assistant_text(events).contains(expected_final),
        "assistant text did not contain {expected_final}: {events:?}"
    );
    created
}

fn assert_real_create_turn(result: &Value, session_id: &str, title: &str) {
    assert_schedule_tools_visible(result);
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected exactly one tool call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "schedule_create");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 1, "expected one tool result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_ne!(results[0]["data"]["message"]["isError"], true);
    let (_, value) = result_text_and_json(results[0]);
    assert!(
        value.get("code").is_none(),
        "create returned error body: {value}; call={}",
        calls[0]["data"]
    );
    assert_eq!(value["title"], title, "real task title mismatch: {value}");
    assert_eq!(value["target"]["kind"], "session");
    assert_eq!(
        value["target"]["sessionId"], session_id,
        "real task target session mismatch: {value}"
    );
    assert_eq!(value["kind"], "rrule");
    assert_eq!(value["status"], "active");
    assert!(
        assistant_text(events).contains(REAL_FINAL_TEXT),
        "assistant text did not contain {REAL_FINAL_TEXT}: {events:?}"
    );
}

fn scripted_requests(path: &Path) -> TestResult<Vec<Value>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn assert_scripted_conversation(requests: &[Value], expected_runs: usize) -> TestResult<()> {
    let conversation: Vec<_> = requests
        .iter()
        .filter(|request| request["purpose"] != "session-title")
        .collect();
    assert_eq!(
        conversation.len(),
        expected_runs * 3,
        "unexpected Web model request count: {}",
        conversation.len()
    );
    for run in conversation.as_chunks::<3>().0 {
        for (index, request) in run.iter().enumerate() {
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
    }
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

fn has_service(services: &Value, name: &str) -> bool {
    services
        .as_array()
        .is_some_and(|list| list.iter().any(|entry| entry["service"] == name))
}

fn assert_b_root_schedule_service(description: &Value) {
    assert!(
        has_service(&description["nativeServices"], "dsh.schedule"),
        "B root native dsh.schedule service must remain present: {description}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_schedule_with_live_restart() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml")
            .exists()
    );
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-tool-schedule/lib/index.js")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;

    // Native baseline: standard preset minus its nested tool-schedule row,
    // plus root tool-schedule enabled in B alongside root dsh.schedule.
    let native_title = format!("native-schedule-{}", std::process::id());
    let native_task_prompt = format!("native schedule prompt {}", std::process::id());
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        false,
        "web-schedule-native.patch.yml",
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
    native_spec.env.insert(
        "AIOS_DSH_MOCK_SCHEDULE_CALLS".into(),
        scripted_schedule_calls(&native_title, &native_task_prompt),
    );
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-native-schedule",
            "Create and list a scheduled task natively.",
            &work,
            false,
        ),
    )
    .await?;
    assert_schedule_turn(
        &native,
        "web-native-schedule",
        &native_title,
        &native_task_prompt,
        FINAL_TEXT,
    );
    assert_scripted_conversation(&scripted_requests(&native_requests)?, 1)?;
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(native_disposed["disposed"], json!(["web-native-schedule"]));
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split: B root tool-schedule is disabled and B root dsh.schedule stays
    // native; A mounts only the unmodified tool-schedule module.
    let split_title = format!("split-schedule-{}", std::process::id());
    let split_task_prompt = format!("split schedule prompt {}", std::process::id());
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        false,
        "web-schedule-split.patch.yml",
    )?;
    let stop_before_list = temp.path().join("stop-before-schedule-list.flag");
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &split_requests,
    );
    provider.env.insert(
        "AIOS_DSH_MOCK_SCHEDULE_CALLS".into(),
        scripted_schedule_calls(&split_title, &split_task_prompt),
    );
    provider.env.insert(
        "AIOS_DSH_TEST_STOP_BEFORE_SCHEDULE_LIST".into(),
        stop_before_list.display().to_string(),
    );
    let split_root = temp.path().join("s");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolSchedule,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(mounts(&description)[0]["instance"], TOOL_SCHEDULE_MOUNT_ID);
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-schedule"
    );
    assert_eq!(mounts(&description)[0]["fiberState"], 2);
    let mut services: Vec<_> = mounts(&description)[0]["services"]
        .as_array()
        .expect("mount services")
        .iter()
        .map(|service| service.as_str().expect("service name"))
        .collect();
    services.sort_unstable();
    assert_eq!(services, ["dsh.schedule", "dsh.systemPrompt", "dsh.tools"]);

    let b_initial = host.describe_provider().await?;
    assert!(has_service(&b_initial["nativeServices"], "dsh.schedule"));

    let split = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-schedule",
            "Create and list a scheduled task through the split.",
            &work,
            false,
        ),
    )
    .await?;
    assert_schedule_turn(
        &split,
        "web-split-schedule",
        &split_title,
        &split_task_prompt,
        FINAL_TEXT,
    );
    let b_after_split = host.describe_provider().await?;
    assert!(
        b_after_split["calls"]["dsh.schedule.create"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "B must observe a real dsh.schedule.create from A: {b_after_split}"
    );
    assert!(
        b_after_split["calls"]["dsh.schedule.list"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "B must observe a real dsh.schedule.list from A: {b_after_split}"
    );
    assert!(
        b_after_split["nativeRegistrations"].as_u64().unwrap_or(0) >= 4,
        "A tool registrations must be tracked on B: {b_after_split}"
    );
    assert!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "A must track caller registrations for its mirrored tool registrations"
    );

    // Enter B's native dsh.schedule.list and hold there (the tool mirror
    // handler unlinks the flag then SIGSTOPs B). stop_provider kills B while
    // the second schedule_list is in flight; create from this turn already
    // completed, and the whole Web turn must fail.
    std::fs::write(&stop_before_list, "stop")?;
    let provider_handle = host.provider_handle().await;
    let held_work = work.clone();
    let held = tokio::spawn(async move {
        run_agent(
            &provider_handle,
            run_payload(
                "web-split-stopped",
                "This scheduled list is interrupted.",
                &held_work,
                false,
            ),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while stop_before_list.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "B did not enter the held native schedule.list")?;
    assert!(process_alive(provider_snapshot.pid));
    host.stop_provider().await?;
    assert!(
        held.await?.is_err(),
        "the in-flight Web schedule turn unexpectedly succeeded"
    );
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(provider_snapshot.pid));
    let stopped_description = wait_fiber_state(&host, 0).await?;
    assert_eq!(mounts(&stopped_description).len(), 1);
    assert_eq!(stopped_description["nativeDependencies"], json!([]));

    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.id, provider_snapshot.id);
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    assert_ne!(restarted.pid, provider_snapshot.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(provider_snapshot.pid));
    let active_description = wait_fiber_state(&host, 2).await?;
    assert_eq!(mounts(&active_description).len(), 1);
    assert_eq!(
        mounts(&active_description)[0]["module"],
        "@deepseek-ai/dsh-tool-schedule"
    );

    let after_restart_session = "web-split-after-restart";
    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            after_restart_session,
            "Create and list again after B restarts.",
            &work,
            false,
        ),
    )
    .await?;
    if count_tool(
        after_restart["visibleTools"]
            .as_array()
            .map_or(&[], Vec::as_slice),
        "schedule_create",
    ) != 1
    {
        let a = host.describe_plugin().await?;
        let b = host.describe_provider().await?;
        let drv = host
            .provider_handle()
            .await
            .call(
                WEB_AGENT_TEST_CONTRACT,
                "1",
                "describe",
                json!({}),
                CallOptions {
                    timeout: Some(Duration::from_secs(10)),
                    parent_request_id: None,
                },
            )
            .await?;
        panic!(
            "after_restart missing tools: A.mirror={} A.mounts={} B.calls={} B.nativeRegistrations={} B.mirroredServices={} drv.rootTools={:?} drv.schedulePlugins={:?}",
            a["mirror"]["calls"],
            a["mounts"],
            b["calls"],
            b["nativeRegistrations"],
            b["mirroredServices"],
            drv["rootTools"],
            drv["plugins"].as_array().map(|ps| ps
                .iter()
                .filter(|p| p.to_string().contains("schedule") || p["state"].as_u64() != Some(2))
                .collect::<Vec<_>>())
        );
    }
    assert_schedule_turn(
        &after_restart,
        after_restart_session,
        &split_title,
        &split_task_prompt,
        FINAL_TEXT,
    );
    let restarted_calls = host.describe_provider().await?;
    assert!(
        restarted_calls["calls"]["dsh.schedule.create"]
            .as_u64()
            .unwrap_or(0)
            >= 1
            && restarted_calls["calls"]["dsh.schedule.list"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
        "restarted B must serve fresh schedule create/list calls: {restarted_calls}"
    );

    // Check the restarted B's model actually received two tool results before
    // its final text response.
    let requests = scripted_requests(&split_requests)?;
    let tail: Vec<Value> = requests
        .iter()
        .filter(|request| request["purpose"] != "session-title")
        .rev()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    assert_scripted_conversation(&tail, 1)?;

    // Dispose Web agents explicitly, then unmount A's component. A's tool
    // registrations must be revoked from B's native root registry and all
    // caller registration bookkeeping must be released.
    let before_unmount_provider = host.describe_provider().await?;
    let before_native_registrations = before_unmount_provider["nativeRegistrations"]
        .as_u64()
        .unwrap_or(0);
    assert!(before_native_registrations >= 4);
    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(disposed["disposed"], json!([after_restart_session]));

    host.unmount_plugin().await?;
    let a_unmounted = host.describe_plugin().await?;
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], 0);
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], 0);
    let b_unmounted = host.describe_provider().await?;
    assert_eq!(b_unmounted["nativeRegistrations"], 0);
    assert!(b_unmounted["nativeRegistrations"].as_u64().unwrap() < before_native_registrations);
    assert_b_root_schedule_service(&b_unmounted);

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted.id).exists());
    Ok(())
}

fn assert_model_task_omissions(value: &Value) {
    assert!(value.is_object(), "model task must be an object: {value}");
    for field in [
        "involvedSessionIds",
        "createdAt",
        "executionActive",
        "deliveryFloorEndsAt",
    ] {
        assert!(
            value.get(field).is_none(),
            "modelTask leaked {field}: {value}"
        );
    }
    assert!(
        value["scheduledAtLocal"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "modelTask must compute scheduledAtLocal: {value}"
    );
}

fn matrix_create(title: &str, prompt: &str, target: &str) -> Value {
    json!({
        "name": "schedule_create",
        "arguments": {
            "title": title,
            "prompt": prompt,
            "rrule": SCHEDULE_RRULE,
            "target": target,
        }
    })
}

fn schedule_matrix_script() -> Value {
    json!([
        matrix_create("Matrix primary", "Primary prompt", "this_session"),
        { "name": "schedule_view", "arguments": { "id": "$step0.id" } },
        { "name": "schedule_view", "arguments": { "id": "schedule-matrix-missing" } },
        matrix_create("Matrix once", "Once prompt", "new_once"),
        matrix_create("Matrix fresh", "Fresh prompt", "new"),
        {
            "name": "schedule_edit",
            "arguments": {
                "id": "$step0.id",
                "action": "update",
                "title": "Matrix renamed",
                "prompt": "Matrix prompt updated",
                "rrule": EDITED_SCHEDULE_RRULE
            }
        },
        { "name": "schedule_edit", "arguments": { "id": "$step0.id", "action": "update", "target": "new_once" } },
        { "name": "schedule_edit", "arguments": { "id": "$step0.id", "action": "update", "target": "this_session" } },
        {
            "name": "schedule_edit",
            "arguments": {
                "id": "$step0.id",
                "action": "update",
                "title": "Stale write",
                "expectedUpdatedAt": "$step0.updatedAt"
            }
        },
        { "name": "schedule_view", "arguments": { "id": "$step0.id" } },
        { "name": "schedule_edit", "arguments": { "id": "$step3.id", "action": "update", "active": false } },
        { "name": "schedule_list", "arguments": { "active": true, "limit": 10, "offset": 0 } },
        { "name": "schedule_list", "arguments": { "active": false, "limit": 10, "offset": 0 } },
        { "name": "schedule_list", "arguments": { "active": true, "limit": 1, "offset": 0 } },
        { "name": "schedule_list", "arguments": { "active": true, "limit": 1, "offset": 1 } },
        { "name": "schedule_list", "arguments": { "limit": 0 } },
        { "name": "schedule_list", "arguments": { "limit": 501 } },
        { "name": "schedule_list", "arguments": { "offset": -1 } },
        { "name": "schedule_edit", "arguments": { "id": "$step3.id", "action": "update", "active": true } },
        {
            "name": "schedule_create",
            "arguments": {
                "title": "Bad rule",
                "prompt": "Bad rule",
                "rrule": "DTSTART:20991231T000000Z\nRRULE:FREQ=BOGUS",
                "target": "this_session"
            }
        },
        {
            "name": "schedule_create",
            "arguments": {
                "title": "Bad zone",
                "prompt": "Bad zone",
                "rrule": "DTSTART;TZID=Not/AZone:20991231T000000\nRRULE:FREQ=YEARLY",
                "target": "this_session"
            }
        },
        {
            "name": "schedule_create",
            "arguments": {
                "title": "Past once",
                "prompt": "Past once",
                "rrule": "DTSTART:20000101T000000Z\nRRULE:FREQ=DAILY;COUNT=1",
                "target": "this_session"
            }
        },
        {
            "name": "schedule_create",
            "arguments": {
                "title": "Too frequent",
                "prompt": "Too frequent",
                "rrule": "DTSTART:20991231T000000Z\nRRULE:FREQ=MINUTELY;BYSECOND=1,2",
                "target": "this_session"
            }
        },
        {
            "name": "schedule_edit",
            "arguments": {
                "id": "$step4.id",
                "action": "update",
                "rrule": "DTSTART:20991231T000000Z\nRRULE:FREQ=BOGUS"
            }
        },
        { "name": "schedule_edit", "arguments": { "id": "$step4.id", "action": "update" } },
        { "name": "schedule_edit", "arguments": { "id": "$step4.id", "action": "delete", "title": "nope" } },
        { "name": "schedule_edit", "arguments": { "id": "schedule-matrix-missing", "action": "update", "title": "x" } },
        { "name": "schedule_view", "arguments": { "id": "$step4.id" } },
        {
            "name": "schedule_edit",
            "arguments": {
                "id": "$step4.id",
                "action": "delete",
                "expectedUpdatedAt": "$step4.updatedAt"
            }
        },
        { "name": "schedule_view", "arguments": { "id": "$step4.id" } },
        { "name": "schedule_list", "arguments": {} },
        { "name": "schedule_edit", "arguments": { "id": "$step0.id", "action": "delete" } },
        { "name": "schedule_edit", "arguments": { "id": "$step3.id", "action": "delete" } },
        { "name": "schedule_list", "arguments": {} }
    ])
}

fn turn_tool_results(turn: &Value, script: &Value) -> TestResult<Vec<Value>> {
    let expected_calls = script.as_array().expect("script array");
    let events = turn["events"].as_array().expect("turn events array");
    let calls = events_of_kind(events, "tool/call");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        calls.len(),
        expected_calls.len(),
        "unexpected tool/call count: {calls:?}"
    );
    assert_eq!(
        results.len(),
        expected_calls.len(),
        "unexpected tool/result count: {results:?}"
    );
    let mut values = Vec::with_capacity(results.len());
    for (index, expected) in expected_calls.iter().enumerate() {
        assert_eq!(
            calls[index]["data"]["name"], expected["name"],
            "call {index}"
        );
        let call_args = &calls[index]["data"]["arguments"];
        let raw_args = call_args
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| call_args.to_string());
        assert!(
            !raw_args.contains("$step") && !raw_args.contains("$prev"),
            "unresolved template in call {index}: {raw_args}"
        );
        assert_eq!(
            results[index]["data"]["error"],
            Value::Null,
            "tool event error at step {index}: {}",
            results[index]
        );
        assert_ne!(
            results[index]["data"]["message"]["isError"], true,
            "tool returned isError at step {index}: {}",
            results[index]
        );
        let (_, value) = result_text_and_json(results[index]);
        values.push(value);
    }
    Ok(values)
}

fn assert_error_code(value: &Value, code: &str) {
    assert_eq!(
        value["code"], code,
        "unexpected schedule error body: {value}"
    );
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "schedule error must carry a message: {value}"
    );
    assert_eq!(
        value["id"],
        Value::Null,
        "input error must not fake id: {value}"
    );
    assert!(
        value.get("kind").is_none(),
        "error body must not be a task: {value}"
    );
}

fn assert_schedule_matrix_values(
    values: &[Value],
    session_id: &str,
    work: &Path,
) -> TestResult<Vec<Value>> {
    assert_eq!(values.len(), 34);
    let mut trace = Vec::new();
    let create_spec = json!({
        "cwd": work.display().to_string(),
        "agentPreset": "standard",
    });

    // 0..=4: create targets and view hit/not_found plus modelTask omissions.
    assert_created_task(&values[0], session_id, "Matrix primary", "Primary prompt");
    assert_model_task_omissions(&values[0]);
    assert!(values[0]["updatedAt"].as_str().is_some());
    let viewed = &values[1];
    assert_model_task_omissions(viewed);
    assert_eq!(viewed["id"], values[0]["id"]);
    assert_eq!(viewed["title"], "Matrix primary");
    assert_eq!(
        values[2],
        json!({ "id": "schedule-matrix-missing", "code": "schedule_not_found" })
    );
    let once = &values[3];
    let fresh = &values[4];
    for task in [once, fresh] {
        assert_model_task_omissions(task);
        assert_eq!(task["status"], "active");
    }
    assert_eq!(once["target"]["kind"], "new_once");
    assert_eq!(once["target"]["create"], create_spec);
    assert!(
        once["target"]["sessionId"]
            .as_str()
            .is_some_and(|id| id.starts_with("session-"))
    );
    assert_eq!(fresh["target"]["kind"], "new");
    assert_eq!(fresh["target"]["create"], create_spec);
    assert!(fresh["target"].get("sessionId").is_none());
    trace.push(json!([
        "create-and-view",
        values[0]["status"],
        values[0]["target"]["kind"],
        once["target"]["create"],
        fresh["target"]["create"],
        values[2]["code"]
    ]));

    // 5..=9: edit title/prompt/rrule/target and expectedUpdatedAt conflict.
    assert_model_task_omissions(&values[5]);
    assert_eq!(values[5]["title"], "Matrix renamed");
    assert_eq!(values[5]["prompt"], "Matrix prompt updated");
    assert_eq!(values[5]["kind"], "rrule");
    assert_eq!(values[5]["status"], "active");
    assert!(
        values[5]["rrule"]
            .as_str()
            .unwrap_or_default()
            .contains("20991230T120000Z")
    );
    assert_eq!(values[5]["scheduledAt"], "2099-12-30T12:00:00.000Z");
    assert_ne!(values[5]["updatedAt"], values[0]["updatedAt"]);
    assert_eq!(values[6]["target"]["kind"], "new_once");
    assert_eq!(values[6]["target"]["create"], create_spec);
    assert_eq!(
        values[7]["target"],
        json!({ "kind": "session", "sessionId": session_id })
    );
    assert_eq!(
        values[8],
        json!({ "id": values[0]["id"], "code": "schedule_conflict" })
    );
    assert_eq!(values[9]["title"], "Matrix renamed");
    assert_eq!(values[9]["updatedAt"], values[7]["updatedAt"]);
    trace.push(json!([
        "edit-and-conflict",
        values[5]["title"],
        values[8]["code"]
    ]));

    // 10..=18: pause/resume and active filters / limit / offset / list error.
    assert_eq!(values[10]["status"], "paused");
    assert_model_task_omissions(&values[10]);
    let active_items = values[11]["items"].as_array().expect("active items");
    assert_eq!(values[11]["total"], 2);
    assert_eq!(values[11]["shown"], 2);
    assert_eq!(values[11]["limit"], 10);
    assert_eq!(values[11]["offset"], 0);
    assert!(active_items.iter().all(|item| item["status"] == "active"));
    for item in active_items {
        assert_model_task_omissions(item);
    }
    assert_eq!(values[12]["total"], 1);
    assert_eq!(values[12]["items"][0]["id"], once["id"]);
    assert_eq!(values[12]["items"][0]["status"], "paused");
    assert_eq!(values[13]["shown"], 1);
    assert_eq!(values[13]["limit"], 1);
    assert_eq!(values[13]["offset"], 0);
    assert_eq!(values[14]["shown"], 1);
    assert_eq!(values[14]["offset"], 1);
    assert_eq!(values[13]["total"], 2);
    assert_eq!(values[14]["total"], 2);
    assert_eq!(values[13]["items"][0]["id"], active_items[0]["id"]);
    assert_eq!(values[14]["items"][0]["id"], active_items[1]["id"]);
    assert_ne!(values[13]["items"][0]["id"], values[14]["items"][0]["id"]);
    for index in [15, 16, 17] {
        assert_error_code(&values[index], "invalid_rule");
    }
    assert_eq!(values[18]["status"], "active");
    trace.push(json!([
        "list-and-pause-resume",
        values[11]["total"],
        values[12]["total"],
        values[15]["code"],
        values[16]["code"],
        values[17]["code"],
        values[10]["status"],
        values[18]["status"]
    ]));

    // 19..=23: declared ScheduleInputError mappings on create and edit.
    for (index, code) in [
        (19, "invalid_rule"),
        (20, "invalid_time_zone"),
        (21, "not_future"),
        (22, "frequency_too_high"),
        (23, "invalid_rule"),
    ] {
        assert_error_code(&values[index], code);
    }
    trace.push(json!([
        "input-errors",
        values[19]["code"],
        values[20]["code"],
        values[21]["code"],
        values[22]["code"],
        values[23]["code"]
    ]));

    // 24..=33: invalid_selector, edit not_found, delete, and cleanup.
    assert_error_code(&values[24], "invalid_selector");
    assert_error_code(&values[25], "invalid_selector");
    assert_eq!(
        values[26],
        json!({ "id": "schedule-matrix-missing", "code": "schedule_not_found" })
    );
    assert_eq!(values[27]["id"], fresh["id"]);
    assert_eq!(values[28], json!({ "id": fresh["id"], "deleted": true }));
    assert_eq!(
        values[29],
        json!({ "id": fresh["id"], "code": "schedule_not_found" })
    );
    assert_eq!(values[30]["total"], 2);
    assert_eq!(values[31]["deleted"], true);
    assert_eq!(values[32]["deleted"], true);
    assert_eq!(values[33]["total"], 0);
    assert_eq!(values[33]["shown"], 0);
    assert_eq!(values[33]["items"], json!([]));
    trace.push(json!([
        "selector-delete-cleanup",
        values[24]["code"],
        values[25]["code"],
        values[26]["code"],
        values[28]["deleted"],
        values[33]["total"]
    ]));

    Ok(trace)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_schedule_behavior_native_and_split() -> TestResult<()> {
    type Errors = Vec<Box<dyn Error + Send + Sync>>;
    fn record(errors: &mut Errors, result: TestResult<()>) {
        if let Err(error) = result {
            errors.push(error);
        }
    }

    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let script = schedule_matrix_script();
    let script_json = serde_json::to_string(&script)?;

    // Native baseline: root tool-schedule enabled in B with native dsh.schedule.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        false,
        "web-schedule-matrix-native.patch.yml",
    )?;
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
        .insert("AIOS_DSH_MOCK_SCHEDULE_CALLS".into(), script_json.clone());
    let native_root = temp.path().join("n");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let native_id = native_worker.id().to_owned();

    let native_task = tokio::spawn({
        let worker = native_worker.clone();
        let work = work.clone();
        let script = script.clone();
        let native_requests = native_requests.clone();
        async move {
            let turn = run_agent(
                &worker,
                run_payload(
                    "web-matrix-native",
                    "Run the full native schedule matrix.",
                    &work,
                    false,
                ),
            )
            .await?;
            assert_schedule_tools_visible(&turn);
            let events = turn["events"].as_array().expect("native events");
            assert!(assistant_text(events).contains(FINAL_TEXT));
            let values = turn_tool_results(&turn, &script)?;
            let trace = assert_schedule_matrix_values(&values, "web-matrix-native", &work)?;
            let guidance = scripted_requests(&native_requests)?
                .iter()
                .filter(|request| request["purpose"] != "session-title")
                .any(|request| {
                    serde_json::to_string(request).is_ok_and(|s| s.contains(SCHEDULE_GUIDANCE))
                });
            Ok::<_, Box<dyn Error + Send + Sync>>((trace, guidance))
        }
    });
    let native_join = native_task.await;
    let native_outcome: TestResult<(Vec<Value>, bool)> = match native_join {
        Ok(result) => result,
        Err(join_error) => Err(Box::new(join_error)),
    };

    let mut cleanup_errors: Errors = Vec::new();
    record(
        &mut cleanup_errors,
        async {
            let disposed = dispose_agents(&native_worker).await?;
            if disposed["disposed"] == json!(["web-matrix-native"]) {
                Ok(())
            } else {
                Err(format!("unexpected native disposed sessions: {disposed}").into())
            }
        }
        .await,
    );
    record(
        &mut cleanup_errors,
        native_interop
            .shutdown()
            .await
            .map_err(|error| Box::new(error) as Box<dyn Error + Send + Sync>),
    );
    record(
        &mut cleanup_errors,
        if !process_alive(native_pid) {
            Ok(())
        } else {
            Err("native worker still alive after shutdown".into())
        },
    );
    record(
        &mut cleanup_errors,
        if !native_root.join(&native_id).exists() {
            Ok(())
        } else {
            Err("native runtime directory still present after shutdown".into())
        },
    );

    // Split: original tool module in A, native schedule service and tools root in B.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        false,
        "web-schedule-matrix-split.patch.yml",
    )?;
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
        .insert("AIOS_DSH_MOCK_SCHEDULE_CALLS".into(), script_json);
    let split_root = temp.path().join("s");
    let split_host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolSchedule,
    )
    .await;
    let host = match split_host {
        Ok(host) => host,
        Err(start_error) => {
            native_outcome?; // native cleanup already completed above
            if let Some(error) = cleanup_errors.into_iter().next() {
                return Err(error);
            }
            return Err(start_error);
        }
    };
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let provider_handle = host.provider_handle().await;

    let a_before = host.describe_plugin().await?["mirror"]["references"].clone();
    let b_before = host.describe_provider().await?["references"].clone();
    let split_task = tokio::spawn({
        let provider_handle = provider_handle.clone();
        let work = work.clone();
        let script = script.clone();
        let split_requests = split_requests.clone();
        async move {
            let turn = run_agent(
                &provider_handle,
                run_payload(
                    "web-matrix-split",
                    "Run the full split schedule matrix.",
                    &work,
                    false,
                ),
            )
            .await?;
            assert_schedule_tools_visible(&turn);
            let events = turn["events"].as_array().expect("split events");
            assert!(assistant_text(events).contains(FINAL_TEXT));
            let values = turn_tool_results(&turn, &script)?;
            let trace = assert_schedule_matrix_values(&values, "web-matrix-split", &work)?;
            let guidance = scripted_requests(&split_requests)?
                .iter()
                .filter(|request| request["purpose"] != "session-title")
                .any(|request| {
                    serde_json::to_string(request).is_ok_and(|s| s.contains(SCHEDULE_GUIDANCE))
                });
            Ok::<_, Box<dyn Error + Send + Sync>>((trace, guidance))
        }
    });
    let split_join = split_task.await;
    let split_outcome: TestResult<(Vec<Value>, bool)> = match split_join {
        Ok(result) => result,
        Err(join_error) => Err(Box::new(join_error)),
    };

    let a_after = host.describe_plugin().await?["mirror"]["references"].clone();
    let b_after = host.describe_provider().await?["references"].clone();
    assert_eq!(
        a_after["localReferences"], a_before["localReferences"],
        "per-call ToolExecution and scoped result handles must not accumulate on A: {a_after}"
    );
    assert_eq!(
        a_after["remoteReferences"].as_u64().unwrap_or(0),
        a_before["remoteReferences"].as_u64().unwrap_or(0) + 1,
        "only the canonical Agent handle may remain on A after a split turn: {a_after}"
    );
    assert_eq!(
        b_after["remoteReferences"], b_before["remoteReferences"],
        "per-call ToolExecution and scoped result handles must not accumulate on B: {b_after}"
    );
    assert_eq!(
        b_after["localReferences"].as_u64().unwrap_or(0),
        b_before["localReferences"].as_u64().unwrap_or(0) + 1,
        "only the canonical Agent handle may remain on B after a split turn: {b_after}"
    );
    assert_eq!(a_after["failedContinuationReleases"], 0);
    assert_eq!(b_after["failedContinuationReleases"], 0);
    record(
        &mut cleanup_errors,
        async {
            let disposed = dispose_agents(&provider_handle).await?;
            if disposed["disposed"] == json!(["web-matrix-split"]) {
                Ok(())
            } else {
                Err(format!("unexpected split disposed sessions: {disposed}").into())
            }
        }
        .await,
    );
    let b_calls = host
        .describe_provider()
        .await
        .ok()
        .map(|description| description["calls"].clone())
        .unwrap_or(Value::Null);
    record(&mut cleanup_errors, host.unmount_plugin().await.map(|_| ()));
    record(
        &mut cleanup_errors,
        async {
            let a_after = host.describe_plugin().await?;
            let a_mounts_empty = a_after["mounts"].as_array().is_none_or(|m| m.is_empty());
            let no_callers = a_after["mirror"]["callerRegistrations"] == 0;
            if a_mounts_empty && no_callers {
                Ok(())
            } else {
                Err(format!("split mount or callers survived unmount: {a_after}").into())
            }
        }
        .await,
    );
    record(
        &mut cleanup_errors,
        async {
            let b_after = host.describe_provider().await?;
            let native_services = b_after["nativeServices"].clone();
            if b_after["nativeRegistrations"] == 0 && has_service(&native_services, "dsh.schedule")
            {
                Ok(())
            } else {
                Err(format!("B native schedule registrations not clean: {b_after}").into())
            }
        }
        .await,
    );
    record(&mut cleanup_errors, host.stop_provider().await.map(|_| ()));
    record(&mut cleanup_errors, host.shutdown().await);
    record(
        &mut cleanup_errors,
        if !process_alive(plugin.pid)
            && !process_alive(provider_snapshot.pid)
            && !split_root.join(&plugin.id).exists()
            && !split_root.join(&provider_snapshot.id).exists()
        {
            Ok(())
        } else {
            Err("split worker processes or runtime directories survived shutdown".into())
        },
    );

    let (native_trace, native_guidance) =
        native_outcome.map_err(|error| format!("native schedule matrix failed: {error}"))?;
    let (split_trace, split_guidance) =
        split_outcome.map_err(|error| format!("split schedule matrix failed: {error}"))?;
    if let Some(error) = cleanup_errors.into_iter().next() {
        return Err(error);
    }
    assert!(
        native_guidance && split_guidance,
        "both model conversations must include guidance"
    );
    assert_eq!(
        split_trace, native_trace,
        "native and split traces must match"
    );
    for method in ["create", "list", "view", "edit"] {
        assert!(
            b_calls[format!("dsh.schedule.{method}")]
                .as_u64()
                .unwrap_or(0)
                > 0,
            "split matrix must reach native dsh.schedule.{method}: {b_calls}"
        );
    }
    Ok(())
}

const MANUAL_SCHEDULE_FINAL: &str = "AIOS_MANUAL_WEB_SCHEDULE_DONE_20261227";

fn manual_schedule_prompt() -> String {
    let title = "Manual browser schedule check";
    let task_prompt = "Browser verification task; delete it immediately after viewing.";
    format!(
        "Perform this exact three-step schedule tool sequence, making one tool call at a time and waiting for each tool result before the next call:\n\
         1. Call schedule_create exactly once with title={title:?}, prompt={task_prompt:?}, target=\"this_session\", and rrule set to this exact two-line value (one actual newline between the two lines, never literal backslash+n characters):\n{SCHEDULE_RRULE}\n\
         2. Call schedule_view exactly once with id equal to the exact id returned by schedule_create.\n\
         3. Call schedule_edit exactly once with id equal to that same task id and action=\"delete\". Omit all optional patch fields and expectedUpdatedAt.\n\
         Do not call schedule_list or any non-schedule tool. After step 3 returns deleted=true, reply with exactly {MANUAL_SCHEDULE_FINAL} and nothing else."
    )
}

#[test]
fn manual_schedule_overlay_uses_standin_without_driver_or_mock() -> TestResult<()> {
    let temp = tempfile::tempdir()?;
    let overlay = generate_manual_web_overlay(
        temp.path(),
        &default_dsh_root(),
        "manual-schedule-overlay-test.patch.yml",
    )?;
    let yaml = std::fs::read_to_string(overlay)?;
    assert!(yaml.contains("- id: dsh-standin\n"));
    assert!(yaml.contains(
        "- id: tool-schedule\n      name: '@deepseek-ai/dsh-tool-schedule'\n      disabled: true\n"
    ));
    assert!(yaml.contains("provider: deepseek-official"));
    assert!(!yaml.contains("mock-llm"));
    assert!(!yaml.contains("dsh-web-test-driver"));
    Ok(())
}

/// Start a persistent, browser-driven Schedule split without the native Agent test driver.
/// The operator runs one create → view → delete prompt in a `standard`-preset chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "interactive browser verification; requires DEEPSEEK_API_KEY and Enter"]
async fn manual_web_browser_schedule_split() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml")
            .exists()
    );
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-tool-schedule/lib/index.js")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let work = temp.path().join("work");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&work)?;

    let overlay =
        generate_manual_web_overlay(temp.path(), &dsh_root, "web-manual-schedule.patch.yml")?;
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
        SplitComponent::ToolSchedule,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-schedule"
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

    let prompt = manual_schedule_prompt();
    println!("\n=== MANUAL DSH WEB SPLIT: SCHEDULE ===");
    println!(
        "A pid={} (original tool-schedule + adapter only)",
        plugin.pid
    );
    println!("B pid={} (official Web profile)", provider_snapshot.pid);
    println!("Interop directory: {}", interop_root.display());
    println!("Workspace: {}", work.display());
    println!("Preset: standard");
    println!("Model: deepseek-official / deepseek-flash");
    println!("\nBrowser prompt (submit once in a new standard-preset chat):\n{prompt}");
    println!("Expected visible final marker: {MANUAL_SCHEDULE_FINAL}");
    println!(
        "\nWait for the B stdout 'dsh web:' URL, open the complete URL including its token, and keep the standard preset / deepseek-flash model."
    );
    println!(
        "The prompt creates a 2099 future task, views it, and deletes it by action=\"delete\" so no test task remains."
    );
    println!("Press Enter here after the final marker appears; do not use Ctrl+C.\n");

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
    let creates = b["calls"]["dsh.schedule.create"].as_u64().unwrap_or(0);
    let views = b["calls"]["dsh.schedule.view"].as_u64().unwrap_or(0);
    let edits = b["calls"]["dsh.schedule.edit"].as_u64().unwrap_or(0);
    println!("Observed split dsh.schedule.create calls: {creates}");
    println!("Observed split dsh.schedule.view calls: {views}");
    println!("Observed split dsh.schedule.edit calls: {edits}");
    println!("A mount state: {}", a["mounts"][0]["fiberState"]);

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    assert!(
        creates >= 1,
        "expected at least one dsh.schedule.create call, got {creates}"
    );
    assert!(
        views >= 1,
        "expected at least one dsh.schedule.view call, got {views}"
    );
    assert!(
        edits >= 1,
        "expected at least one dsh.schedule.edit call, got {edits}"
    );
    Ok(())
}

/// Opt-in live API evidence; ordinary offline runs never require a key and the
/// real overlay never mounts mock-llm.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_and_split_schedule() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let task_prompt = format!("Real schedule verification {}", std::process::id());
    let real_prompt = |title: &str| {
        format!(
            "Use the schedule_create tool exactly once with these exact arguments: title={title:?}, prompt={task_prompt:?}, target=\"this_session\". Set rrule to the following exact two-line value, using an actual newline between the two lines and never the two literal characters backslash+n:\n{SCHEDULE_RRULE}\nDo not call schedule_list or any other tool. After receiving the schedule_create tool result, reply exactly {REAL_FINAL_TEXT}."
        )
    };
    let unused_requests = temp.path().join("unused-real-requests.jsonl");

    let native_title = format!("real-native-schedule-{}", std::process::id());
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        true,
        "web-real-schedule-native.patch.yml",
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
        run_payload(
            "web-real-native-schedule",
            &real_prompt(&native_title),
            &work,
            true,
        ),
    )
    .await?;
    assert_real_create_turn(&native, "web-real-native-schedule", &native_title);
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(
        native_disposed["disposed"],
        json!(["web-real-native-schedule"])
    );
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(native_id).exists());

    let split_title = format!("real-split-schedule-{}", std::process::id());
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        true,
        "web-real-schedule-split.patch.yml",
    )?;
    assert!(
        !std::fs::read_to_string(&split_overlay)?.contains("mock-llm"),
        "real split overlay must not mount mock-llm"
    );
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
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
        SplitComponent::ToolSchedule,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-schedule"
    );

    let first = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-real-split-schedule",
            &real_prompt(&split_title),
            &work,
            true,
        ),
    )
    .await?;
    assert_real_create_turn(&first, "web-real-split-schedule", &split_title);
    assert!(
        host.describe_provider().await?["calls"]["dsh.schedule.create"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(provider_snapshot.pid));
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    assert_ne!(restarted.pid, provider_snapshot.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 2).await?;

    let second_title = format!("real-split-restart-{}", std::process::id());
    let second = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-real-split-schedule-restarted",
            &real_prompt(&second_title),
            &work,
            true,
        ),
    )
    .await?;
    assert_real_create_turn(&second, "web-real-split-schedule-restarted", &second_title);
    assert!(
        host.describe_provider().await?["calls"]["dsh.schedule.create"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        disposed["disposed"],
        json!(["web-real-split-schedule-restarted"])
    );
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    let b_unmounted = host.describe_provider().await?;
    assert_eq!(b_unmounted["nativeRegistrations"], 0);
    assert_b_root_schedule_service(&b_unmounted);

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_and_split_schedule_crud() -> TestResult<()> {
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

    fn process_env(pid: u32, key: &str) -> TestResult<Option<String>> {
        let environ = std::fs::read_to_string(format!("/proc/{pid}/environ"))?;
        let prefix = format!("{key}=");
        Ok(environ
            .split('\0')
            .find_map(|entry| entry.strip_prefix(&prefix).map(str::to_owned)))
    }

    fn crud_prompt(
        title: &str,
        updated_title: &str,
        task_prompt: &str,
        final_text: &str,
    ) -> String {
        format!(
            "Perform this exact six-step schedule tool sequence, making one tool call at a time and waiting for each tool result before the next call:\n\
             1. Call schedule_create exactly once with title={title:?}, prompt={task_prompt:?}, target=\"this_session\", and rrule set to this exact two-line value (one actual newline between the two lines, never literal backslash+n characters):\n{SCHEDULE_RRULE}\n\
             2. Call schedule_view exactly once with id equal to the exact id returned by schedule_create.\n\
             3. Call schedule_edit exactly once with id equal to that same task id, action=\"update\", and title={updated_title:?}. Omit all other optional patch fields.\n\
             4. Call schedule_view exactly once with id equal to that same task id.\n\
             5. Call schedule_edit exactly once with id equal to that same task id and action=\"delete\". Omit all optional patch fields and expectedUpdatedAt.\n\
             6. Call schedule_view exactly once with id equal to that same task id; it must return schedule_not_found.\n\
             Do not call schedule_list or any non-schedule tool. After step 6 returns schedule_not_found, reply with exactly {final_text} and nothing else."
        )
    }

    fn crud_payload(
        session_id: &str,
        prompt: &str,
        work: &Path,
        provider: &str,
        model: &str,
    ) -> Value {
        let payload = run_payload(session_id, prompt, work, true);
        assert_eq!(payload["provider"], provider);
        assert_eq!(payload["model"], model);
        assert_eq!(payload["maxTokens"], 512);
        assert_eq!(payload["reasoningEffort"], "off");
        payload
    }

    fn call_arguments(call_event: &Value) -> Value {
        let arguments = &call_event["data"]["arguments"];
        arguments
            .as_str()
            .map(|text| serde_json::from_str(text).unwrap_or(Value::Null))
            .unwrap_or_else(|| arguments.clone())
    }

    fn assert_real_crud_turn(
        turn: &Value,
        session_id: &str,
        initial_title: &str,
        updated_title: &str,
        task_prompt: &str,
        final_text: &str,
    ) -> TestResult<Value> {
        assert_schedule_tools_visible(turn);
        let events = turn["events"].as_array().expect("turn events array");
        let calls = events_of_kind(events, "tool/call");
        let results = events_of_kind(events, "tool/result");
        assert_eq!(calls.len(), 6, "expected six CRUD tool calls: {calls:?}");
        assert_eq!(
            results.len(),
            6,
            "expected six CRUD tool results: {results:?}"
        );
        let expected_names = [
            "schedule_create",
            "schedule_view",
            "schedule_edit",
            "schedule_view",
            "schedule_edit",
            "schedule_view",
        ];
        let actual_names: Vec<_> = calls
            .iter()
            .map(|call| call["data"]["name"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(actual_names, expected_names, "exact CRUD tool order");

        let mut values = Vec::with_capacity(results.len());
        for result_event in &results {
            assert_eq!(result_event["data"]["error"], Value::Null);
            assert_ne!(result_event["data"]["message"]["isError"], true);
            let (_, value) = result_text_and_json(result_event);
            values.push(value);
        }

        assert_created_task(&values[0], session_id, initial_title, task_prompt);
        assert_model_task_omissions(&values[0]);
        let id = values[0]["id"].clone();

        assert_eq!(call_arguments(calls[1])["id"], id);
        assert_eq!(values[1]["id"], id);
        assert_eq!(values[1]["title"], initial_title);
        assert_eq!(values[1]["status"], "active");
        assert_model_task_omissions(&values[1]);

        assert_eq!(call_arguments(calls[2])["action"], "update");
        assert_eq!(call_arguments(calls[2])["title"], updated_title);
        assert_eq!(values[2]["id"], id);
        assert_eq!(values[2]["title"], updated_title);
        assert_eq!(values[2]["prompt"], task_prompt);
        assert_eq!(values[2]["status"], "active");
        assert_ne!(values[2]["updatedAt"], values[0]["updatedAt"]);
        assert_model_task_omissions(&values[2]);

        assert_eq!(call_arguments(calls[3])["id"], id);
        assert_eq!(values[3]["id"], id);
        assert_eq!(values[3]["title"], updated_title);
        assert_eq!(values[3]["updatedAt"], values[2]["updatedAt"]);
        assert_model_task_omissions(&values[3]);

        assert_eq!(call_arguments(calls[4])["action"], "delete");
        assert_eq!(
            values[4],
            json!({ "id": id, "deleted": true }),
            "delete must succeed without an error body"
        );

        assert_eq!(call_arguments(calls[5])["id"], id);
        assert_eq!(
            values[5],
            json!({ "id": id, "code": "schedule_not_found" }),
            "final view after delete must report schedule_not_found"
        );
        assert!(
            assistant_text(events).contains(final_text),
            "real CRUD final text mismatch: {}",
            assistant_text(events)
        );

        Ok(json!({
            "kind": values[0]["kind"],
            "initialTitle": values[0]["title"],
            "updatedTitle": values[3]["title"],
            "status": values[3]["status"],
            "targetKind": values[0]["target"]["kind"],
            "rrule": values[0]["rrule"],
            "deleted": values[4]["deleted"],
            "finalViewCode": values[5]["code"],
        }))
    }

    const CRUD_FINAL: &str = "AIOS_WEB_REAL_SCHEDULE_CRUD_DONE";
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let unused_requests = temp.path().join("unused-real-crud-requests.jsonl");

    let initial_title = format!("real-crud-title-{}", std::process::id());
    let updated_title = format!("real-crud-renamed-{}", std::process::id());
    let task_prompt = format!("Real CRUD schedule prompt {}", std::process::id());
    let prompt = crud_prompt(&initial_title, &updated_title, &task_prompt, CRUD_FINAL);

    // Native: original tool-schedule and dsh.schedule both in B, DeepSeek only.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        true,
        "web-real-crud-native.patch.yml",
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
    assert!(!native_spec.env.contains_key("AIOS_DSH_MOCK_SCHEDULE_CALLS"));
    let native_root = temp.path().join("n");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    assert_eq!(
        process_env(native_pid, "DEEPSEEK_API_KEY")?,
        Some(api_key.clone())
    );
    let native = run_agent(
        &native_worker,
        crud_payload(
            "web-real-crud-native",
            &prompt,
            &work,
            "deepseek-official",
            "deepseek-flash",
        ),
    )
    .await?;
    let native_summary = assert_real_crud_turn(
        &native,
        "web-real-crud-native",
        &initial_title,
        &updated_title,
        &task_prompt,
        CRUD_FINAL,
    )?;
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(native_disposed["disposed"], json!(["web-real-crud-native"]));
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());
    native_guard.0.clear();

    // Split: unmodified tool module in A with dummy key, native schedule in B with real key.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        true,
        "web-real-crud-split.patch.yml",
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
    assert!(!provider.env.contains_key("AIOS_DSH_MOCK_SCHEDULE_CALLS"));
    let agent_spec = plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root);
    assert_eq!(
        agent_spec.env.get("DEEPSEEK_API_KEY").map(String::as_str),
        Some("unified-adapter-m0-not-a-credential")
    );
    assert!(!agent_spec.env.contains_key("AIOS_DSH_MOCK_SCHEDULE_CALLS"));

    let split_root = temp.path().join("s");
    let host = DshHost::start_component(
        &split_root,
        agent_spec,
        provider,
        SplitComponent::ToolSchedule,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, provider_snapshot.pid]);

    assert_eq!(
        process_env(plugin.pid, "DEEPSEEK_API_KEY")?,
        Some("unified-adapter-m0-not-a-credential".to_owned()),
        "A must keep the dummy credential"
    );
    assert_ne!(
        process_env(plugin.pid, "DEEPSEEK_API_KEY")?.as_deref(),
        Some(api_key.as_str()),
        "A must never receive the real DeepSeek key"
    );
    assert_eq!(
        process_env(provider_snapshot.pid, "DEEPSEEK_API_KEY")?,
        Some(api_key.clone()),
        "B must hold the real DeepSeek key"
    );

    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(mounts(&description)[0]["instance"], TOOL_SCHEDULE_MOUNT_ID);
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-schedule"
    );
    assert!(
        mounts(&description)
            .iter()
            .all(|mount| mount["module"] != "mock-llm")
    );

    let first = run_agent(
        &host.provider_handle().await,
        crud_payload(
            "web-real-crud-split",
            &prompt,
            &work,
            "deepseek-official",
            "deepseek-flash",
        ),
    )
    .await?;
    let first_summary = assert_real_crud_turn(
        &first,
        "web-real-crud-split",
        &initial_title,
        &updated_title,
        &task_prompt,
        CRUD_FINAL,
    )?;
    assert_eq!(
        first_summary, native_summary,
        "native and split CRUD must match"
    );
    let pre_restart_calls = host.describe_provider().await?["calls"].clone();
    assert!(
        pre_restart_calls["dsh.schedule.create"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    assert!(pre_restart_calls["dsh.schedule.view"].as_u64().unwrap_or(0) >= 3);
    assert!(pre_restart_calls["dsh.schedule.edit"].as_u64().unwrap_or(0) >= 2);
    assert_b_root_schedule_service(&host.describe_provider().await?);

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(provider_snapshot.pid));
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.id, provider_snapshot.id);
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    assert_ne!(restarted.pid, provider_snapshot.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert_eq!(
        process_env(plugin.pid, "DEEPSEEK_API_KEY")?.as_deref(),
        Some("unified-adapter-m0-not-a-credential")
    );
    assert_eq!(
        process_env(restarted.pid, "DEEPSEEK_API_KEY")?,
        Some(api_key.clone())
    );
    let restarted_mount = wait_fiber_state(&host, 2).await?;
    assert_eq!(
        mounts(&restarted_mount)[0]["module"],
        "@deepseek-ai/dsh-tool-schedule"
    );

    let second = run_agent(
        &host.provider_handle().await,
        crud_payload(
            "web-real-crud-split-restarted",
            &prompt,
            &work,
            "deepseek-official",
            "deepseek-flash",
        ),
    )
    .await?;
    let second_summary = assert_real_crud_turn(
        &second,
        "web-real-crud-split-restarted",
        &initial_title,
        &updated_title,
        &task_prompt,
        CRUD_FINAL,
    )?;
    assert_eq!(
        second_summary, native_summary,
        "restarted split CRUD must match native CRUD"
    );
    let restarted_calls = host.describe_provider().await?["calls"].clone();
    assert!(restarted_calls["dsh.schedule.create"].as_u64().unwrap_or(0) >= 1);
    assert!(restarted_calls["dsh.schedule.view"].as_u64().unwrap_or(0) >= 3);
    assert!(restarted_calls["dsh.schedule.edit"].as_u64().unwrap_or(0) >= 2);

    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        disposed["disposed"],
        json!(["web-real-crud-split-restarted"])
    );
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        0
    );
    let b_unmounted = host.describe_provider().await?;
    assert_eq!(b_unmounted["nativeRegistrations"], 0);
    assert_b_root_schedule_service(&b_unmounted);

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted.id).exists());
    guard.0.clear();
    Ok(())
}
