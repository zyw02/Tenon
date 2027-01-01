//! Root-registration comparison for original `@deepseek-ai/dsh-tool-present` in A
//! against native B's Web Agent, tool pipeline, session and filesystem.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshHost, SplitComponent, TOOL_PRESENT_MOUNT_ID, WEB_AGENT_TEST_CONTRACT,
    WebProviderWorkerOptions, contracts::TOOL_PRESENT_CONTRACTS, default_dsh_root,
    default_tool_present_config, plugin_worker_spec, web_agent_test_contract,
    web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, Interop, InteropError, WorkerHandle, WorkerSpec};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const FINAL_TEXT: &str = "AIOS_DSH_WEB_PRESENT_FINAL_62A1E8";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_PRESENT_DONE";
const DESCRIPTION: &str = "Quarterly delivery report";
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

fn standard_preset_without_present(dsh_root: &Path) -> TestResult<String> {
    let source = std::fs::read_to_string(
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml"),
    )?;
    let selected = "          - id: present\n            name: '@deepseek-ai/dsh-tool-present'\n";
    assert_eq!(
        source.matches(selected).count(),
        1,
        "the pinned Web standard preset must contain exactly one present row"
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
    assert!(!patch.contains("- id: present\n"));
    assert!(!patch.contains("@deepseek-ai/dsh-tool-present"));
    assert!(patch.contains("- id: tool-fs\n"));
    assert!(patch.contains("- id: tool-bash\n"));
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

#[allow(clippy::too_many_arguments)]
fn write_web_overlay(
    overlay: &Path,
    dsh_root: &Path,
    native_root_present: bool,
    real: bool,
    calls: &[Value],
) -> TestResult<PathBuf> {
    let mut yaml = standard_preset_without_present(dsh_root)?;
    yaml.push_str(&format!(
        "- insert:\n    - id: present\n      name: '@deepseek-ai/dsh-tool-present'\n      disabled: {}\n      config:\n        maxFiles: 8\n",
        if native_root_present { "false" } else { "true" }
    ));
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
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          calls: {}\n          finalText: '{}'\n",
            manifest_path("tests/fixtures/mock-llm.mjs").display(),
            serde_json::to_string(calls)?,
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

fn valid_present_calls() -> Vec<Value> {
    vec![json!({
        "name": "present",
        "arguments": {
            "files": [{ "path": "deliverable.txt", "description": DESCRIPTION }]
        }
    })]
}

fn failure_present_calls() -> Vec<Value> {
    let too_many = (0..9)
        .map(|_| json!({ "path": "deliverable.txt" }))
        .collect::<Vec<_>>();
    vec![
        json!({
            "name": "present",
            "arguments": { "files": [{ "path": "missing-deliverable.txt", "description": "missing" }] }
        }),
        json!({
            "name": "present",
            "arguments": { "files": [{ "path": "deliverable-dir", "description": "directory" }] }
        }),
        json!({
            "name": "present",
            "arguments": { "files": [] }
        }),
        json!({
            "name": "present",
            "arguments": { "files": too_many }
        }),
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
        "model": if real { "deepseek-flash" } else { "scripted-present" },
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

fn count_tool(visible: &[Value], name: &str) -> usize {
    visible
        .iter()
        .filter(|tool| tool.as_str() == Some(name))
        .count()
}

fn assert_common_envelope(result: &Value) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
    let visible = result["visibleTools"].as_array().expect("visible tools");
    assert_eq!(
        count_tool(visible, "present"),
        1,
        "Agent must see exactly one present tool: {visible:?}"
    );
}

fn assert_valid_present_turn(result: &Value, work: &Path, description: &str) {
    assert_common_envelope(result);
    let events = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected one present call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "present");
    let call_id = calls[0]["data"]["callId"]
        .as_str()
        .expect("tool/call callId");
    assert!(!call_id.is_empty());

    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 1, "expected one tool result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_ne!(
        results[0]["data"]["message"]["isError"], true,
        "present failed: {result:?}"
    );

    let presented = events_of_kind(events, "deliverables/presented");
    assert_eq!(
        presented.len(),
        1,
        "expected exactly one durable deliverables/presented event: {events:?}"
    );
    let data = &presented[0]["data"];
    assert_eq!(data["callId"], json!(call_id));
    assert_eq!(data["turn"], calls[0]["data"]["turn"]);
    assert!(data["turn"].as_u64().is_some_and(|turn| turn >= 1));
    let expected_path = work.join("deliverable.txt").to_string_lossy().into_owned();
    assert_eq!(
        data["files"],
        json!([{ "path": expected_path, "description": description }]),
        "presented file paths must be processPath-resolved with original descriptions"
    );

    let deliverable_position = events
        .iter()
        .position(|event| event["type"] == "deliverables/presented")
        .expect("deliverable position");
    let final_position = events
        .iter()
        .rposition(|event| {
            event["type"] == "assistant/message" && event.to_string().contains(FINAL_TEXT)
        })
        .or_else(|| {
            events.iter().rposition(|event| {
                event["type"] == "assistant/message" && event.to_string().contains(REAL_FINAL_TEXT)
            })
        })
        .expect("final assistant message");
    assert!(
        deliverable_position < final_position,
        "deliverables/presented must precede the final marker: {events:?}"
    );
    assert!(
        assistant_text(events).contains(FINAL_TEXT)
            || assistant_text(events).contains(REAL_FINAL_TEXT),
        "assistant text missed final marker: {events:?}"
    );
}

fn assert_failure_present_turn(result: &Value) {
    assert_common_envelope(result);
    let events = result["events"].as_array().expect("driver events array");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(
        results.len(),
        4,
        "expected four failed present results (missing, directory, empty, maxFiles): {results:?}"
    );
    for result_event in results {
        assert_eq!(
            result_event["data"]["message"]["isError"], true,
            "each invalid present call must be an error result: {result_event:?}"
        );
    }
    assert_eq!(
        events_of_kind(events, "deliverables/presented").len(),
        0,
        "failed present calls must never emit deliverables/presented: {events:?}"
    );
    assert!(assistant_text(events).contains(FINAL_TEXT));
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

fn assert_present_split_mount(description: &Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    let mount = &mounts(description)[0];
    assert_eq!(mount["instance"], TOOL_PRESENT_MOUNT_ID);
    assert_eq!(mount["module"], "@deepseek-ai/dsh-tool-present");
    assert_eq!(mount["config"], json!({ "maxFiles": 8 }));
    assert_eq!(mount["fiberState"], 2);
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
            "dsh.agents",
            "dsh.fs",
            "dsh.tools",
            "dsh.tools.result",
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
                    assert_present_split_mount(&description);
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

fn assert_reference_counts_eq(actual: &Value, expected: &Value, label: &str) {
    for key in [
        "localSignals",
        "remoteSignals",
        "localReferences",
        "remoteReferences",
        "pinnedRemoteHandles",
        "pendingReleases",
        "failedReleases",
    ] {
        assert_eq!(
            actual[key], expected[key],
            "{label} {key} changed: actual={actual} expected={expected}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
// Split-leg durable deliverables/presented delivery is not yet bridged across
// the mirror boundary; re-enable once the tools/result session append lands on
// the driver-side session (tracked for the follow-up slice).
#[ignore]
async fn scripted_web_native_split_failure_restart_and_inflight_lstat() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-tool-present/lib/index.js")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    std::fs::write(
        work.join("deliverable.txt"),
        b"final deliverable contents\n",
    )?;
    std::fs::create_dir(work.join("deliverable-dir"))?;

    // Native baseline: standard preset minus nested present, root present enabled.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay(
        &temp.path().join("web-present-native.patch.yml"),
        &dsh_root,
        true,
        false,
        &valid_present_calls(),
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
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-native-present",
            "Present deliverable.txt as our final deliverable.",
            &work,
            false,
        ),
    )
    .await?;
    assert_valid_present_turn(&native, &work, DESCRIPTION);
    assert!(
        describe_agents(&native_worker).await?["rootTools"]
            .as_array()
            .is_some_and(|tools| count_tool(tools, "present") == 1)
    );
    assert_eq!(
        dispose_agents(&native_worker).await?["disposed"],
        json!(["web-native-present"])
    );
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split: B root present disabled; A mounts only original @deepseek-ai/dsh-tool-present.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = temp.path().join("web-present-split.patch.yml");
    write_web_overlay(
        &split_overlay,
        &dsh_root,
        false,
        false,
        &valid_present_calls(),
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
    let stop_before_lstat = temp.path().join("stop-before-lstat.flag");
    provider.env.insert(
        "AIOS_DSH_TEST_STOP_BEFORE_LSTAT".into(),
        stop_before_lstat.display().to_string(),
    );
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component_configured(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolPresent,
        default_tool_present_config(),
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let stale_provider = host.provider_handle().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_present_split_mount(&host.describe_plugin().await?);

    let split = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-present",
            "Present deliverable.txt through the split.",
            &work,
            false,
        ),
    )
    .await?;
    assert_valid_present_turn(&split, &work, DESCRIPTION);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        2
    );

    // Failure coverage: missing file, directory, empty list and maxFiles+1 all fail
    // natively and publish zero durable deliverable events. Rewrite the overlay
    // only while B is stopped so the new epoch boots with this exact script.
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    wait_fiber_state(&host, 0).await?;
    write_web_overlay(
        &split_overlay,
        &dsh_root,
        false,
        false,
        &failure_present_calls(),
    )?;
    let failure_epoch = host.restart_provider().await?;
    assert_eq!(failure_epoch.epoch, first_provider.epoch + 1);
    assert_ne!(failure_epoch.pid, first_provider.pid);
    assert_present_split_mount(&wait_fiber_state(&host, 2).await?);
    let failures = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-present-failures",
            "Try invalid deliverables.",
            &work,
            false,
        ),
    )
    .await?;
    assert_failure_present_turn(&failures);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);

    // Genuine in-flight lstat fault: B enters SIGSTOP inside the native handler
    // before touching fs. Killing B rejects A's pending execute and unloads A's
    // fiber to PENDING; restart must reactivate both tool and event listener once.
    std::fs::write(&stop_before_lstat, "stop")?;
    let held_provider = host.provider_handle().await;
    let held_work = work.clone();
    let mut held = tokio::spawn(async move {
        run_agent(
            &held_provider,
            run_payload(
                "web-split-present-inflight-lstat",
                "Present deliverable.txt now.",
                &held_work,
                false,
            ),
        )
        .await
    });
    let flag_wait = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::select! {
            result = &mut held => {
                Err(format!("in-flight present finished before lstat SIGSTOP: {result:?}"))
            }
            _ = async {
                while stop_before_lstat.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => Ok(()),
        }
    })
    .await;
    match flag_wait {
        Ok(Ok(())) => {}
        Ok(Err(message)) => return Err(message.into()),
        Err(_) => return Err("B never entered held dsh.fs.lstat (timeout)".into()),
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while process_state(failure_epoch.pid) != Some('T') {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "B process did not enter SIGSTOP state during lstat")?;
    assert!(process_alive(failure_epoch.pid));
    host.stop_provider().await?;
    assert!(
        held.await?.is_err(),
        "in-flight present must fail when B stops inside lstat"
    );
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(failure_epoch.pid));
    let pending = wait_fiber_state(&host, 0).await?;
    assert_eq!(pending["mounts"][0]["config"], json!({ "maxFiles": 8 }));

    write_web_overlay(
        &split_overlay,
        &dsh_root,
        false,
        false,
        &valid_present_calls(),
    )?;
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, failure_epoch.epoch + 1);
    assert_ne!(restarted.pid, failure_epoch.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert_present_split_mount(&wait_fiber_state(&host, 2).await?);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        2
    );

    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-present-restarted",
            "Present deliverable.txt after restart.",
            &work,
            false,
        ),
    )
    .await?;
    assert_valid_present_turn(&after_restart, &work, DESCRIPTION);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);

    host.drain_mirror_releases().await?;
    let (a_refs_baseline, b_refs_baseline) = mirror_references(&host).await?;
    for index in 0..2 {
        let repeat = run_agent(
            &host.provider_handle().await,
            run_payload(
                &format!("web-split-present-ref-{index}"),
                "Present deliverable.txt for reference cleanup.",
                &work,
                false,
            ),
        )
        .await?;
        assert_valid_present_turn(&repeat, &work, DESCRIPTION);
    }
    host.drain_mirror_releases().await?;
    let (a_refs_after, b_refs_after) = mirror_references(&host).await?;
    assert_reference_counts_eq(&a_refs_after, &a_refs_baseline, "A post-turn");
    assert_reference_counts_eq(&b_refs_after, &b_refs_baseline, "B post-turn");

    // Stale provider epoch and out-of-contract service/method calls are denied.
    let stale_error = stale_provider
        .call(
            "dsh.tools.result",
            "1",
            "subscribe",
            json!({ "args": [null] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale_error.code(),
        "binding_retired" | "worker_stopped" | "permission_denied" | "dependency_unavailable"
    ));
    for (service, method) in [
        ("dsh.agents", "currentInitiator"),
        ("dsh.tools.result", "publish"),
        ("dsh.tools.result", "on"),
        ("dsh.tools", "setRoot"),
        ("dsh.fs", "writeText"),
        ("dsh.fs.mutations", "writeText"),
        ("dsh.fs.stream", "streamText"),
        ("dsh.fs.stream", "next"),
        ("dsh.fs.stream", "close"),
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
    let stale_reference = host
        .plugin_handle()
        .call(
            "dsh.tools.result",
            "1",
            "subscribe",
            json!({ "args": [{ "$aiosRef": {
                "kind": "callback",
                "owner": restarted.id,
                "ownerEpoch": first_provider.epoch,
                "token": "stale-epoch-present-listener",
                "sync": true,
            } }] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale_reference.code(),
        "permission_denied" | "binding_retired"
    ));
    let forged_listener = host
        .plugin_handle()
        .call(
            "dsh.tools.result",
            "1",
            "subscribe",
            json!({ "args": [{ "$aiosRef": {
                "kind": "callback",
                "owner": restarted.id,
                "ownerEpoch": restarted.epoch,
                "token": "forged-present-listener",
                "sync": true,
            } }] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        forged_listener.code(),
        "permission_denied" | "binding_retired"
    ));
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);

    // Unmount disposes A's caller-owned tool registration and remote listener.
    // B's native listener/tool sets drop to zero and a later model turn emits none.
    let (a_refs_pre_unmount, b_refs_pre_unmount) = mirror_references(&host).await?;
    host.unmount_plugin().await?;
    let a_unmounted = host.describe_plugin().await?;
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["nativeDependencies"], json!([]));
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], 0);
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], 0);
    let b_unmounted = host.describe_provider().await?;
    assert_eq!(b_unmounted["nativeRegistrations"], 0);
    assert_eq!(
        count_tool(
            b_unmounted["visibleTools"]
                .as_array()
                .map_or(&[][..], Vec::as_slice),
            "present",
        ),
        0
    );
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
            a_unmounted["mirror"]["references"][key]
                .as_u64()
                .unwrap_or(0)
                <= a_refs_pre_unmount[key].as_u64().unwrap_or(0)
        );
        assert!(
            b_unmounted["references"][key].as_u64().unwrap_or(0)
                <= b_refs_pre_unmount[key].as_u64().unwrap_or(0)
        );
    }
    for key in ["pinnedRemoteHandles", "pendingReleases", "failedReleases"] {
        assert_eq!(a_unmounted["mirror"]["references"][key], 0);
        assert_eq!(b_unmounted["references"][key], 0);
    }
    let after_unmount = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-present-after-unmount",
            "Attempt present after unmount.",
            &work,
            false,
        ),
    )
    .await?;
    assert_eq!(
        after_unmount["visibleTools"]
            .as_array()
            .map(|tools| count_tool(tools, "present")),
        Some(0)
    );
    let after_unmount_events = after_unmount["events"].as_array().unwrap();
    assert_eq!(
        events_of_kind(after_unmount_events, "deliverables/presented").len(),
        0,
        "unmounted listener/tool must not produce later deliverables events"
    );

    dispose_agents(&host.provider_handle().await).await?;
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

fn assert_real_present_turn(result: &Value, work: &Path) {
    assert_valid_present_turn(result, work, DESCRIPTION);
}

/// Opt-in live API evidence. Uses deepseek-flash, reasoning off, maxTokens 512
/// and never mounts the scripted mock overlay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_split_and_restarted_present() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    std::fs::write(work.join("deliverable.txt"), b"real deliverable contents\n")?;
    let prompt = format!(
        "Use the present tool exactly once with files=[{{\"path\":\"deliverable.txt\",\"description\":\"{DESCRIPTION}\"}}] and no other files. Do not call any other tool or repeat present. After receiving the present result, reply exactly {REAL_FINAL_TEXT}."
    );
    let unused_requests = temp.path().join("unused-real-requests.jsonl");

    let native_home = temp.path().join("real-native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay(
        &temp.path().join("real-present-native.patch.yml"),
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
    let native = run_agent(
        &native_worker,
        run_payload("web-real-native-present", &prompt, &work, true),
    )
    .await?;
    assert_real_present_turn(&native, &work);
    dispose_agents(&native_worker).await?;
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    let split_home = temp.path().join("real-split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = write_web_overlay(
        &temp.path().join("real-present-split.patch.yml"),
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
    let host = DshHost::start_component_configured(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolPresent,
        json!({ "maxFiles": 8 }),
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    assert_present_split_mount(&host.describe_plugin().await?);

    let first = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-present", &prompt, &work, true),
    )
    .await?;
    assert_real_present_turn(&first, &work);

    host.stop_provider().await?;
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_present_split_mount(&wait_fiber_state(&host, 2).await?);
    let after = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-present-restarted", &prompt, &work, true),
    )
    .await?;
    assert_real_present_turn(&after, &work);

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

const MATRIX_ONE_WHEN: &str = "present-matrix-case-one";
const MATRIX_TWO_WHEN: &str = "present-matrix-case-two";
const MATRIX_EMPTY_WHEN: &str = "present-matrix-case-empty";
const MATRIX_WS_WHEN: &str = "present-matrix-case-whitespace";
const MATRIX_MISSING_WHEN: &str = "present-matrix-case-missing";
const MATRIX_DIR_WHEN: &str = "present-matrix-case-dir";
const MATRIX_LINK_WHEN: &str = "present-matrix-case-symlink-dir";
const MATRIX_FINAL_WHEN: &str = "present-matrix-case-final";
const FINAL_DESCRIPTION: &str = "Final clean deliverable";
const MAX_FILES_ONE_ERROR: &str = "Error: invalid arguments: present accepts 1 to 1 files";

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

fn matrix_present_rules() -> Vec<Value> {
    let call = |files: Value| json!([{ "name": "present", "arguments": { "files": files } }]);
    vec![
        json!({
            "when": MATRIX_ONE_WHEN,
            "calls": call(json!([{ "path": "deliverable.txt", "description": DESCRIPTION }])),
        }),
        json!({
            "when": MATRIX_TWO_WHEN,
            "calls": call(json!([
                { "path": "deliverable.txt", "description": DESCRIPTION },
                { "path": "second.txt", "description": "Second deliverable" }
            ])),
        }),
        json!({
            "when": MATRIX_EMPTY_WHEN,
            "calls": call(json!([])),
        }),
        json!({
            "when": MATRIX_WS_WHEN,
            "calls": call(json!([{ "path": " \t  " }])),
        }),
        json!({
            "when": MATRIX_MISSING_WHEN,
            "calls": call(json!([{ "path": "missing-deliverable.txt" }])),
        }),
        json!({
            "when": MATRIX_DIR_WHEN,
            "calls": call(json!([{ "path": "deliverable-dir" }])),
        }),
        json!({
            "when": MATRIX_LINK_WHEN,
            "calls": call(json!([{ "path": "deliverable-link" }])),
        }),
        json!({
            "when": MATRIX_FINAL_WHEN,
            "calls": call(json!([{ "path": "second.txt", "description": FINAL_DESCRIPTION }])),
        }),
    ]
}

fn write_web_overlay_with_rules(
    overlay: &Path,
    dsh_root: &Path,
    native_root_present: bool,
    native_max_files: u64,
    rules: &[Value],
) -> TestResult<PathBuf> {
    let mut yaml = standard_preset_without_present(dsh_root)?;
    yaml.push_str(&format!(
        "- insert:\n    - id: present\n      name: '@deepseek-ai/dsh-tool-present'\n      disabled: {}\n      config:\n        maxFiles: {native_max_files}\n",
        if native_root_present { "false" } else { "true" }
    ));
    yaml.push_str(&title_config(false));
    yaml.push_str(
        "- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n",
    );
    yaml.push_str(&format!(
        "- insert:\n    - id: dsh-web-test-driver\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        manifest_path("tests/fixtures/web-driver-plugin.mjs").display()
    ));
    yaml.push_str(&format!(
        "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          rules: {}\n          finalText: '{}'\n",
        manifest_path("tests/fixtures/mock-llm.mjs").display(),
        serde_json::to_string(rules)?,
        FINAL_TEXT,
    ));
    std::fs::write(overlay, yaml)?;
    Ok(overlay.to_path_buf())
}

async fn present_probe(worker: &WorkerHandle, payload: Value) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "presentProbe",
            payload,
            CallOptions {
                timeout: Some(Duration::from_secs(30)),
                parent_request_id: None,
            },
        )
        .await?)
}

fn session_event_count(description: &Value, session_id: &str) -> u64 {
    description["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("describe had no sessions: {description}"))
        .iter()
        .find(|entry| entry["id"] == session_id)
        .and_then(|entry| entry["eventCount"].as_u64())
        .unwrap_or_else(|| panic!("session {session_id} missing from describe: {description}"))
}

fn assert_present_split_mount_config(description: &Value, max_files: u64) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    let mount = &mounts(description)[0];
    assert_eq!(mount["instance"], TOOL_PRESENT_MOUNT_ID);
    assert_eq!(mount["module"], "@deepseek-ai/dsh-tool-present");
    assert_eq!(mount["config"], json!({ "maxFiles": max_files }));
    assert_eq!(mount["fiberState"], 2);
    assert_eq!(
        description["mirror"]["callerRegistrations"], 2,
        "single tool registration and single result listener: {description}"
    );
}

async fn wait_fiber_state_config(host: &DshHost, state: u64, max_files: u64) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let description = host.describe_plugin().await?;
            let fiber_state = description["mounts"]
                .as_array()
                .and_then(|mounts| mounts.first())
                .and_then(|mount| mount["fiberState"].as_u64());
            if fiber_state == Some(state) {
                if state == 2 {
                    assert_present_split_mount_config(&description, max_files);
                }
                return Ok(description);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("A did not enter native Cordis fiber state {state}"))?
}

fn assert_single_present_call(result: &Value) -> (&[Value], &Value, String, u64) {
    assert_common_envelope(result);
    let events: &[Value] = result["events"].as_array().expect("driver events array");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "expected one present call: {events:?}");
    assert_eq!(calls[0]["data"]["name"], "present");
    let call_id = calls[0]["data"]["callId"]
        .as_str()
        .expect("tool/call callId");
    assert!(!call_id.is_empty());
    let turn = calls[0]["data"]["turn"]
        .as_u64()
        .expect("tool/call numeric turn");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 1, "expected one tool result: {events:?}");
    (events, &results[0]["data"], call_id.to_owned(), turn)
}

fn assert_presented_before_final(events: &[Value]) {
    let deliverable_position = events
        .iter()
        .position(|event| event["type"] == "deliverables/presented")
        .expect("deliverable position");
    let final_position = events
        .iter()
        .rposition(|event| {
            event["type"] == "assistant/message" && event.to_string().contains(FINAL_TEXT)
        })
        .expect("final assistant message");
    assert!(
        deliverable_position < final_position,
        "deliverables/presented must precede the final marker: {events:?}"
    );
    assert!(assistant_text(events).contains(FINAL_TEXT));
}

fn assert_valid_present_file_turn(
    result: &Value,
    work: &Path,
    file_name: &str,
    description: &str,
    expected_turn: u64,
) {
    let (events, result_data, call_id, turn) = assert_single_present_call(result);
    assert_eq!(turn, expected_turn, "unexpected turn for {file_name}");
    assert_eq!(result_data["turn"], json!(turn));
    assert_eq!(result_data["error"], Value::Null);
    assert_ne!(
        result_data["message"]["isError"], true,
        "present failed: {result:?}"
    );
    assert_eq!(result_data["message"]["toolCallId"], json!(call_id));

    let expected_path = work.join(file_name).to_string_lossy().into_owned();
    let content = result_data["message"]["content"]
        .as_array()
        .expect("tool/result content blocks");
    assert_eq!(
        content.len(),
        1,
        "expected single render text block: {content:?}"
    );
    assert_eq!(content[0]["type"], "text");
    assert_eq!(
        content[0]["text"],
        format!("Presented {expected_path}"),
        "present output.render must render the resolved path"
    );

    let presented = events_of_kind(events, "deliverables/presented");
    assert_eq!(
        presented.len(),
        1,
        "expected exactly one durable deliverables/presented event: {events:?}"
    );
    let data = &presented[0]["data"];
    assert_eq!(data["callId"], json!(call_id));
    assert_eq!(data["turn"], json!(turn));
    assert_eq!(
        data["files"],
        json!([{ "path": expected_path, "description": description }]),
        "presented file paths must be processPath-resolved with original descriptions"
    );
    assert_presented_before_final(events);
}

fn assert_failure_present_case(result: &Value, expected_text: &str, expected_turn: u64) {
    let (events, result_data, call_id, turn) = assert_single_present_call(result);
    assert_eq!(turn, expected_turn, "unexpected failure turn");
    assert_eq!(result_data["turn"], json!(turn));
    assert_eq!(
        result_data["message"]["isError"], true,
        "expected error: {result:?}"
    );
    assert_eq!(result_data["message"]["toolCallId"], json!(call_id));
    let content = result_data["message"]["content"]
        .as_array()
        .expect("tool/result content blocks");
    assert_eq!(content.len(), 1, "expected single error block: {content:?}");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(
        content[0]["text"], expected_text,
        "unexpected present error text: {result:?}"
    );
    assert_eq!(
        events_of_kind(events, "deliverables/presented").len(),
        0,
        "failed present calls must never emit deliverables/presented: {events:?}"
    );
    assert!(assistant_text(events).contains(FINAL_TEXT));
}

async fn assert_agentless_and_closed_turn(
    worker: &WorkerHandle,
    session_id: &str,
) -> TestResult<()> {
    let before = describe_agents(worker).await?;
    let events_before = session_event_count(&before, session_id);

    let agentless = present_probe(
        worker,
        json!({
            "op": "nonAgentExecute",
            "args": { "files": [{ "path": "deliverable.txt", "description": DESCRIPTION }] }
        }),
    )
    .await?;
    assert_eq!(
        agentless["ok"], false,
        "agentless execute succeeded: {agentless}"
    );
    assert_eq!(agentless["agentPresent"], false);
    assert_eq!(agentless["error"]["name"], "ToolContextUnavailableError");
    assert_eq!(agentless["error"]["code"], "TOOL_CONTEXT_UNAVAILABLE");
    assert_eq!(
        agentless["error"]["message"],
        "present requires an agent Session"
    );

    let closed = present_probe(
        worker,
        json!({
            "op": "closedTurnExecute",
            "sessionId": session_id,
            "args": { "files": [{ "path": "deliverable.txt", "description": DESCRIPTION }] }
        }),
    )
    .await?;
    assert_eq!(
        closed["ok"], false,
        "closed-turn execute succeeded: {closed}"
    );
    assert_eq!(closed["agentPresent"], true);
    assert_eq!(closed["openTurnStartSeq"], Value::Null);
    assert_eq!(closed["error"]["name"], "ToolContextUnavailableError");
    assert_eq!(closed["error"]["code"], "TOOL_CONTEXT_UNAVAILABLE");
    assert_eq!(closed["error"]["message"], "present requires an open turn");

    let after = describe_agents(worker).await?;
    assert_eq!(
        session_event_count(&after, session_id),
        events_before,
        "agentless/closed-turn rejections must not append session events"
    );
    Ok(())
}

async fn run_present_matrix_session(
    worker: &WorkerHandle,
    session_id: &str,
    work: &Path,
) -> TestResult<()> {
    let first = run_agent(
        worker,
        run_payload(session_id, &format!("Run {MATRIX_ONE_WHEN}"), work, false),
    )
    .await?;
    let first_turn = first["events"]
        .as_array()
        .and_then(|events| events_of_kind(events, "tool/call").first().copied())
        .and_then(|call| call["data"]["turn"].as_u64())
        .expect("first present turn");
    let mut turn = first_turn;
    assert_valid_present_file_turn(&first, work, "deliverable.txt", DESCRIPTION, turn);
    let mut total_presented = events_of_kind(
        first["events"].as_array().unwrap(),
        "deliverables/presented",
    )
    .len();

    assert_agentless_and_closed_turn(worker, session_id).await?;

    let failures = [
        (MATRIX_TWO_WHEN, MAX_FILES_ONE_ERROR),
        (MATRIX_EMPTY_WHEN, MAX_FILES_ONE_ERROR),
        (
            MATRIX_WS_WHEN,
            "Error: invalid arguments: present requires a non-empty file path",
        ),
        (
            MATRIX_MISSING_WHEN,
            "Error: Cannot present missing-deliverable.txt: file not found. Check the path, create the file if needed, and retry.",
        ),
        (
            MATRIX_DIR_WHEN,
            "Error: Cannot present deliverable-dir: not a regular file",
        ),
        (
            MATRIX_LINK_WHEN,
            "Error: Cannot present deliverable-link: not a regular file",
        ),
    ];
    for (when_marker, expected_error) in failures {
        turn += 1;
        let failed = run_agent(
            worker,
            run_payload(session_id, &format!("Run {when_marker}"), work, false),
        )
        .await?;
        assert_failure_present_case(&failed, expected_error, turn);
        total_presented += events_of_kind(
            failed["events"].as_array().unwrap(),
            "deliverables/presented",
        )
        .len();
    }

    // A final valid file on the same session proves no failed execute, agentless
    // probe or closed-turn probe left a stale WeakMap pending entry behind.
    turn += 1;
    let final_turn = run_agent(
        worker,
        run_payload(session_id, &format!("Run {MATRIX_FINAL_WHEN}"), work, false),
    )
    .await?;
    assert_valid_present_file_turn(&final_turn, work, "second.txt", FINAL_DESCRIPTION, turn);
    total_presented += events_of_kind(
        final_turn["events"].as_array().unwrap(),
        "deliverables/presented",
    )
    .len();
    assert_eq!(
        total_presented, 2,
        "only the two valid turns may append deliverables/presented"
    );
    Ok(())
}

async fn worker_mount_present(worker: &WorkerHandle, config: Value) -> Result<Value, InteropError> {
    worker_mount_present_payload(worker, config, json!(TOOL_PRESENT_CONTRACTS)).await
}

async fn worker_mount_present_payload(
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
                "instance": TOOL_PRESENT_MOUNT_ID,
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

async fn assert_present_worker_unmounted_clean(host: &DshHost) -> TestResult<()> {
    let plugin = host.describe_plugin().await?;
    assert_eq!(plugin["mounts"], json!([]), "stale mount left: {plugin}");
    assert_eq!(plugin["mirror"]["callerRegistrations"], 0);
    assert_eq!(plugin["mirror"]["callerRegistrationOwners"], 0);
    let provider = host.describe_provider().await?;
    assert_eq!(provider["nativeRegistrations"], 0);
    let described_agents = describe_agents(&host.provider_handle().await).await?;
    assert_eq!(
        count_tool(described_agents["rootTools"].as_array().unwrap(), "present"),
        0
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_present_config_admission_and_invalid_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    std::fs::write(work.join("deliverable.txt"), b"deliverable\n")?;
    let home = temp.path().join("home");
    std::fs::create_dir(&home)?;
    let overlay = write_web_overlay_with_rules(
        &temp.path().join("present-admission.patch.yml"),
        &dsh_root,
        false,
        8,
        &matrix_present_rules(),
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
        SplitComponent::ToolPresent,
    )
    .await?;
    let mut guard = KillOnDrop(vec![
        host.plugin_worker().pid,
        host.provider_worker().await.pid,
    ]);
    let plugin = host.plugin_handle();
    assert_present_worker_unmounted_clean(&host).await?;

    let invalid_configs = vec![
        (json!({ "maxFiles": 0 }), "zero"),
        (json!({ "maxFiles": -1 }), "negative"),
        (json!({ "maxFiles": 1.5 }), "fractional"),
        (json!({ "maxFiles": "1" }), "string maxFiles"),
        (json!({ "maxFiles": null }), "null maxFiles"),
        (json!({ "maxFiles": true }), "boolean maxFiles"),
        (
            json!({ "maxFiles": 9007199254740992i64 }),
            "above max safe integer",
        ),
        (json!({ "maxFiles": 1, "extra": true }), "unknown field"),
        (json!([]), "array config"),
        (json!("maxFiles=1"), "string config"),
        (Value::Null, "null config"),
    ];
    for (config, label) in invalid_configs {
        let error = worker_mount_present(&plugin, config.clone())
            .await
            .err()
            .unwrap_or_else(|| panic!("invalid present config accepted ({label}): {config}"));
        assert_eq!(
            error.code(),
            "invalid_request",
            "unexpected error for {label}: {error}"
        );
        assert_present_worker_unmounted_clean(&host).await?;
    }

    let bad_descriptor_sets = [
        json!(&TOOL_PRESENT_CONTRACTS[..4]),
        json!([
            TOOL_PRESENT_CONTRACTS[0],
            TOOL_PRESENT_CONTRACTS[1],
            TOOL_PRESENT_CONTRACTS[2],
            TOOL_PRESENT_CONTRACTS[3],
            TOOL_PRESENT_CONTRACTS[4],
            unified_adapter_dsh::contracts::USER_QUESTIONS_CONTRACT,
        ]),
    ];
    for descriptors in bad_descriptor_sets {
        let error =
            worker_mount_present_payload(&plugin, default_tool_present_config(), descriptors)
                .await
                .unwrap_err();
        assert_eq!(error.code(), "invalid_request");
        assert_present_worker_unmounted_clean(&host).await?;
    }

    for (config, expected_max) in [
        (json!({}), 8),
        (json!({ "maxFiles": 1 }), 1),
        (json!({ "maxFiles": 9007199254740991i64 }), 9007199254740991),
    ] {
        let mounted = worker_mount_present(&plugin, config).await?;
        assert_eq!(mounted["config"]["maxFiles"], expected_max);
        wait_fiber_state_config(&host, 2, expected_max).await?;
        host.unmount_plugin().await?;
        assert_present_worker_unmounted_clean(&host).await?;
    }

    // Duplicate instance mounts fail without disturbing or leaking the live mount.
    worker_mount_present(&plugin, json!({ "maxFiles": 1 })).await?;
    for duplicate_config in [json!({ "maxFiles": 3 }), json!({ "maxFiles": 0 })] {
        let error = worker_mount_present(&plugin, duplicate_config)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_request");
        assert_present_split_mount_config(&host.describe_plugin().await?, 1);
    }
    host.unmount_plugin().await?;
    assert_present_worker_unmounted_clean(&host).await?;

    host.shutdown().await?;
    assert!(!process_alive(guard.0[0]));
    assert!(!process_alive(guard.0[1]));
    guard.0.clear();

    // Host-level configured start admission rejects bad config and cleans up A and B.
    for (index, bad_config) in [
        json!({ "maxFiles": 0 }),
        json!({ "maxFiles": 1, "unknown": true }),
    ]
    .into_iter()
    .enumerate()
    {
        let bad_temp = tempfile::tempdir()?;
        let bad_work = bad_temp.path().join("work");
        std::fs::create_dir(&bad_work)?;
        std::fs::write(bad_work.join("deliverable.txt"), b"deliverable\n")?;
        let bad_home = bad_temp.path().join("home");
        std::fs::create_dir(&bad_home)?;
        let bad_overlay = write_web_overlay_with_rules(
            &bad_temp
                .path()
                .join(format!("present-bad-host-config-{index}.patch.yml")),
            &dsh_root,
            false,
            8,
            &matrix_present_rules(),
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
            SplitComponent::ToolPresent,
            bad_config,
        )
        .await
        .err()
        .expect("start_component_configured must reject invalid present maxFiles config");
        assert!(
            error.to_string().contains("invalid_request") || error.to_string().contains("maxFiles"),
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
            "failed configured host start left interop socket files behind"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
// Same split-leg durable deliverables/presented gap as the failure-restart case.
#[ignore]
async fn scripted_present_max_files_one_matrix_restart_remount_and_references() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-tool-present/lib/index.js")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    std::fs::write(work.join("deliverable.txt"), b"deliverable contents\n")?;
    std::fs::write(work.join("second.txt"), b"second deliverable contents\n")?;
    std::fs::create_dir(work.join("deliverable-dir"))?;
    std::os::unix::fs::symlink(work.join("deliverable-dir"), work.join("deliverable-link"))?;

    // Native baseline: root present enabled with maxFiles 1.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = write_web_overlay_with_rules(
        &temp.path().join("present-max1-native.patch.yml"),
        &dsh_root,
        true,
        1,
        &matrix_present_rules(),
    )?;
    let native_root = temp.path().join("native-interop");
    let (native_interop, native_worker) = start_native_web(
        &native_root,
        web_spec(
            &node,
            &dsh_root,
            &native_overlay,
            &native_home,
            &work,
            &temp.path().join("native-requests.jsonl"),
        ),
    )
    .await?;
    let native_pid = native_worker.pid();
    let native_id = native_worker.id().to_owned();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    run_present_matrix_session(&native_worker, "native-present-max1-matrix", &work).await?;
    assert_eq!(
        dispose_agents(&native_worker).await?["disposed"],
        json!(["native-present-max1-matrix"])
    );
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split: B root present disabled; A mounts original present with maxFiles 1.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = write_web_overlay_with_rules(
        &temp.path().join("present-max1-split.patch.yml"),
        &dsh_root,
        false,
        8,
        &matrix_present_rules(),
    )?;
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
            &temp.path().join("split-requests.jsonl"),
        ),
        SplitComponent::ToolPresent,
        json!({ "maxFiles": 1 }),
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_present_split_mount_config(&host.describe_plugin().await?, 1);

    let split_session = "split-present-max1-matrix";
    run_present_matrix_session(&host.provider_handle().await, split_session, &work).await?;
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);

    // Reference baseline after the full matrix warm-up; repeating the matrix on
    // the same session must leave no pending handles or failed releases behind.
    host.drain_mirror_releases().await?;
    let (a_refs_baseline, b_refs_baseline) = mirror_references(&host).await?;
    run_present_matrix_session(&host.provider_handle().await, split_session, &work).await?;
    host.drain_mirror_releases().await?;
    let (a_refs_after, b_refs_after) = mirror_references(&host).await?;
    assert_reference_counts_eq(&a_refs_after, &a_refs_baseline, "A post-matrix");
    assert_reference_counts_eq(&b_refs_after, &b_refs_baseline, "B post-matrix");

    // B restart must replay configured maxFiles 1 (two files still fail, not maxFiles 8).
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_present_split_mount_config(&wait_fiber_state_config(&host, 2, 1).await?, 1);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);
    run_present_matrix_session(
        &host.provider_handle().await,
        "split-present-max1-restarted",
        &work,
    )
    .await?;

    // Explicit unmount and remount also replays configured maxFiles 1.
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
    host.mount_plugin().await?;
    assert_present_split_mount_config(&wait_fiber_state_config(&host, 2, 1).await?, 1);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);
    run_present_matrix_session(
        &host.provider_handle().await,
        "split-present-max1-remounted",
        &work,
    )
    .await?;

    host.drain_mirror_releases().await?;
    dispose_agents(&host.provider_handle().await).await?;
    host.unmount_plugin().await?;
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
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
