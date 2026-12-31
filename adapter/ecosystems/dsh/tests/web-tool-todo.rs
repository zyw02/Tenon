//! Native `web` profile (`dsh-base` + `dsh-web-app`) `tool-todo` split.
//!
//! Both sides run a Web Agent on the `standard` preset with its nested
//! `tool-todo` row (and its `config`) removed. Native B enables root
//! `tool-todo`; split B disables root `tool-todo` and A mounts only the
//! unmodified `@deepseek-ai/dsh-tool-todo` module, reaching B's `tools` and
//! `sessionProjections` services through the mirror contracts.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    DEFAULT_TOOL_TODO_MAX_REMINDER_CHARS, DshHost, SplitComponent, TOOL_TODO_MIN_REMINDER_CHARS,
    TOOL_TODO_MOUNT_ID, WEB_AGENT_TEST_CONTRACT, WebProviderWorkerOptions,
    contracts::TOOL_TODO_CONTRACTS, default_dsh_root, plugin_worker_spec, web_agent_test_contract,
    web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, Interop, InteropError, WorkerHandle, WorkerSpec};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const FINAL_TEXT: &str = "AIOS_DSH_WEB_TODO_FINAL_9C41D2";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_TODO_DONE";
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

fn any_process_args_contain(fragment: &str) -> bool {
    let output = Command::new("ps")
        .args(["-eo", "args="])
        .output()
        .expect("ps must execute for process leak checks");
    assert!(
        output.status.success(),
        "ps failed during process leak check"
    );
    let lines = String::from_utf8(output.stdout).expect("ps output must be UTF-8");
    lines
        .lines()
        .any(|line| line.contains(fragment) && !line.contains("ps -eo args="))
}

fn standard_preset_without_tool_todo(dsh_root: &Path) -> TestResult<String> {
    let source = std::fs::read_to_string(
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml"),
    )?;
    let selected = "          - id: tool-todo\n            name: '@deepseek-ai/dsh-tool-todo'\n            config:\n              allowParallelInProgress: true\n";
    assert_eq!(
        source.matches(selected).count(),
        1,
        "the pinned Web standard preset must contain exactly one tool-todo row with config"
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
    assert!(!patch.contains("- id: tool-todo\n"));
    assert!(!patch.contains("@deepseek-ai/dsh-tool-todo"));
    assert!(patch.contains("- id: tool-bash\n"));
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
    native_root_todo: bool,
    real: bool,
    name: &str,
) -> TestResult<PathBuf> {
    generate_web_overlay_with_config(
        directory,
        dsh_root,
        native_root_todo,
        real,
        name,
        "        allowParallelInProgress: true\n        reminder:\n          enabled: false\n",
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn generate_web_overlay_with_config(
    directory: &Path,
    dsh_root: &Path,
    native_root_todo: bool,
    real: bool,
    name: &str,
    todo_config_yaml: &str,
    use_rules: bool,
    disable_extra_todo_presets: bool,
) -> TestResult<PathBuf> {
    let mut yaml = standard_preset_without_tool_todo(dsh_root)?;
    yaml.push_str(&format!(
        "- insert:\n    - id: tool-todo\n      name: '@deepseek-ai/dsh-tool-todo'\n      disabled: {}\n      config:\n{todo_config_yaml}",
        if native_root_todo {
            "false"
        } else {
            "true"
        }
    ));
    if disable_extra_todo_presets {
        // The native ptc and cordis presets eagerly mount their own tool-todo
        // registration. Disable those two unrelated preset rows in this test
        // overlay so the isolated root/A-mounted todos definition is the sole
        // registrant and its real projection change-feed is exercised.
        yaml.push_str(
            "- id: preset-ptc\n  disabled: true\n- id: preset-cordis\n  disabled: true\n",
        );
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
        let script_field = if use_rules {
            "          rules: !!js JSON.parse(process.env.AIOS_DSH_MOCK_TODO_RULES)\n"
        } else {
            "          calls: !!js JSON.parse(process.env.AIOS_DSH_MOCK_TODO_CALLS)\n"
        };
        yaml.push_str(&format!(
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n{script_field}          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT ?? '{FINAL_TEXT}'\n",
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

fn scripted_todo_calls(first: &str, second: &str) -> String {
    // First call carries surrounding whitespace that todo_write must trim;
    // the second call repeats one trimmed content and must fail validation
    // without appending another todo/write event.
    serde_json::to_string(&json!([
        {
            "name": "todo_write",
            "arguments": {
                "todos": [
                    { "content": format!("  {first}  "), "status": "in_progress" },
                    { "content": second, "status": "pending" }
                ]
            }
        },
        {
            "name": "todo_write",
            "arguments": {
                "todos": [
                    { "content": first, "status": "completed" },
                    { "content": format!(" {first} "), "status": "pending" }
                ]
            }
        }
    ]))
    .expect("todo script serializes")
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

fn run_payload(session_id: &str, text: &str, work: &Path, real: bool) -> Value {
    let mut payload = json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": if real { "deepseek-official" } else { "mock" },
        "model": if real { "deepseek-flash" } else { "scripted-todo" },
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

fn assert_todo_tool_visible(result: &Value) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
    let visible = result["visibleTools"].as_array().expect("visible tools");
    assert_eq!(
        count_tool(visible, "todo_write"),
        1,
        "Agent must see exactly one todo_write: {visible:?}"
    );
}

fn expected_todos(first: &str, second: &str) -> Value {
    json!([
        { "content": first, "status": "in_progress" },
        { "content": second, "status": "pending" }
    ])
}

async fn assert_session_projection(
    worker: &WorkerHandle,
    session_id: &str,
    first: &str,
    second: &str,
) -> TestResult<()> {
    let described = describe_agents(worker).await?;
    let sessions = described["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("driver describe had no sessions: {described}"));
    let session = sessions
        .iter()
        .find(|entry| entry["id"] == session_id)
        .unwrap_or_else(|| panic!("session {session_id} missing from describe: {described}"));
    assert_eq!(
        session["todoProjection"],
        expected_todos(first, second),
        "B's real todos projection must equal the trimmed todo list"
    );
    Ok(())
}

async fn assert_scripted_todo_turn(
    worker: &WorkerHandle,
    result: &Value,
    session_id: &str,
    first: &str,
    second: &str,
) -> TestResult<()> {
    assert_todo_tool_visible(result);
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 2, "expected two todo_write calls: {calls:?}");
    assert!(
        calls
            .iter()
            .all(|call| call["data"]["name"] == "todo_write")
    );

    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 2, "expected two tool results: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_ne!(
        results[0]["data"]["message"]["isError"], true,
        "valid todo_write must succeed: {result:?}"
    );
    assert_eq!(
        result_text(results[0]),
        "Updated todo list: 1 pending, 1 in progress, 0 completed.",
        "first todo_write counts mismatch"
    );

    assert_eq!(
        results[1]["data"]["message"]["isError"], true,
        "duplicate trimmed content must be a parameter error: {result:?}"
    );

    let writes = events_of_kind(events, "todo/write");
    assert_eq!(
        writes.len(),
        1,
        "todo/write must be appended exactly once (invalid second call must not append): {events:?}"
    );
    assert_eq!(writes[0]["data"]["todos"], expected_todos(first, second));
    let write_pos = events
        .iter()
        .position(|event| event["type"] == "todo/write")
        .expect("todo/write position");
    let first_result_pos = events
        .iter()
        .position(|event| event["type"] == "tool/result")
        .expect("first tool/result position");
    assert!(
        write_pos < first_result_pos,
        "todo/write must precede the first tool/result: write={write_pos} result={first_result_pos}"
    );
    assert!(
        assistant_text(events).contains(FINAL_TEXT),
        "assistant text did not contain {FINAL_TEXT}: {events:?}"
    );
    assert_session_projection(worker, session_id, first, second).await?;
    Ok(())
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

fn assert_todo_split_mount(description: &Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    assert_eq!(mounts(description)[0]["instance"], TOOL_TODO_MOUNT_ID);
    assert_eq!(
        mounts(description)[0]["module"],
        "@deepseek-ai/dsh-tool-todo"
    );
    assert_eq!(mounts(description)[0]["fiberState"], 2);
    let mut services: Vec<_> = mounts(description)[0]["services"]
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
            "dsh.sessionProjections",
            "dsh.tools",
            "dsh.tools.lookup"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_todo_with_restart() -> TestResult<()> {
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
            .join("node_modules/@deepseek-ai/dsh-tool-todo/lib/index.js")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;

    // Native baseline: standard preset minus nested tool-todo, plus root
    // tool-todo enabled in B with reminder disabled.
    let native_first = format!("native-first-{}", std::process::id());
    let native_second = format!("native-second-{}", std::process::id());
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        false,
        "web-todo-native.patch.yml",
    )?;
    let native_root = temp.path().join("native-interop");
    let mut native_spec = web_spec(
        &node,
        &dsh_root,
        &native_overlay,
        &native_home,
        &work,
        &native_requests,
    );
    native_spec.env.insert(
        "AIOS_DSH_MOCK_TODO_CALLS".into(),
        scripted_todo_calls(&native_first, &native_second),
    );
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-native-todo",
            "Write a todo list and try a duplicate.",
            &work,
            false,
        ),
    )
    .await?;
    assert_scripted_todo_turn(
        &native_worker,
        &native,
        "web-native-todo",
        &native_first,
        &native_second,
    )
    .await?;
    assert_scripted_conversation(&scripted_requests(&native_requests)?, 1)?;
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(native_disposed["disposed"], json!(["web-native-todo"]));
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());
    native_guard.0.clear();

    // Split: B root tool-todo disabled; A mounts only original tool-todo.
    let split_first = format!("split-first-{}", std::process::id());
    let split_second = format!("split-second-{}", std::process::id());
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        false,
        "web-todo-split.patch.yml",
    )?;
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &split_requests,
    );
    provider.env.insert(
        "AIOS_DSH_MOCK_TODO_CALLS".into(),
        scripted_todo_calls(&split_first, &split_second),
    );
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolTodo,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, provider_snapshot.pid]);
    assert_todo_split_mount(&host.describe_plugin().await?);

    let split_session = "web-split-todo";
    let split = run_agent(
        &host.provider_handle().await,
        run_payload(
            split_session,
            "Write a todo list through the split and try a duplicate.",
            &work,
            false,
        ),
    )
    .await?;
    assert_scripted_todo_turn(
        &host.provider_handle().await,
        &split,
        split_session,
        &split_first,
        &split_second,
    )
    .await?;
    let b_before_stop = host.describe_provider().await?;
    assert!(
        b_before_stop["nativeRegistrations"].as_u64().unwrap_or(0) >= 2,
        "B must track mirrored tool and projection registrations: {b_before_stop}"
    );
    let a_before_stop = host.describe_plugin().await?;
    assert!(
        a_before_stop["mirror"]["callerRegistrations"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "A must track caller registrations: {a_before_stop}"
    );

    // B stop/restart with no in-flight turn. A keeps PID/epoch and its fiber
    // moves ACTIVE -> PENDING (0) -> ACTIVE (2).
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
    assert!(!process_alive(provider_snapshot.pid));
    assert_todo_split_mount(&wait_fiber_state(&host, 2).await?);

    let after_restart_session = "web-split-todo-after-restart";
    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            after_restart_session,
            "Write the todo list again after restart.",
            &work,
            false,
        ),
    )
    .await?;
    assert_scripted_todo_turn(
        &host.provider_handle().await,
        &after_restart,
        after_restart_session,
        &split_first,
        &split_second,
    )
    .await?;
    let b_after_restart = host.describe_provider().await?;
    assert_eq!(
        b_after_restart["nativeRegistrations"], b_before_stop["nativeRegistrations"],
        "restart must not register duplicate tools or projections on B: {b_after_restart}"
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        a_before_stop["mirror"]["callerRegistrations"]
    );
    assert_scripted_conversation(&scripted_requests(&split_requests)?, 2)?;

    // Unmount A's component: registrations on B are revoked and caller
    // bookkeeping on A drops to zero. The ptc and cordis presets are eagerly
    // mounted by the native Host and retain their own `todos` projection, so
    // only A's one reference may disappear.
    let described_before = describe_agents(&host.provider_handle().await).await?;
    let before_refs = described_before["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["id"] == after_restart_session)
        .map(|entry| entry["todoProjectionRefs"].as_u64().unwrap_or(0))
        .expect("restarted session must be present before unmount");
    host.unmount_plugin().await?;
    let a_unmounted = host.describe_plugin().await?;
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], 0);
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], 0);
    let b_unmounted = host.describe_provider().await?;
    assert_eq!(b_unmounted["nativeRegistrations"], 0);
    let described_after = describe_agents(&host.provider_handle().await).await?;
    let unmounted_session = described_after["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["id"] == after_restart_session)
        .unwrap_or_else(|| panic!("session {after_restart_session} missing: {described_after}"));
    let after_refs = unmounted_session["todoProjectionRefs"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(
        after_refs + 1,
        before_refs,
        "unmount must release exactly A's projection reference while preserving native ptc/cordis registrations: before={before_refs}, after={after_refs}"
    );

    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(disposed["disposed"].as_array().map(Vec::len), Some(1));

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

fn assert_real_todo_turn(result: &Value, expected_contents: &[&str]) {
    assert_todo_tool_visible(result);
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(
        calls.len(),
        1,
        "expected exactly one todo_write call: {calls:?}"
    );
    assert_eq!(calls[0]["data"]["name"], "todo_write");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 1, "expected one tool result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_ne!(
        results[0]["data"]["message"]["isError"], true,
        "real todo_write failed: {result:?}"
    );
    assert_eq!(
        result_text(results[0]),
        "Updated todo list: 1 pending, 1 in progress, 0 completed.",
        "real todo_write counts mismatch: {result:?}"
    );
    let writes = events_of_kind(events, "todo/write");
    assert_eq!(writes.len(), 1, "expected one todo/write event: {events:?}");
    assert_eq!(
        writes[0]["data"]["todos"],
        json!([
            { "content": expected_contents[0], "status": "in_progress" },
            { "content": expected_contents[1], "status": "pending" }
        ])
    );
    assert!(
        assistant_text(events).contains(REAL_FINAL_TEXT),
        "assistant text did not contain {REAL_FINAL_TEXT}: {events:?}"
    );
}

/// Opt-in live API evidence; ordinary offline runs never require a key and the
/// real overlay never mounts mock-llm.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_and_split_todo() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let real_prompt = |first: &str, second: &str| {
        format!(
            "Use the todo_write tool exactly once with exactly these two todos and no others: first item content {first:?} with status \"in_progress\", second item content {second:?} with status \"pending\". Do not call any other tool or repeat todo_write. After receiving the todo_write result, reply exactly {REAL_FINAL_TEXT}."
        )
    };
    let unused_requests = temp.path().join("unused-real-requests.jsonl");

    let native_first = format!("real-native-todo-a-{}", std::process::id());
    let native_second = format!("real-native-todo-b-{}", std::process::id());
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        true,
        "web-real-todo-native.patch.yml",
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
    let native_root = temp.path().join("native-interop");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-real-native-todo",
            &real_prompt(&native_first, &native_second),
            &work,
            true,
        ),
    )
    .await?;
    assert_real_todo_turn(&native, &[&native_first, &native_second]);
    assert_session_projection(
        &native_worker,
        "web-real-native-todo",
        &native_first,
        &native_second,
    )
    .await?;
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(native_disposed["disposed"], json!(["web-real-native-todo"]));
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(native_id).exists());
    native_guard.0.clear();

    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        true,
        "web-real-todo-split.patch.yml",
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
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolTodo,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, provider_snapshot.pid]);
    assert_todo_split_mount(&host.describe_plugin().await?);

    let first_native_text = format!("real-split-todo-a-{}", std::process::id());
    let first_pending_text = format!("real-split-todo-b-{}", std::process::id());
    let first = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-real-split-todo",
            &real_prompt(&first_native_text, &first_pending_text),
            &work,
            true,
        ),
    )
    .await?;
    assert_real_todo_turn(&first, &[&first_native_text, &first_pending_text]);
    assert_session_projection(
        &host.provider_handle().await,
        "web-real-split-todo",
        &first_native_text,
        &first_pending_text,
    )
    .await?;
    assert!(
        host.describe_provider().await?["nativeRegistrations"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    );

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(provider_snapshot.pid));
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    assert_ne!(restarted.pid, provider_snapshot.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 2).await?;

    let second_first = format!("real-restart-todo-a-{}", std::process::id());
    let second_second = format!("real-restart-todo-b-{}", std::process::id());
    let second = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-real-split-todo-restarted",
            &real_prompt(&second_first, &second_second),
            &work,
            true,
        ),
    )
    .await?;
    assert_real_todo_turn(&second, &[&second_first, &second_second]);
    assert_session_projection(
        &host.provider_handle().await,
        "web-real-split-todo-restarted",
        &second_first,
        &second_second,
    )
    .await?;
    let b_after = host.describe_provider().await?;
    assert!(
        b_after["nativeRegistrations"].as_u64().unwrap_or(0) >= 2
            && b_after["nativeRegistrations"].as_u64().unwrap_or(0) <= 4,
        "restart must not duplicate registrations: {b_after}"
    );

    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(disposed["disposed"].as_array().map(Vec::len), Some(1));
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        0
    );
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);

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

const REMINDER_GUIDANCE: &str = r#"An open task list has remained unchanged while the work continued. Reconcile it with actual progress before proceeding when the list is still useful. Invoke `todo_write` with `todos` set to the entire replacement array: move finished work to `completed` as soon as it finishes, mark work currently underway `in_progress`, and leave later work `pending`. Rebuild the array when its items no longer match the task. If tracking adds no value, clear the recorded list with `todos: []`. Keep this maintenance note out of the response to the user."#;
const REMINDER_NOTICE: &str = "[todo items outside this excerpt omitted; rebuild or clear the list instead of guessing their contents]";

fn todo_description(allow_parallel: bool) -> String {
    let active = if allow_parallel {
        "While work remains, keep the todos being worked on `in_progress`, several only when work runs in parallel. "
    } else {
        "While work remains, keep exactly one todo `in_progress`. "
    };
    format!(
        "Record and update a task list to plan multi-step work and show progress; skip it for trivial single-step tasks. Add one todo per concrete step before you start. {active}Mark each todo `completed` as soon as it is done."
    )
}

fn expected_short_reminder(todos: &Value) -> String {
    let mut text = format!("<system-reminder>\n{REMINDER_GUIDANCE}\n\nCurrent todo list:");
    for (index, todo) in todos.as_array().unwrap().iter().enumerate() {
        text.push_str(&format!(
            "\n{}. [{}] {}",
            index + 1,
            todo["status"].as_str().unwrap(),
            serde_json::to_string(&todo["content"]).unwrap()
        ));
    }
    text.push_str("\n</system-reminder>");
    text
}

async fn todo_probe(worker: &WorkerHandle, payload: Value) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "todoProbe",
            payload,
            CallOptions {
                timeout: Some(Duration::from_secs(30)),
                parent_request_id: None,
            },
        )
        .await?)
}

fn find_session<'a>(described: &'a Value, session_id: &str) -> &'a Value {
    described["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("describe had no sessions: {described}"))
        .iter()
        .find(|entry| entry["id"] == session_id)
        .unwrap_or_else(|| panic!("session {session_id} missing from describe: {described}"))
}

fn run_preset_payload(session_id: &str, text: &str, work: &Path, preset: &str) -> Value {
    json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": "mock",
        "model": "scripted-todo",
        "preset": preset,
        "maxTokens": 128,
    })
}

fn session_projection_changes(described: &Value, session: &str) -> Vec<Value> {
    described["projectionChanges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["sessionId"] == session && entry["key"] == "todos")
        .map(|entry| entry["seq"].clone())
        .collect()
}

fn reminder_messages(events: &[Value]) -> Vec<&Value> {
    events
        .iter()
        .filter(|event| {
            event["type"] == "user/message" && event["data"]["source"]["kind"] == "todo-reminder"
        })
        .collect()
}

fn worker_call_options() -> CallOptions {
    CallOptions {
        timeout: Some(Duration::from_secs(60)),
        parent_request_id: None,
    }
}

async fn worker_mount_todo(worker: &WorkerHandle, config: Value) -> Result<Value, InteropError> {
    worker
        .call(
            "adapter.dsh.worker",
            "1",
            "mount",
            json!({
                "instance": TOOL_TODO_MOUNT_ID,
                "config": config,
                "descriptors": TOOL_TODO_CONTRACTS,
            }),
            worker_call_options(),
        )
        .await
}

async fn worker_unmount_todo(worker: &WorkerHandle) -> TestResult<()> {
    worker
        .call(
            "adapter.dsh.worker",
            "1",
            "unmount",
            json!({ "instance": TOOL_TODO_MOUNT_ID }),
            worker_call_options(),
        )
        .await?;
    Ok(())
}

async fn assert_worker_has_no_mounts(worker: &WorkerHandle) -> TestResult<()> {
    let described = worker
        .call(
            "adapter.dsh.worker",
            "1",
            "describe",
            json!({}),
            worker_call_options(),
        )
        .await?;
    assert_eq!(
        described["mounts"],
        json!([]),
        "unexpected mounts: {described}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_todo_config_admission_and_minimums() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let home = temp.path().join("home");
    std::fs::create_dir(&home)?;
    let overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        false,
        "todo-admission.patch.yml",
    )?;
    let provider = web_spec(
        &node,
        &dsh_root,
        &overlay,
        &home,
        &work,
        &temp.path().join("requests.jsonl"),
    );
    let mut provider = provider;
    provider.env.insert(
        "AIOS_DSH_MOCK_TODO_CALLS".into(),
        json!([{ "name": "todo_write", "arguments": { "todos": [] } }]).to_string(),
    );
    let host = DshHost::start_component_unmounted(
        temp.path().join("interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolTodo,
    )
    .await?;
    let mut guard = KillOnDrop(vec![
        host.plugin_worker().pid,
        host.provider_worker().await.pid,
    ]);
    let plugin = host.plugin_handle();

    let min_chars = TOOL_TODO_MIN_REMINDER_CHARS;
    let max_default = DEFAULT_TOOL_TODO_MAX_REMINDER_CHARS;
    assert_eq!(min_chars, 702);
    assert_eq!(max_default, 16_384);

    let invalid_configs = vec![
        (json!({}), "missing allowParallelInProgress"),
        (
            json!({ "allowParallelInProgress": "true" }),
            "string boolean",
        ),
        (json!({ "allowParallelInProgress": 1 }), "numeric boolean"),
        (
            json!({ "allowParallelInProgress": true, "extra": 1 }),
            "unknown top field",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": [] }),
            "array reminder",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "enabled": "yes" } }),
            "string enabled",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "intervalSteps": 0 } }),
            "interval zero",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "intervalSteps": -1 } }),
            "interval negative",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "intervalSteps": 1.5 } }),
            "interval fractional",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "intervalSteps": "2" } }),
            "interval string",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "intervalSteps": 9007199254740992i64 } }),
            "interval above safe integer",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "maxReminderChars": min_chars - 1 } }),
            "max chars below minimum",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "maxReminderChars": 0 } }),
            "max chars zero",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "maxReminderChars": 703.5 } }),
            "max chars fractional",
        ),
        (
            json!({ "allowParallelInProgress": true, "reminder": { "unknown": 1 } }),
            "unknown reminder field",
        ),
    ];
    for (config, label) in invalid_configs {
        let error = worker_mount_todo(&plugin, config.clone())
            .await
            .err()
            .unwrap_or_else(|| panic!("invalid tool-todo config accepted ({label}): {config}"));
        assert_eq!(
            error.code(),
            "invalid_request",
            "unexpected error for {label}: {error}"
        );
        assert_worker_has_no_mounts(&plugin).await?;
    }

    // Descriptor allowlists are enforced even when method names look plausible.
    for bad_descriptors in [
        json!([TOOL_TODO_CONTRACTS[0], TOOL_TODO_CONTRACTS[1]]),
        json!([
            TOOL_TODO_CONTRACTS[0],
            TOOL_TODO_CONTRACTS[1],
            TOOL_TODO_CONTRACTS[2],
            unified_adapter_dsh::contracts::WEB_CONTRACT,
        ]),
    ] {
        let error = plugin
            .call(
                "adapter.dsh.worker",
                "1",
                "mount",
                json!({ "instance": TOOL_TODO_MOUNT_ID, "descriptors": bad_descriptors }),
                worker_call_options(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_request");
        assert_worker_has_no_mounts(&plugin).await?;
    }

    let valid_configs = vec![
        json!({
            "allowParallelInProgress": false,
            "reminder": {
                "enabled": true,
                "intervalSteps": 1,
                "maxReminderChars": min_chars,
            }
        }),
        json!({ "allowParallelInProgress": true }),
        json!({ "allowParallelInProgress": false, "reminder": { "enabled": true } }),
    ];
    for config in valid_configs {
        let mounted = worker_mount_todo(&plugin, config).await?;
        assert_eq!(
            mounted["fiberState"], 2,
            "mounted fiber not ACTIVE: {mounted}"
        );
        assert!(
            mounted["config"]["reminder"]["maxReminderChars"]
                .as_u64()
                .unwrap()
                >= min_chars
        );
        worker_unmount_todo(&plugin).await?;
        assert_worker_has_no_mounts(&plugin).await?;
    }

    let mounted = worker_mount_todo(
        &plugin,
        json!({ "allowParallelInProgress": true, "reminder": { "enabled": true } }),
    )
    .await?;
    assert_eq!(mounted["config"]["reminder"]["enabled"], true);
    assert_eq!(mounted["config"]["reminder"]["intervalSteps"], 64);
    assert_eq!(
        mounted["config"]["reminder"]["maxReminderChars"],
        DEFAULT_TOOL_TODO_MAX_REMINDER_CHARS
    );
    worker_unmount_todo(&plugin).await?;
    host.shutdown().await?;
    assert!(!process_alive(guard.0[0]));
    assert!(!process_alive(guard.0[1]));
    guard.0.clear();

    // Configured host admission surfaces worker invalid_request and cleans up B.
    let bad_temp = tempfile::tempdir()?;
    let bad_work = bad_temp.path().join("work");
    std::fs::create_dir(&bad_work)?;
    let bad_home = bad_temp.path().join("home");
    std::fs::create_dir(&bad_home)?;
    let bad_overlay = generate_web_overlay(
        bad_temp.path(),
        &dsh_root,
        false,
        false,
        "todo-bad-host-config.patch.yml",
    )?;
    let error = DshHost::start_component_configured(
        bad_temp.path().join("interop"),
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
        SplitComponent::ToolTodo,
        json!({ "allowParallelInProgress": true, "reminder": { "intervalSteps": 0 } }),
    )
    .await
    .err()
    .expect("start_component_configured must reject invalid intervalSteps");
    assert!(
        error.to_string().contains("invalid_request")
            || error.to_string().contains("intervalSteps"),
        "unexpected configured mount error: {error}"
    );
    assert!(
        !any_process_args_contain(
            bad_overlay
                .file_name()
                .expect("bad overlay filename")
                .to_string_lossy()
                .as_ref(),
        ),
        "failed configured host start left a B process running"
    );
    Ok(())
}

fn default_behavior_script() -> String {
    let parallel_pair = json!([
        { "content": "p1", "status": "in_progress" },
        { "content": "p2", "status": "in_progress" },
    ]);
    let final_list = json!([
        { "content": "gamma", "status": "completed" },
        { "content": "delta", "status": "pending" },
    ]);
    let calls = json!([
        { "name": "todo_write", "arguments": { "todos": [
            { "content": "  alpha  ", "status": "in_progress" },
            { "content": "beta", "status": "pending" }
        ] } },
        { "name": "todo_write", "arguments": { "todos": parallel_pair } },
        { "name": "todo_write", "arguments": { "todos": [
            { "content": "   ", "status": "pending" }
        ] } },
        { "name": "todo_write", "arguments": { "todos": [
            { "content": "dup", "status": "pending" },
            { "content": " dup ", "status": "completed" }
        ] } },
        { "name": "todo_write", "arguments": { "todos": [
            { "content": "s", "status": "active" }
        ] } },
        { "name": "todo_write", "arguments": { "todos": [
            { "content": "s", "status": "pending", "priority": 1 }
        ] } },
        { "name": "todo_write", "arguments": { "todos": [
            { "content": "s" }
        ] } },
        { "name": "todo_write", "arguments": { "todos": [
            { "status": "pending" }
        ] } },
        { "name": "todo_write", "arguments": {} },
        { "name": "todo_write", "arguments": { "todos": "not-an-array" } },
        { "name": "todo_write", "arguments": { "todos": [] } },
        { "name": "todo_write", "arguments": { "todos": final_list } },
    ]);
    let _ = parallel_pair;
    calls.to_string()
}

async fn run_policy_battery(
    worker: &WorkerHandle,
    requests_path: &Path,
    session_id: &str,
    work: &Path,
    allow_parallel: bool,
    label: &str,
) -> TestResult<()> {
    let parallel_list = json!([
        { "content": "p1", "status": "in_progress" },
        { "content": "p2", "status": "in_progress" },
    ]);
    let first_trimmed = json!([
        { "content": "alpha", "status": "in_progress" },
        { "content": "beta", "status": "pending" },
    ]);
    let final_list = json!([
        { "content": "gamma", "status": "completed" },
        { "content": "delta", "status": "pending" },
    ]);

    let result = run_agent(
        worker,
        run_payload(
            session_id,
            "Run the full todo validation battery.",
            work,
            false,
        ),
    )
    .await?;
    assert_todo_tool_visible(&result);
    let events = result["events"].as_array().unwrap();
    let tool_results = events_of_kind(events, "tool/result");
    assert_eq!(
        tool_results.len(),
        12,
        "expected 12 tool results: {tool_results:?}"
    );
    assert_eq!(events_of_kind(events, "tool/call").len(), 12);

    let valid_indices: Vec<usize> = if allow_parallel {
        vec![0, 1, 10, 11]
    } else {
        vec![0, 10, 11]
    };
    let expected_texts: &[&str] = if allow_parallel {
        &[
            "Updated todo list: 1 pending, 1 in progress, 0 completed.",
            "Updated todo list: 0 pending, 2 in progress, 0 completed.",
            "Updated todo list: 0 pending, 0 in progress, 0 completed.",
            "Updated todo list: 1 pending, 0 in progress, 1 completed.",
        ]
    } else {
        &[
            "Updated todo list: 1 pending, 1 in progress, 0 completed.",
            "Updated todo list: 0 pending, 0 in progress, 0 completed.",
            "Updated todo list: 1 pending, 0 in progress, 1 completed.",
        ]
    };
    let mut valid_cursor = 0;
    for (index, tool_result) in tool_results.iter().enumerate() {
        let is_error = tool_result["data"]["message"]["isError"] == true;
        if valid_indices.contains(&index) {
            assert!(!is_error, "expected call {index} to succeed: {tool_result}");
            assert_eq!(result_text(tool_result), expected_texts[valid_cursor]);
            valid_cursor += 1;
        } else {
            assert!(
                is_error,
                "[{label}] expected call {index} to fail validation (allow_parallel={allow_parallel}): {tool_result}"
            );
            assert!(!result_text(tool_result).is_empty());
        }
    }
    if !allow_parallel {
        assert!(
            result_text(tool_results[1]).contains("at most one task may be in_progress (got 2)")
        );
    }
    assert!(result_text(tool_results[2]).contains("must be a non-empty string"));
    assert!(result_text(tool_results[3]).contains("duplicates"));

    let writes: Vec<&Value> = events_of_kind(events, "todo/write");
    let expected_writes: Vec<Value> = if allow_parallel {
        vec![
            first_trimmed.clone(),
            parallel_list,
            json!([]),
            final_list.clone(),
        ]
    } else {
        vec![first_trimmed.clone(), json!([]), final_list.clone()]
    };
    assert_eq!(
        writes.len(),
        expected_writes.len(),
        "invalid calls appended todo/write: {events:?}"
    );
    for (write, expected) in writes.iter().zip(&expected_writes) {
        assert_eq!(write["data"]["todos"], *expected);
    }

    let description = todo_probe(worker, json!({ "op": "toolDescription" })).await?;
    assert_eq!(
        description["description"],
        json!(todo_description(allow_parallel))
    );

    let present = todo_probe(
        worker,
        json!({
            "op": "presentCall",
            "args": { "todos": [{ "content": "Raw Item", "status": "pending" }] },
        }),
    )
    .await?;
    assert_eq!(
        present["result"],
        json!({
            "card": "generic",
            "title": "Update todo list",
            "kind": "other",
            "rawInput": [{ "content": "Raw Item", "status": "pending" }],
        })
    );

    let event_count_before_non_agent =
        find_session(&describe_agents(worker).await?, session_id)["eventCount"]
            .as_u64()
            .unwrap_or(0);
    let non_agent = todo_probe(
        worker,
        json!({
            "op": "nonAgentExecute",
            "args": { "todos": [{ "content": "unowned task", "status": "pending" }] },
        }),
    )
    .await?;
    assert_eq!(
        non_agent["ok"], false,
        "non-agent execute must fail: {non_agent}"
    );
    assert_eq!(non_agent["error"]["name"], "ToolContextUnavailableError");
    assert_eq!(non_agent["error"]["code"], "TOOL_CONTEXT_UNAVAILABLE");
    assert_eq!(
        non_agent["error"]["message"],
        "todo_write requires an owning agent session"
    );

    let described_after_turn1 = describe_agents(worker).await?;
    let session1 = find_session(&described_after_turn1, session_id);
    assert_eq!(
        session1["eventCount"].as_u64().unwrap_or(0),
        event_count_before_non_agent,
        "non-agent rejection must not append any session event"
    );
    assert_eq!(
        session1["todoProjection"], final_list,
        "turn/end must retain final list"
    );
    assert_eq!(session1["todoProjectionStateVersion"], 2);
    assert_eq!(
        session1["todoReminderRefs"], 0,
        "reminder disabled must not register todoReminder"
    );

    // Turn 2 issues no tool calls: turn/start resets the todos projection to null.
    let turn2 = run_agent(
        worker,
        run_payload(session_id, "Second turn without todo calls.", work, false),
    )
    .await?;
    let events2 = turn2["events"].as_array().unwrap();
    assert!(events_of_kind(events2, "todo/write").is_empty());
    assert!(events_of_kind(events2, "tool/call").is_empty());
    assert_eq!(events_of_kind(events2, "turn/start").len(), 1);
    assert_eq!(events_of_kind(events2, "turn/end").len(), 1);
    assert!(assistant_text(events2).contains(FINAL_TEXT));
    let described_after_turn2 = describe_agents(worker).await?;
    assert_eq!(
        find_session(&described_after_turn2, session_id)["todoProjection"],
        Value::Null,
        "turn/start must reset todos projection to null"
    );

    let requests = scripted_requests(requests_path)?;
    let conversation: Vec<_> = requests
        .iter()
        .filter(|request| request["purpose"] != "session-title")
        .collect();
    assert!(
        conversation.len() >= 14,
        "expected tool-loop requests plus follow-up requests: {}",
        conversation.len()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_todo_default_policy_and_validation_native_and_split() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;

    for allow_parallel in [false, true] {
        let todo_config_yaml = format!(
            "        allowParallelInProgress: {allow_parallel}\n        reminder:\n          enabled: false\n"
        );
        // Native root tool-todo.
        let native_home = temp.path().join(format!("native-home-{allow_parallel}"));
        std::fs::create_dir(&native_home)?;
        let native_requests = temp
            .path()
            .join(format!("native-requests-{allow_parallel}.jsonl"));
        let native_overlay = generate_web_overlay_with_config(
            temp.path(),
            &dsh_root,
            true,
            false,
            &format!("todo-native-{allow_parallel}.patch.yml"),
            &todo_config_yaml,
            false,
            false,
        )?;
        let mut native_spec = web_spec(
            &node,
            &dsh_root,
            &native_overlay,
            &native_home,
            &work,
            &native_requests,
        );
        let script_json = default_behavior_script();
        native_spec
            .env
            .insert("AIOS_DSH_MOCK_TODO_CALLS".into(), script_json.clone());
        let native_root = temp.path().join(format!("native-interop-{allow_parallel}"));
        let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
        let native_pid = native_worker.pid();
        let mut native_guard = KillOnDrop(vec![native_pid]);
        let native_session = format!("policy-native-{allow_parallel}");
        run_policy_battery(
            &native_worker,
            &native_requests,
            &native_session,
            &work,
            allow_parallel,
            "native",
        )
        .await?;
        assert_eq!(
            dispose_agents(&native_worker).await?["disposed"],
            json!([native_session])
        );
        native_interop.shutdown().await?;
        assert!(!process_alive(native_pid));
        native_guard.0.clear();

        // Split A-mounted original tool-todo.
        let split_home = temp.path().join(format!("split-home-{allow_parallel}"));
        std::fs::create_dir(&split_home)?;
        let split_requests = temp
            .path()
            .join(format!("split-requests-{allow_parallel}.jsonl"));
        let split_overlay = generate_web_overlay_with_config(
            temp.path(),
            &dsh_root,
            false,
            false,
            &format!("todo-split-{allow_parallel}.patch.yml"),
            &todo_config_yaml,
            false,
            false,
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
            .insert("AIOS_DSH_MOCK_TODO_CALLS".into(), script_json);
        let split_root = temp.path().join(format!("split-interop-{allow_parallel}"));
        let host = DshHost::start_component_configured(
            &split_root,
            plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
            provider,
            SplitComponent::ToolTodo,
            json!({
                "allowParallelInProgress": allow_parallel,
                "reminder": { "enabled": false },
            }),
        )
        .await?;
        let plugin = host.plugin_worker();
        let provider_snapshot = host.provider_worker().await;
        let mut guard = KillOnDrop(vec![plugin.pid, provider_snapshot.pid]);
        assert_todo_split_mount(&host.describe_plugin().await?);
        let split_session = format!("policy-split-{allow_parallel}");
        run_policy_battery(
            &host.provider_handle().await,
            &split_requests,
            &split_session,
            &work,
            allow_parallel,
            "split",
        )
        .await?;
        assert_eq!(
            dispose_agents(&host.provider_handle().await).await?["disposed"],
            json!([split_session])
        );
        host.unmount_plugin().await?;
        assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
        assert_eq!(
            host.describe_plugin().await?["mirror"]["callerRegistrations"],
            0
        );
        host.shutdown().await?;
        assert!(!process_alive(plugin.pid));
        assert!(!process_alive(provider_snapshot.pid));
        guard.0.clear();
    }
    Ok(())
}

fn reminder_rules() -> String {
    let short_todos = json!([
        { "content": "step one", "status": "in_progress" },
        { "content": "step two", "status": "pending" },
    ]);
    let long_todos = json!([
        { "content": format!("done-{}", "x".repeat(104)), "status": "completed" },
        { "content": format!("doing-{}", "y".repeat(104)), "status": "in_progress" },
        { "content": format!("later-{}", "z".repeat(104)), "status": "pending" },
        { "content": format!("tail-{}", "w".repeat(104)), "status": "pending" },
    ]);
    let completed_short = json!([
        { "content": "step one", "status": "completed" },
        { "content": "step two", "status": "completed" },
    ]);
    json!([
        { "when": "alpha-write-todos", "calls": [{ "name": "todo_write", "arguments": { "todos": short_todos } }], "finalText": "wrote-short" },
        { "when": "beta-long-todos", "calls": [{ "name": "todo_write", "arguments": { "todos": long_todos } }], "finalText": "wrote-long" },
        { "when": "gamma-complete-todos", "calls": [{ "name": "todo_write", "arguments": { "todos": completed_short } }], "finalText": "wrote-completed" },
        { "when": "delta-clear-todos", "calls": [{ "name": "todo_write", "arguments": { "todos": [] } }], "finalText": "cleared-todos" },
        { "when": "omega-tick", "calls": [], "finalText": "tick-final-text" },
    ])
    .to_string()
}

fn line_count(path: &Path) -> TestResult<usize> {
    Ok(std::fs::read_to_string(path)
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0))
}

fn requests_since(path: &Path, skip: usize) -> TestResult<Vec<Value>> {
    let all = scripted_requests(path)?;
    Ok(all.into_iter().skip(skip).collect())
}

fn model_reminder_count(request: &Value) -> usize {
    request["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| {
                    message["role"] == "user"
                        && message["content"].as_array().is_some_and(|blocks| {
                            blocks.iter().any(|block| {
                                block["text"]
                                    .as_str()
                                    .unwrap_or("")
                                    .contains("An open task list has remained unchanged")
                            })
                        })
                })
                .count()
        })
        .unwrap_or(0)
}

fn model_request_has_reminder(request: &Value, expected_text: Option<&str>) -> bool {
    request["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        let text = block["text"].as_str().unwrap_or("");
                        match expected_text {
                            Some(expected) => text == expected,
                            None => text.contains("An open task list has remained unchanged"),
                        }
                    })
                })
        })
    })
}

fn turn_end_reason(events: &[Value]) -> &Value {
    let ends = events_of_kind(events, "turn/end");
    assert_eq!(ends.len(), 1, "expected one turn/end in {events:?}");
    &ends[0]["data"]["reason"]["kind"]
}

#[allow(clippy::too_many_arguments)]
async fn run_reminder_scenario(
    worker: &WorkerHandle,
    requests_path: &Path,
    work: &Path,
    session: &str,
) -> TestResult<Value> {
    let short_todos = json!([
        { "content": "step one", "status": "in_progress" },
        { "content": "step two", "status": "pending" },
    ]);
    let completed_short = json!([
        { "content": "step one", "status": "completed" },
        { "content": "step two", "status": "completed" },
    ]);

    // Turn 1: write two unfinished todos; final assistant message raises counter to 1.
    let before = line_count(requests_path)?;
    let turn1 = run_agent(
        worker,
        run_payload(session, "alpha-write-todos initial", work, false),
    )
    .await?;
    assert_todo_tool_visible(&turn1);
    let events1 = turn1["events"].as_array().unwrap();
    assert_eq!(events_of_kind(events1, "todo/write").len(), 1);
    assert!(reminder_messages(events1).is_empty());
    let described = describe_agents(worker).await?;
    let state = find_session(&described, session);
    assert_eq!(
        state["todoProjection"], short_todos,
        "turn/end retains written todos"
    );
    assert_eq!(
        state["todoReminderProjection"],
        json!({ "unfinishedTodos": short_todos, "assistantMessagesSinceAnchor": 1 })
    );
    assert_eq!(state["todoReminderStateVersion"], 1);
    assert_eq!(state["todoWriteVisible"], true);
    assert!(
        !requests_since(requests_path, before)?
            .iter()
            .any(|request| model_request_has_reminder(request, None)),
        "turn 1 must not contain reminder in model requests"
    );

    // Turn 2: count 1 < interval 2 -> no reminder, counter reaches 2; turn/start nulls todos view.
    let turn2 = run_agent(
        worker,
        run_payload(session, "omega-tick first", work, false),
    )
    .await?;
    assert!(reminder_messages(turn2["events"].as_array().unwrap()).is_empty());
    let described = describe_agents(worker).await?;
    let state = find_session(&described, session);
    assert_eq!(
        state["todoProjection"],
        Value::Null,
        "turn/start resets todos to null"
    );
    assert_eq!(
        state["todoReminderProjection"],
        json!({ "unfinishedTodos": short_todos, "assistantMessagesSinceAnchor": 2 })
    );

    // Turn 3: count 2 >= interval 2 -> exact reminder text/source appended and sent to model.
    // A regular appended listener contributes a marker; the prepended todo listener
    // must append its reminder after that marker, as in native DSH.
    let gate_marker =
        todo_probe(worker, json!({ "op": "setPreStepGate", "mode": "marker" })).await?;
    assert_eq!(gate_marker["mode"], "marker");
    let before3 = line_count(requests_path)?;
    let turn3 = run_agent(
        worker,
        run_payload(session, "omega-tick second", work, false),
    )
    .await?;
    todo_probe(worker, json!({ "op": "setPreStepGate", "mode": "off" })).await?;
    let turn3_events = turn3["events"].as_array().unwrap();
    let marker_index = turn3_events.iter().position(|event| {
        event["type"] == "user/message" && event["data"]["source"]["kind"] == "pre-step-marker"
    });
    let reminder_index = turn3_events.iter().position(|event| {
        event["type"] == "user/message" && event["data"]["source"]["kind"] == "todo-reminder"
    });
    assert!(
        marker_index.is_some() && reminder_index.is_some(),
        "turn 3 must contain both marker and reminder events: {turn3_events:?}"
    );
    assert!(
        marker_index.unwrap() < reminder_index.unwrap(),
        "todo reminder must append after regular pre-step context (prepend ordering): {turn3_events:?}"
    );
    let reminders3 = reminder_messages(turn3_events);
    assert_eq!(
        reminders3.len(),
        1,
        "threshold turn must inject exactly one reminder"
    );
    let expected_text = expected_short_reminder(&short_todos);
    assert_eq!(reminders3[0]["data"]["content"][0]["text"], expected_text);
    assert_eq!(
        reminders3[0]["data"]["source"],
        json!({
            "kind": "todo-reminder",
            "form": "snapshot",
            "sections": [{ "name": "todo-reminder", "text": expected_text }],
        })
    );
    assert_eq!(reminders3[0]["data"]["role"], "user");
    let turn3_requests = requests_since(requests_path, before3)?;
    assert!(
        turn3_requests
            .iter()
            .any(|request| { model_request_has_reminder(request, Some(&expected_text)) }),
        "reminder must reach real model request: {turn3_requests:?}"
    );
    let described = describe_agents(worker).await?;
    assert_eq!(
        find_session(&described, session)["todoReminderProjection"]["assistantMessagesSinceAnchor"],
        1,
        "reminder user/message anchor resets counter before assistant reply"
    );

    // Turn 4: counter back to 1 < 2 -> no duplicate reminder on adjacent step.
    let before4 = line_count(requests_path)?;
    let turn4 = run_agent(
        worker,
        run_payload(session, "omega-tick third", work, false),
    )
    .await?;
    assert!(reminder_messages(turn4["events"].as_array().unwrap()).is_empty());
    assert!(
        requests_since(requests_path, before4)?
            .iter()
            .all(|request| model_reminder_count(request) <= 1),
        "counter-reset turn must not append a second reminder (only historical one may remain)"
    );
    let described = describe_agents(worker).await?;
    assert_eq!(
        find_session(&described, session)["todoReminderProjection"]["assistantMessagesSinceAnchor"],
        2,
        "no new reminder anchor on turn 4 leaves counter at 2"
    );

    // Rejected downstream pre-step at threshold counter=2: skipped and counter not reset.
    let gate_reject =
        todo_probe(worker, json!({ "op": "setPreStepGate", "mode": "reject" })).await?;
    assert_eq!(gate_reject["mode"], "reject");
    let rejected = run_agent(
        worker,
        run_payload(session, "omega-tick rejected", work, false),
    )
    .await?;
    let rejected_events = rejected["events"].as_array().unwrap();
    assert_eq!(turn_end_reason(rejected_events), "blocked");
    assert!(events_of_kind(rejected_events, "assistant/message").is_empty());
    assert!(reminder_messages(rejected_events).is_empty());
    todo_probe(worker, json!({ "op": "setPreStepGate", "mode": "off" })).await?;
    let described = describe_agents(worker).await?;
    assert_eq!(
        find_session(&described, session)["todoReminderProjection"]["assistantMessagesSinceAnchor"],
        2
    );

    let after_reject = run_agent(
        worker,
        run_payload(session, "omega-tick after reject", work, false),
    )
    .await?;
    assert_eq!(
        reminder_messages(after_reject["events"].as_array().unwrap()).len(),
        1,
        "reminder threshold still pending after rejected step"
    );

    // Aborted signal at threshold counter=2: skipped via signal.aborted and counter not reset.
    let warm = run_agent(worker, run_payload(session, "omega-tick warm", work, false)).await?;
    assert!(reminder_messages(warm["events"].as_array().unwrap()).is_empty());
    todo_probe(worker, json!({ "op": "setPreStepGate", "mode": "abort" })).await?;
    let aborted = run_agent(
        worker,
        run_payload(session, "omega-tick aborted", work, false),
    )
    .await?;
    let aborted_events = aborted["events"].as_array().unwrap();
    assert_eq!(turn_end_reason(aborted_events), "aborted");
    assert!(reminder_messages(aborted_events).is_empty());
    todo_probe(worker, json!({ "op": "setPreStepGate", "mode": "off" })).await?;
    let after_abort = run_agent(
        worker,
        run_payload(session, "omega-tick after abort", work, false),
    )
    .await?;
    assert_eq!(
        reminder_messages(after_abort["events"].as_array().unwrap()).len(),
        1,
        "reminder threshold still pending after aborted step"
    );

    // Truncation with custom maxReminderChars = 900 around first unfinished anchor.
    let long_turn = run_agent(
        worker,
        run_payload(session, "beta-long-todos now", work, false),
    )
    .await?;
    assert!(reminder_messages(long_turn["events"].as_array().unwrap()).len() <= 1);
    let mut truncated_text: Option<String> = None;
    for tick in 0..3 {
        let tick_run = run_agent(
            worker,
            run_payload(session, &format!("omega-tick truncate-{tick}"), work, false),
        )
        .await?;
        let reminders = reminder_messages(tick_run["events"].as_array().unwrap());
        if let Some(reminder) = reminders.first() {
            assert_eq!(reminders.len(), 1);
            truncated_text = Some(
                reminder["data"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            break;
        }
    }
    let truncated = truncated_text.expect("long todo list must trigger reminder within interval");
    assert!(
        truncated.chars().count() <= 900,
        "truncated reminder exceeds 900 chars: {}",
        truncated.chars().count()
    );
    assert!(truncated.starts_with("<system-reminder>\n"));
    assert!(truncated.ends_with("\n</system-reminder>"));
    assert!(
        truncated.contains(REMINDER_NOTICE),
        "truncation notice missing: {truncated}"
    );
    assert!(
        truncated.contains("2. [in_progress]"),
        "first unfinished anchor missing: {truncated}"
    );
    assert!(
        !truncated.contains("3. [pending]"),
        "omitted following item leaked: {truncated}"
    );
    assert!(
        !truncated.contains("4. [pending]"),
        "omitted tail item leaked: {truncated}"
    );

    // All completed -> unfinishedTodos null -> subsequent steps never remind.
    let completed_run = run_agent(
        worker,
        run_payload(session, "gamma-complete-todos now", work, false),
    )
    .await?;
    let completed_events = completed_run["events"].as_array().unwrap();
    assert_eq!(events_of_kind(completed_events, "todo/write").len(), 1);
    let described = describe_agents(worker).await?;
    let state = find_session(&described, session);
    assert_eq!(state["todoProjection"], completed_short);
    assert_eq!(
        state["todoReminderProjection"]["unfinishedTodos"],
        Value::Null
    );
    for tick in 0..3 {
        let tick_run = run_agent(
            worker,
            run_payload(
                session,
                &format!("omega-tick after-complete-{tick}"),
                work,
                false,
            ),
        )
        .await?;
        assert!(reminder_messages(tick_run["events"].as_array().unwrap()).is_empty());
    }

    // Empty list [] clears prior unfinished list and reminder schedule.
    run_agent(
        worker,
        run_payload(session, "alpha-write-todos before clear", work, false),
    )
    .await?;
    let cleared = run_agent(
        worker,
        run_payload(session, "delta-clear-todos now", work, false),
    )
    .await?;
    assert_eq!(
        events_of_kind(cleared["events"].as_array().unwrap(), "todo/write").len(),
        1
    );
    let described = describe_agents(worker).await?;
    let state = find_session(&described, session);
    assert_eq!(
        state["todoProjection"],
        json!([]),
        "empty list replaces prior list with []"
    );
    assert_eq!(
        state["todoReminderProjection"]["unfinishedTodos"],
        Value::Null
    );
    for tick in 0..2 {
        let tick_run = run_agent(
            worker,
            run_payload(
                session,
                &format!("omega-tick after-clear-{tick}"),
                work,
                false,
            ),
        )
        .await?;
        assert!(reminder_messages(tick_run["events"].as_array().unwrap()).is_empty());
    }

    // tools.get('todo_write', agent) visibility skip: chat preset filters todo_write out.
    let chat_session = format!("{session}-chat");
    let chat_init = run_agent(
        worker,
        run_preset_payload(&chat_session, "omega-tick chat init", work, "chat"),
    )
    .await?;
    assert!(reminder_messages(chat_init["events"].as_array().unwrap()).is_empty());
    todo_probe(
        worker,
        json!({
            "op": "seedTodoWrite",
            "sessionId": chat_session,
            "todos": [{ "content": "chat open item", "status": "pending" }],
        }),
    )
    .await?;
    for tick in 0..4 {
        let chat_run = run_agent(
            worker,
            run_preset_payload(
                &chat_session,
                &format!("omega-tick chat-{tick}"),
                work,
                "chat",
            ),
        )
        .await?;
        assert!(
            reminder_messages(chat_run["events"].as_array().unwrap()).is_empty(),
            "chat preset without todo_write must not receive reminder at tick {tick}"
        );
    }
    let described = describe_agents(worker).await?;
    let chat_state = find_session(&described, &chat_session);
    assert_eq!(chat_state["todoWriteVisible"], false);
    assert_eq!(
        chat_state["todoReminderProjection"],
        json!({
            "unfinishedTodos": [{ "content": "chat open item", "status": "pending" }],
            "assistantMessagesSinceAnchor": 4,
        }),
        "visibility skip must neither inject nor reset schedule counter"
    );
    Ok(json!({
        "main": session_projection_changes(&described, session),
        "chat": session_projection_changes(&described, &chat_session),
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_todo_reminder_native_and_split_restart_and_unmount() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;

    let reminder_config_yaml = "        allowParallelInProgress: true\n        reminder:\n          enabled: true\n          intervalSteps: 2\n          maxReminderChars: 900\n";

    // Native root tool-todo with reminder enabled in B.
    let native_home = temp.path().join("native-remind-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-remind-requests.jsonl");
    let native_overlay = generate_web_overlay_with_config(
        temp.path(),
        &dsh_root,
        true,
        false,
        "todo-remind-native.patch.yml",
        reminder_config_yaml,
        true,
        true,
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
        .insert("AIOS_DSH_MOCK_TODO_RULES".into(), reminder_rules());
    let native_root = temp.path().join("native-remind-interop");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let native_projection_changes = run_reminder_scenario(
        &native_worker,
        &native_requests,
        &work,
        "native-remind-main",
    )
    .await?;
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    native_guard.0.clear();

    // Split: A mounts original tool-todo with reminder enabled and small interval.
    let split_home = temp.path().join("split-remind-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-remind-requests.jsonl");
    let split_overlay = generate_web_overlay_with_config(
        temp.path(),
        &dsh_root,
        false,
        false,
        "todo-remind-split.patch.yml",
        reminder_config_yaml,
        true,
        true,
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
        .insert("AIOS_DSH_MOCK_TODO_RULES".into(), reminder_rules());
    let split_root = temp.path().join("split-remind-interop");
    let host = DshHost::start_component_configured(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolTodo,
        json!({
            "allowParallelInProgress": true,
            "reminder": {
                "enabled": true,
                "intervalSteps": 2,
                "maxReminderChars": 900,
            },
        }),
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, provider_snapshot.pid]);
    assert_todo_split_mount(&host.describe_plugin().await?);

    let split_projection_changes = run_reminder_scenario(
        &host.provider_handle().await,
        &split_requests,
        &work,
        "split-remind-main",
    )
    .await?;
    assert_eq!(
        split_projection_changes, native_projection_changes,
        "split projection change-feed must match native (no spurious changes on unrelated events)"
    );

    let b_before_stop = host.describe_provider().await?;
    assert!(
        b_before_stop["nativeRegistrations"].as_u64().unwrap_or(0) >= 4,
        "B must track mirrored tool, two projections and preStep listener: {b_before_stop}"
    );
    let a_before_stop = host.describe_plugin().await?;
    let caller_before = a_before_stop["mirror"]["callerRegistrations"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        caller_before >= 4,
        "A caller registrations: {a_before_stop}"
    );

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    assert_ne!(restarted.pid, provider_snapshot.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_todo_split_mount(&wait_fiber_state(&host, 2).await?);

    let b_after_restart = host.describe_provider().await?;
    assert_eq!(
        b_after_restart["nativeRegistrations"], b_before_stop["nativeRegistrations"],
        "restart must not duplicate mirrored registrations: {b_after_restart}"
    );
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        a_before_stop["mirror"]["callerRegistrations"]
    );

    // Real multi-turn reminders after restart produce exactly one reminder per threshold turn.
    let post_session = "split-remind-after-restart";
    let post_write = run_agent(
        &host.provider_handle().await,
        run_payload(
            post_session,
            "alpha-write-todos after restart",
            &work,
            false,
        ),
    )
    .await?;
    assert!(reminder_messages(post_write["events"].as_array().unwrap()).is_empty());
    let post_tick1 = run_agent(
        &host.provider_handle().await,
        run_payload(post_session, "omega-tick one after restart", &work, false),
    )
    .await?;
    assert!(reminder_messages(post_tick1["events"].as_array().unwrap()).is_empty());
    let post_tick2 = run_agent(
        &host.provider_handle().await,
        run_payload(post_session, "omega-tick two after restart", &work, false),
    )
    .await?;
    assert_eq!(
        reminder_messages(post_tick2["events"].as_array().unwrap()).len(),
        1,
        "restarted B must have one reminder listener and one todoReminder projection"
    );

    let described_before = describe_agents(&host.provider_handle().await).await?;
    let before_todo_refs = find_session(&described_before, post_session)["todoProjectionRefs"]
        .as_u64()
        .unwrap_or(0);
    let before_reminder_refs = find_session(&described_before, post_session)["todoReminderRefs"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(
        before_todo_refs, 1,
        "overlay-disabled ptc/cordis presets must leave only A's todos projection ref"
    );
    assert!(
        before_reminder_refs >= 1,
        "A's todoReminder projection must be live"
    );

    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        0
    );
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
    let described_after = describe_agents(&host.provider_handle().await).await?;
    let after_todo_refs = find_session(&described_after, post_session)["todoProjectionRefs"]
        .as_u64()
        .unwrap_or(0);
    let after_reminder_refs = find_session(&described_after, post_session)["todoReminderRefs"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(
        after_todo_refs + 1,
        before_todo_refs,
        "todos projection ref not released once"
    );
    assert_eq!(
        after_reminder_refs + 1,
        before_reminder_refs,
        "todoReminder projection ref not released exactly once: before={before_reminder_refs} after={after_reminder_refs}"
    );
    host.drain_mirror_releases().await?;
    assert_eq!(
        host.describe_plugin().await?["mirror"]["references"]["failedContinuationReleases"],
        0
    );
    assert_eq!(
        host.describe_provider().await?["references"]["failedContinuationReleases"],
        0
    );
    let a_unmount_refs = host.describe_plugin().await?["mirror"]["references"].clone();
    let b_unmount_desc = host.describe_provider().await?;
    assert_eq!(
        b_unmount_desc["retiredProjectionReady"], 0,
        "final projection disposal must clear retired ready handles through the Rust bridge: {b_unmount_desc}"
    );
    let b_unmount_refs = b_unmount_desc["references"].clone();
    assert_eq!(
        a_unmount_refs["localReferences"], 0,
        "A registration callback/ready-handle references must return to zero: {a_unmount_refs}"
    );
    assert_eq!(
        b_unmount_refs["remoteReferences"], 0,
        "B consumer callback references must return to zero: {b_unmount_refs}"
    );
    for (side, references) in [("A", &a_unmount_refs), ("B", &b_unmount_refs)] {
        for field in [
            "localSignals",
            "remoteSignals",
            "pendingContinuationReleases",
            "failedContinuationReleases",
        ] {
            assert_eq!(
                references[field], 0,
                "{side} {field} must return to zero after unmount: {references}"
            );
        }
    }
    // PR02's canonical Agent handle for ToolExecution snapshots is retained
    // for the Agent lifetime by design: A holds the current epoch's handle and
    // the stale pre-restart handle still in its remote cache; B holds only the
    // current epoch handle.
    assert!(
        a_unmount_refs["remoteReferences"].as_u64().unwrap_or(0) <= 2,
        "A may retain only canonical ToolExecution Agent handles: {a_unmount_refs}"
    );
    assert!(
        b_unmount_refs["localReferences"].as_u64().unwrap_or(0) <= 1,
        "B may retain only the current canonical ToolExecution Agent handle: {b_unmount_refs}"
    );

    // After unmount, new turns no longer see A's todo_write or receive reminders.
    let after_unmount_session = "split-remind-after-unmount";
    let after_unmount = run_agent(
        &host.provider_handle().await,
        run_payload(
            after_unmount_session,
            "alpha-write-todos after unmount",
            &work,
            false,
        ),
    )
    .await?;
    assert_eq!(
        count_tool(
            after_unmount["visibleTools"].as_array().unwrap(),
            "todo_write"
        ),
        0,
        "unmounted todo_write must be withdrawn from B's visible tools"
    );
    assert!(reminder_messages(after_unmount["events"].as_array().unwrap()).is_empty());

    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    guard.0.clear();
    Ok(())
}
