//! Root-registration comparison for original `@deepseek-ai/dsh-skill-filesystem`
//! in A against native B's `SkillRegistry` and `dsh.fs` on the official `web` profile.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshHost, SKILL_FILESYSTEM_MOUNT_ID, SplitComponent, WEB_AGENT_TEST_CONTRACT,
    WebProviderWorkerOptions,
    contracts::{SKILL_FILESYSTEM_CONTRACTS, TOOL_FS_CONTRACTS, WORKER_MOUNT_CONTRACT},
    default_dsh_root, default_skill_filesystem_config, plugin_worker_spec, web_agent_test_contract,
    web_provider_worker_spec, worker_lifecycle_contract,
};
use unified_adapter_interop::{CallOptions, Interop, WorkerHandle, WorkerSpec};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const ALPHA_SKILL: &str = "alpha-skill";
const FINAL_TEXT: &str = "AIOS_DSH_WEB_SKILL_FINAL_51D7A4";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_SKILL_DONE";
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

fn standard_preset_without_skill_filesystem(dsh_root: &Path) -> TestResult<String> {
    let source = std::fs::read_to_string(
        dsh_root.join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml"),
    )?;
    let selected = "          - id: skill-filesystem\n            name: '@deepseek-ai/dsh-skill-filesystem'\n            config:\n              customSkillDirs:\n                - !!js process.getBuiltinModule('node:path').join(process.getBuiltinModule('node:path').dirname(process.getBuiltinModule('node:module').createRequire(baseUrl).resolve('@deepseek-ai/dsh-agent-preset/package.json')), 'skills')\n";
    assert_eq!(
        source.matches(selected).count(),
        1,
        "pinned standard preset must have exactly one scoped skill-filesystem row with config"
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
    assert!(!patch.contains("- id: skill-filesystem\n"));
    assert!(!patch.contains("@deepseek-ai/dsh-skill-filesystem"));
    assert!(
        patch.contains("- id: tool-skill\n"),
        "preset tool-skill stays native"
    );
    assert!(patch.contains("- id: tool-fs\n"));
    Ok(patch)
}

fn skill_yaml_config(config: &Value) -> TestResult<String> {
    let mut out = String::new();
    for (key, value) in config.as_object().expect("explicit config object") {
        out.push_str(&format!("    {key}: {}\n", serde_json::to_string(value)?));
    }
    Ok(out)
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
    native_root_provider: bool,
    config: &Value,
    real: bool,
    name: &str,
) -> TestResult<PathBuf> {
    let mut yaml = standard_preset_without_skill_filesystem(dsh_root)?;
    yaml.push_str(&format!(
        "- id: skill-filesystem\n  disabled: {}\n  config:\n{}",
        if native_root_provider {
            "false"
        } else {
            "true"
        },
        skill_yaml_config(config)?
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
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          calls: !!js JSON.parse(process.env.AIOS_DSH_MOCK_SKILL_CALLS)\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT ?? '{FINAL_TEXT}'\n",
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

fn skill_markdown(description: &str, body_marker: &str) -> String {
    format!(
        "---\nname: {ALPHA_SKILL}\ndescription: {description}\n---\n\n{body_marker}\nFollow the alpha procedure.\n"
    )
}

fn explicit_skill_config(root: &Path) -> TestResult<Value> {
    let dsh_home = root.join("skill-dsh-home");
    let agents_home = root.join("skill-agents-home");
    let bundled = root.join("skill-bundled-empty");
    for path in [
        dsh_home.join("skills"),
        agents_home.join("skills"),
        bundled.clone(),
    ] {
        std::fs::create_dir_all(path)?;
    }
    Ok(json!({
        "providerName": "filesystem",
        "includeDefaultRoots": true,
        "dshHome": dsh_home.display().to_string(),
        "agentsHome": agents_home.display().to_string(),
        "customSkillDirs": [],
        "watch": true,
        "watchUsePolling": false,
        "watchStabilityThresholdMs": 40,
        "watchPollIntervalMs": 20,
        "watchMaxProjects": 8,
        "watchFollowSymlinks": true,
        "bundledSkillDir": bundled.display().to_string(),
    }))
}

fn fixture_work(root: &Path) -> TestResult<PathBuf> {
    let work = root.join("work");
    std::fs::create_dir_all(work.join(".git"))?;
    std::fs::create_dir_all(work.join(".dsh/skills").join(ALPHA_SKILL))?;
    std::fs::write(
        work.join(".dsh/skills").join(ALPHA_SKILL).join("SKILL.md"),
        skill_markdown("Alpha initial description 0A71", "ALPHA_BODY_MARKER_0A71"),
    )?;
    Ok(work)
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

fn scripted_skill_calls() -> String {
    serde_json::to_string(&json!([
        { "name": "skill", "arguments": { "name": ALPHA_SKILL } }
    ]))
    .unwrap()
}

fn run_payload(session_id: &str, text: &str, work: &Path, real: bool) -> Value {
    let mut payload = json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": if real { "deepseek-official" } else { "mock" },
        "model": if real { "deepseek-flash" } else { "scripted-skill" },
        "preset": "standard",
        "maxTokens": if real { 512 } else { 128 },
    });
    if real {
        payload["reasoningEffort"] = "off".into();
    }
    payload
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

async fn describe_agents(worker: &WorkerHandle) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "describe",
            json!({}),
            call_options(Duration::from_secs(30)),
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

async fn skills_snapshot(
    worker: &WorkerHandle,
    cwd: &Path,
    session_id: Option<&str>,
) -> TestResult<Value> {
    let payload = match session_id {
        Some(id) => json!({ "cwd": cwd.display().to_string(), "sessionId": id }),
        None => json!({ "cwd": cwd.display().to_string() }),
    };
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "skillsSnapshot",
            payload,
            call_options(Duration::from_secs(60)),
        )
        .await?)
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

fn assert_common_skill_envelope(result: &Value) {
    assert_eq!(result["profile"], "web");
    assert_eq!(result["preset"], "standard");
    assert_eq!(result["webApp"], true);
    assert_eq!(result["webServer"], true);
    assert!(result["messageId"].is_string());
    let visible = result["visibleTools"].as_array().expect("visible tools");
    assert_eq!(
        visible
            .iter()
            .filter(|tool| tool.as_str() == Some("skill"))
            .count(),
        1,
        "native tool-skill must appear once: {visible:?}"
    );
}

fn assert_scripted_skill_turn(result: &Value, body_marker: &str) {
    assert_common_skill_envelope(result);
    let events = result["events"].as_array().expect("driver events");
    let calls = events_of_kind(events, "tool/call");
    assert_eq!(calls.len(), 1, "one skill call expected: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "skill");
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 1, "one skill result expected: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_ne!(results[0]["data"]["message"]["isError"], true);
    assert!(
        result_text(results[0]).contains(body_marker),
        "skill tool result lost body marker {body_marker}: {results:?}"
    );
    assert!(assistant_text(events).contains(FINAL_TEXT));
}

async fn assert_native_skill_snapshot(
    worker: &WorkerHandle,
    cwd: &Path,
    session_id: Option<&str>,
    expected_description: &str,
) -> TestResult<Value> {
    let described = skills_snapshot(worker, cwd, session_id).await?;
    let skills = described["snapshot"]["skills"]
        .as_array()
        .expect("native skills snapshot array");
    let alpha: Vec<_> = skills
        .iter()
        .filter(|skill| skill["name"] == ALPHA_SKILL)
        .collect();
    assert_eq!(
        alpha.len(),
        1,
        "root layer must hold one alpha skill: {described:?}"
    );
    assert_eq!(alpha[0]["description"], expected_description);
    assert_eq!(alpha[0]["provider"], "filesystem");
    assert_eq!(alpha[0]["source"], "project-dsh");
    Ok(described)
}

fn non_title_requests(path: &Path) -> TestResult<Vec<Value>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<Value>, _>>()?
        .into_iter()
        .filter(|request| request["purpose"] != "session-title")
        .collect())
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
    ] {
        assert_eq!(
            actual[key], expected[key],
            "{label} {key} changed: actual={actual} expected={expected}"
        );
    }
}

fn assert_skill_split_mount(description: &Value, config: &Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    let mount = &mounts(description)[0];
    assert_eq!(mount["instance"], SKILL_FILESYSTEM_MOUNT_ID);
    assert_eq!(mount["module"], "@deepseek-ai/dsh-skill-filesystem");
    assert_eq!(mount["fiberState"], 2);
    assert_eq!(mount["config"], *config);
    assert_eq!(mount["exports"], json!([]));
    let mut services: Vec<_> = mount["services"]
        .as_array()
        .expect("mount services")
        .iter()
        .map(|service| service.as_str().expect("service name"))
        .collect();
    services.sort_unstable();
    assert_eq!(services, ["dsh.fs", "dsh.fs.events", "dsh.skills.provider"]);
    assert_eq!(description["mirror"]["nativeServices"], json!([]));
    let mirrored = description["mirror"]["mirroredServices"]
        .as_array()
        .expect("mirrored services");
    assert_eq!(
        mirrored.len(),
        3,
        "only allowed services may be proxied: {mirrored:?}"
    );
    let mut mirrored_names: Vec<_> = mirrored
        .iter()
        .map(|service| service["service"].as_str().unwrap())
        .collect();
    mirrored_names.sort_unstable();
    assert_eq!(
        mirrored_names,
        ["dsh.fs", "dsh.fs.events", "dsh.skills.provider"]
    );
    for service in mirrored {
        if service["service"] == "dsh.skills.provider" {
            assert_eq!(
                service["methods"],
                json!([{ "name": "registerProvider", "sync": true }])
            );
        }
    }
}

async fn start_native_web(root: &Path, spec: WorkerSpec) -> TestResult<(Interop, WorkerHandle)> {
    let interop = Interop::new(root)?;
    let worker = interop.spawn(spec).await?;
    interop.bind_remote(worker.id(), worker.id(), web_agent_test_contract())?;
    Ok((interop, worker))
}

/// Strict worker config and descriptor admission on a bare A process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skill_filesystem_worker_config_admission_is_explicit_and_bounded() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let interop = Interop::new(temp.path().join("interop"))?;
    let worker = interop
        .spawn(plugin_worker_spec(
            &node,
            &manifest_path("node/worker.mjs"),
            &work,
            &dsh_root,
        ))
        .await?;
    let pid = worker.pid();
    let mut guard = KillOnDrop(vec![pid]);
    interop.bind_remote(worker.id(), worker.id(), worker_lifecycle_contract())?;
    let options = || call_options(Duration::from_secs(15));

    let cases = vec![
        Value::Null,
        json!([]),
        json!("filesystem"),
        json!({ "unknownField": true }),
        json!({ "providerName": "" }),
        json!({ "providerName": 3 }),
        json!({ "includeDefaultRoots": "true" }),
        json!({ "includeDefaultRoots": null }),
        json!({ "dshHome": 12 }),
        json!({ "agentsHome": false }),
        json!({ "bundledSkillDir": [] }),
        json!({ "customSkillDirs": "dir" }),
        json!({ "customSkillDirs": ["ok", 7] }),
        json!({ "watch": "yes" }),
        json!({ "watchUsePolling": null }),
        json!({ "watchStabilityThresholdMs": 0 }),
        json!({ "watchPollIntervalMs": -1 }),
        json!({ "watchMaxProjects": 1.5 }),
        json!({ "watchFollowSymlinks": "no" }),
    ];
    for config in cases {
        let error = worker
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                json!({
                    "instance": "skill-filesystem",
                    "config": config,
                    "descriptors": SKILL_FILESYSTEM_CONTRACTS,
                }),
                options(),
            )
            .await
            .expect_err("invalid skill-filesystem config must be rejected before mount");
        assert_eq!(error.code(), "invalid_request", "config {config}: {error}");
    }
    // Missing config is not an implicit wildcard config for this component.
    let missing = worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            "mount",
            json!({
                "instance": "skill-filesystem",
                "descriptors": SKILL_FILESYSTEM_CONTRACTS,
            }),
            options(),
        )
        .await
        .unwrap_err();
    assert_eq!(missing.code(), "invalid_request");

    for descriptors in [
        json!([SKILL_FILESYSTEM_CONTRACTS[1]]),
        json!([
            SKILL_FILESYSTEM_CONTRACTS[0],
            SKILL_FILESYSTEM_CONTRACTS[1],
            { "service": "dsh.tools", "version": 1, "methods": [{ "name": "register", "sync": true }] }
        ]),
        json!([SKILL_FILESYSTEM_CONTRACTS[0], SKILL_FILESYSTEM_CONTRACTS[1]]),
    ] {
        let error = worker
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                json!({
                    "instance": "skill-filesystem",
                    "config": default_skill_filesystem_config(),
                    "descriptors": descriptors,
                }),
                options(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_request");
    }

    // Missing fs.mutations/fs.events or an unallowed fs service rejects.
    let without = |service: &str| {
        let filtered: Vec<_> = TOOL_FS_CONTRACTS
            .iter()
            .filter(|descriptor| descriptor.service != service)
            .collect();
        json!(filtered)
    };
    let with_rogue = {
        let mut values: Vec<Value> = TOOL_FS_CONTRACTS
            .iter()
            .map(|descriptor| json!(descriptor))
            .collect();
        values.push(json!({
            "service": "dsh.fs.events.rogue", "version": 1, "methods": [
                { "name": "observed", "sync": true }
            ]
        }));
        json!(values)
    };
    for descriptors in [
        without("dsh.fs.mutations"),
        without("dsh.fs.events"),
        without("dsh.fs.stream"),
        without("dsh.fs.bytes"),
        without("dsh.attachments"),
        without("dsh.llm"),
        with_rogue,
    ] {
        let error = worker
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                json!({
                    "instance": "tool-fs",
                    "config": unified_adapter_dsh::default_tool_fs_config(),
                    "descriptors": descriptors,
                }),
                options(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_request");
    }
    let other = worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            "mount",
            json!({
                "instance": "tool-fs",
                "config": { "readImage": "yes" },
                "descriptors": TOOL_FS_CONTRACTS,
            }),
            options(),
        )
        .await
        .unwrap_err();
    assert_eq!(other.code(), "invalid_request");
    let described = worker
        .call(WORKER_MOUNT_CONTRACT, "1", "describe", json!({}), options())
        .await?;
    assert!(mounts(&described).is_empty());

    // Rust configured start path rejects other components before spawning.
    let error = DshHost::start_component_configured(
        temp.path().join("unused-configured-host"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        SplitComponent::FsLocal,
        json!({}),
    )
    .await
    .err()
    .expect("configured mount must be rejected for fs-local");
    assert!(error.to_string().contains("configured mounts"));

    interop.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(pid));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_root_native_split_restart_watch_and_inflight() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 required at {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-skill-filesystem/lib/index.js")
            .exists()
    );
    let temp = tempfile::tempdir()?;
    let work = fixture_work(temp.path())?;
    let config = explicit_skill_config(temp.path())?;

    // Native comparison: root skill-filesystem enabled with exact same config,
    // standard preset scoped skill-filesystem removed, dsh-skill/tool-skill native.
    let native_home = temp.path().join("native-profile-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        &config,
        false,
        "web-skill-native.patch.yml",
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
    native_spec
        .env
        .insert("AIOS_DSH_MOCK_SKILL_CALLS".into(), scripted_skill_calls());
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let native = run_agent(
        &native_worker,
        run_payload("web-native-skill", "Load alpha-skill.", &work, false),
    )
    .await?;
    assert_scripted_skill_turn(&native, "ALPHA_BODY_MARKER_0A71");
    assert_native_skill_snapshot(
        &native_worker,
        &work,
        Some("web-native-skill"),
        "Alpha initial description 0A71",
    )
    .await?;
    let native_requests_json = non_title_requests(&native_requests)?;
    assert_eq!(native_requests_json.len(), 2);
    let first_native_messages = native_requests_json[0]["messages"].to_string();
    assert!(first_native_messages.contains("Alpha initial description 0A71"));
    assert!(
        native_requests_json[1]["messages"]
            .to_string()
            .contains("ALPHA_BODY_MARKER_0A71")
    );
    dispose_agents(&native_worker).await?;
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split: root skill-filesystem disabled in B while native dsh-skill and
    // preset tool-skill stay native; A mounts only original skill-filesystem.
    let split_home = temp.path().join("split-profile-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        &config,
        false,
        "web-skill-split.patch.yml",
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
        .insert("AIOS_DSH_MOCK_SKILL_CALLS".into(), scripted_skill_calls());
    let stop_before_read = temp.path().join("stop-before-skill-read.flag");
    provider.env.insert(
        "AIOS_DSH_TEST_STOP_BEFORE_READ".into(),
        stop_before_read.display().to_string(),
    );
    let split_root = temp.path().join("split-interop");
    let host = match DshHost::start_component_configured(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::SkillFilesystem,
        config.clone(),
    )
    .await
    {
        Ok(host) => host,
        Err(error) => {
            let retained = temp.keep();
            return Err(format!(
                "configured skill host failed: {error}; fixture {}",
                retained.display()
            )
            .into());
        }
    };
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let stale_provider = host.provider_handle().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_skill_split_mount(&host.describe_plugin().await?, &config);

    let b_initial = host.describe_provider().await?;
    assert_eq!(
        b_initial["calls"]["dsh.skills.provider.registerProvider"],
        1
    );
    assert_eq!(b_initial["nativeRegistrations"], 2);
    assert!(
        b_initial["nativeServices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|service| service["service"] == "dsh.skills.provider"
                && service["methods"].as_array().map_or(0, Vec::len) == 1)
    );
    assert!(b_initial["calls"]["dsh.skills.provider.list"].is_null());
    assert!(b_initial["calls"]["dsh.skills.provider.get"].is_null());
    assert!(b_initial["calls"]["dsh.skills.provider.snapshot"].is_null());
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        2
    );

    assert_scripted_skill_turn(
        &run_agent(
            &host.provider_handle().await,
            run_payload("web-split-skill-initial", "Load alpha-skill.", &work, false),
        )
        .await?,
        "ALPHA_BODY_MARKER_0A71",
    );
    assert_native_skill_snapshot(
        &host.provider_handle().await,
        &work,
        Some("web-split-skill-initial"),
        "Alpha initial description 0A71",
    )
    .await?;
    let split_requests_json = non_title_requests(&split_requests)?;
    assert_eq!(split_requests_json.len(), 2);
    assert!(
        split_requests_json[0]["messages"]
            .to_string()
            .contains("Alpha initial description 0A71")
    );
    assert!(
        split_requests_json[1]["messages"]
            .to_string()
            .contains("ALPHA_BODY_MARKER_0A71")
    );

    // Watch invalidation: edit SKILL.md and observe B's native skills change and
    // fresh snapshot, then a fresh model catalog and skill body.
    let initial_changes = skills_snapshot(
        &host.provider_handle().await,
        &work,
        Some("web-split-skill-initial"),
    )
    .await?["skillsChanges"]
        .as_u64()
        .unwrap_or(0);
    std::fs::write(
        work.join(".dsh/skills").join(ALPHA_SKILL).join("SKILL.md"),
        skill_markdown("Alpha watched description 2B84", "ALPHA_BODY_MARKER_2B84"),
    )?;
    let mut last_watch_snapshot = Value::Null;
    let watch_result = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let current = skills_snapshot(
                &host.provider_handle().await,
                &work,
                Some("web-split-skill-initial"),
            )
            .await?;
            last_watch_snapshot = current.clone();
            if current["snapshot"]["skills"]
                .as_array()
                .is_some_and(|skills| {
                    skills.iter().any(|skill| {
                        skill["name"] == ALPHA_SKILL
                            && skill["description"] == "Alpha watched description 2B84"
                    })
                })
            {
                return Ok::<(), Box<dyn Error + Send + Sync>>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if watch_result.is_err() {
        return Err(format!(
            "watch did not refresh B native skill description; last={last_watch_snapshot}"
        )
        .into());
    }
    let watched = assert_native_skill_snapshot(
        &host.provider_handle().await,
        &work,
        Some("web-split-skill-initial"),
        "Alpha watched description 2B84",
    )
    .await?;
    assert!(watched["skillsChanges"].as_u64().unwrap_or(0) > initial_changes);
    let fs_list_calls = host.describe_provider().await?["calls"]["dsh.fs.listDir"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        fs_list_calls >= 2,
        "scanSkillRoots must use mirrored fs.listDir"
    );

    assert_scripted_skill_turn(
        &run_agent(
            &host.provider_handle().await,
            run_payload(
                "web-split-skill-watched",
                "Load updated alpha-skill.",
                &work,
                false,
            ),
        )
        .await?,
        "ALPHA_BODY_MARKER_2B84",
    );
    let watched_requests = non_title_requests(&split_requests)?;
    assert_eq!(watched_requests.len(), 4);
    assert!(
        watched_requests[2]["messages"]
            .to_string()
            .contains("Alpha watched description 2B84")
    );
    assert!(
        watched_requests[3]["messages"]
            .to_string()
            .contains("ALPHA_BODY_MARKER_2B84")
    );

    // Genuine in-flight B fs.readText stop during provider discovery. A fresh
    // session misses SkillRegistry's collect cache, so its tool turn's provider
    // discovery reaches B fs.readText before SIGSTOP.
    std::fs::write(&stop_before_read, "stop")?;
    let held_provider = host.provider_handle().await;
    let held_work = work.clone();
    let mut held = tokio::spawn(async move {
        run_agent(
            &held_provider,
            run_payload(
                "web-split-skill-inflight",
                "Load alpha-skill now.",
                &held_work,
                false,
            ),
        )
        .await
    });
    let flag_wait = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::select! {
            result = &mut held => {
                Err(format!("held snapshot finished before readText stop: {result:?}"))
            }
            _ = async {
                while stop_before_read.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => Ok(()),
        }
    })
    .await;
    match flag_wait {
        Ok(Ok(())) => {}
        Ok(Err(message)) => return Err(message.into()),
        Err(_) => return Err("B never entered held dsh.fs.readText (timeout)".into()),
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while process_state(first_provider.pid) != Some('T') {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "B process did not enter SIGSTOP state before kill")?;
    assert!(process_alive(first_provider.pid));
    host.stop_provider().await?;
    assert!(
        held.await?.is_err(),
        "in-flight native skillsSnapshot must fail when B stops inside fs.readText"
    );
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(first_provider.pid));
    let pending = wait_fiber_state(&host, 0).await?;
    assert_eq!(pending["mounts"][0]["config"], config);

    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert!(!process_alive(first_provider.pid));
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert_skill_split_mount(&wait_fiber_state(&host, 2).await?, &config);

    let b_after_restart = host.describe_provider().await?;
    assert_eq!(
        b_after_restart["calls"]["dsh.skills.provider.registerProvider"],
        1
    );
    assert_eq!(b_after_restart["nativeRegistrations"], 2);
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        2
    );

    assert_scripted_skill_turn(
        &run_agent(
            &host.provider_handle().await,
            run_payload(
                "web-split-skill-restarted",
                "Load after restart.",
                &work,
                false,
            ),
        )
        .await?,
        "ALPHA_BODY_MARKER_2B84",
    );
    assert_eq!(non_title_requests(&split_requests)?.len(), 6);
    let restarted_agents = describe_agents(&host.provider_handle().await).await?;
    assert!(restarted_agents["rootTools"].is_array());

    // Repeated list/get handle calls carrying signals and Agent scope handles
    // must settle back to the same reference baseline on both workers.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (a_refs_baseline, b_refs_baseline) = mirror_references(&host).await?;
    for _ in 0..4 {
        assert_native_skill_snapshot(
            &host.provider_handle().await,
            &work,
            Some("web-split-skill-restarted"),
            "Alpha watched description 2B84",
        )
        .await?;
    }
    for index in 0..2 {
        assert_scripted_skill_turn(
            &run_agent(
                &host.provider_handle().await,
                run_payload(
                    &format!("web-split-skill-ref-{index}"),
                    "Load alpha-skill for reference cleanup.",
                    &work,
                    false,
                ),
            )
            .await?,
            "ALPHA_BODY_MARKER_2B84",
        );
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (a_refs_after, b_refs_after) = mirror_references(&host).await?;
    assert_reference_counts_eq(&a_refs_after, &a_refs_baseline, "A post-turn");
    assert_reference_counts_eq(&b_refs_after, &b_refs_baseline, "B post-turn");

    // Stale epoch handle and out-of-contract calls are denied.
    let stale_error = stale_provider
        .call(
            "dsh.skills.provider",
            "1",
            "registerProvider",
            json!({ "args": [null] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale_error.code(),
        "binding_retired" | "worker_stopped" | "permission_denied" | "dependency_unavailable"
    ));
    assert!(
        stale_provider
            .call(
                WEB_AGENT_TEST_CONTRACT,
                "1",
                "skillsSnapshot",
                json!({}),
                CallOptions::default(),
            )
            .await
            .is_err()
    );

    for (service, method) in [
        ("dsh.skills.provider", "list"),
        ("dsh.skills.provider", "get"),
        ("dsh.skills.provider", "snapshot"),
        ("dsh.skills", "snapshot"),
        ("dsh.tools", "register"),
        ("dsh.fs", "writeText"),
        ("dsh.fs.mutations", "writeText"),
        ("dsh.fs.stream", "streamText"),
        ("dsh.fs.stream", "next"),
        ("dsh.fs.stream", "close"),
        ("dsh.fs.bytes", "readBytes"),
        ("dsh.attachments", "imageLimits"),
        ("dsh.attachments", "saveImage"),
        ("dsh.llm", "resolveModelInfo"),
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
    let forged_factory = host
        .plugin_handle()
        .call(
            "dsh.skills.provider",
            "1",
            "registerProvider",
            json!({ "args": [{ "$aiosRef": {
                "kind": "callback",
                "owner": restarted.id,
                "ownerEpoch": restarted.epoch,
                "token": "forged-skill-factory",
                "sync": true,
            } }] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        forged_factory.code(),
        "permission_denied" | "binding_retired"
    ));
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);

    // Unmount runs caller disposers and closes A's provider and watchers.
    let (a_refs_pre_unmount, b_refs_pre_unmount) = mirror_references(&host).await?;
    host.unmount_plugin().await?;
    // Long-lived control.signal refs stay owned by their native registration
    // lifecycle (untouched by per-call handle cleanup); unmount must release or
    // retain only what was already live before unmount, never grow references.
    let b_unmounted_refs = host.describe_provider().await?["references"].clone();
    let a_unmounted = host.describe_plugin().await?;
    for key in [
        "localSignals",
        "remoteSignals",
        "localReferences",
        "remoteReferences",
    ] {
        assert!(
            a_unmounted["mirror"]["references"][key]
                .as_u64()
                .unwrap_or(0)
                <= a_refs_pre_unmount[key].as_u64().unwrap_or(0)
        );
        assert!(
            b_unmounted_refs[key].as_u64().unwrap_or(0)
                <= b_refs_pre_unmount[key].as_u64().unwrap_or(0)
        );
    }
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["nativeDependencies"], json!([]));
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], 0);
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], 0);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
    let after_unmount = skills_snapshot(
        &host.provider_handle().await,
        &work,
        Some("web-split-skill-restarted"),
    )
    .await?;
    assert!(
        after_unmount["snapshot"]["skills"]
            .as_array()
            .is_none_or(|skills| skills.iter().all(|skill| skill["name"] != ALPHA_SKILL))
    );
    let changes_after_unmount = after_unmount["skillsChanges"].as_u64().unwrap_or(0);
    std::fs::write(
        work.join(".dsh/skills").join(ALPHA_SKILL).join("SKILL.md"),
        skill_markdown("Post-unmount description 3C91", "POST_UNMOUNT_BODY_3C91"),
    )?;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let quiet = skills_snapshot(
        &host.provider_handle().await,
        &work,
        Some("web-split-skill-restarted"),
    )
    .await?;
    assert_eq!(
        quiet["skillsChanges"].as_u64().unwrap_or(0),
        changes_after_unmount
    );

    // Explicit remount replays the stored config; unmount again before shutdown.
    let remounted = host.mount_plugin().await?;
    assert_eq!(remounted["config"], config);
    assert_eq!(remounted["fiberState"], 2);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);
    assert_native_skill_snapshot(
        &host.provider_handle().await,
        &work,
        Some("web-split-skill-restarted"),
        "Post-unmount description 3C91",
    )
    .await?;
    host.unmount_plugin().await?;
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);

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

const OBS_INITIAL_DESC: &str = "Alpha observed initial 5E19";
const OBS_USER_DESC: &str = "User shadow description 8F02";
const OBS_WRITE_DESC: &str = "Alpha observed written 7C44";
const OBS_BODY_V1: &str = "ALPHA_OBSERVED_BODY_V1";
const OBS_BODY_V2: &str = "ALPHA_OBSERVED_BODY_V2";
const OBS_WRITE_BODY: &str = "ALPHA_OBSERVED_WRITE_BODY";
const USER_SHADOW_BODY: &str = "USER_SHADOW_BODY_MARKER";

fn generate_observed_web_overlay(
    directory: &Path,
    dsh_root: &Path,
    native_root_provider: bool,
    config: &Value,
    work: &Path,
    name: &str,
) -> TestResult<(PathBuf, Value)> {
    let overlay = generate_web_overlay(
        directory,
        dsh_root,
        native_root_provider,
        config,
        false,
        name,
    )?;
    let source = std::fs::read_to_string(&overlay)?;
    let calls_line = "          calls: !!js JSON.parse(process.env.AIOS_DSH_MOCK_SKILL_CALLS)\n";
    assert_eq!(source.matches(calls_line).count(), 1);
    std::fs::write(
        &overlay,
        source.replace(
            calls_line,
            "          rules: !!js JSON.parse(process.env.AIOS_DSH_MOCK_SKILL_RULES)\n",
        ),
    )?;
    let skill_md = work
        .join(".dsh/skills")
        .join(ALPHA_SKILL)
        .join("SKILL.md")
        .display()
        .to_string();
    let rules = json!([
        {
            "when": "LOAD_ALPHA_SKILL",
            "calls": [{ "name": "skill", "arguments": { "name": ALPHA_SKILL } }],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "OBSERVED_EDIT_ALPHA",
            "calls": [
                { "name": "read", "arguments": { "file_path": skill_md } },
                {
                    "name": "edit",
                    "arguments": {
                        "file_path": skill_md,
                        "old_string": OBS_BODY_V1,
                        "new_string": OBS_BODY_V2,
                    },
                },
            ],
            "finalText": "OBSERVED_EDIT_DONE",
        },
        {
            "when": "OBSERVED_WRITE_ALPHA",
            "calls": [
                { "name": "read", "arguments": { "file_path": skill_md } },
                {
                    "name": "write",
                    "arguments": {
                        "file_path": skill_md,
                        "content": skill_markdown(OBS_WRITE_DESC, OBS_WRITE_BODY),
                    },
                },
            ],
            "finalText": "OBSERVED_WRITE_DONE",
        },
    ]);
    Ok((overlay, rules))
}

fn observed_fixture(root: &Path) -> TestResult<(PathBuf, Value)> {
    let work = fixture_work(root)?;
    let mut config = explicit_skill_config(root)?;
    config["watch"] = json!(false);
    reset_observed_project_skill(&work)?;
    let user_dir = Path::new(config["dshHome"].as_str().unwrap())
        .join("skills")
        .join(ALPHA_SKILL);
    std::fs::create_dir_all(&user_dir)?;
    std::fs::write(
        user_dir.join("SKILL.md"),
        skill_markdown(OBS_USER_DESC, USER_SHADOW_BODY),
    )?;
    Ok((work, config))
}

fn reset_observed_project_skill(work: &Path) -> TestResult<()> {
    std::fs::write(
        work.join(".dsh/skills").join(ALPHA_SKILL).join("SKILL.md"),
        skill_markdown(OBS_INITIAL_DESC, OBS_BODY_V1),
    )?;
    Ok(())
}

async fn skills_snapshot_with_body(
    worker: &WorkerHandle,
    cwd: &Path,
    session_id: &str,
) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "skillsSnapshot",
            json!({
                "cwd": cwd.display().to_string(),
                "sessionId": session_id,
                "skillName": ALPHA_SKILL,
            }),
            call_options(Duration::from_secs(60)),
        )
        .await?)
}

fn assert_observed_skill_snapshot(
    value: &Value,
    expected_description: &str,
    expected_body: &str,
    forbidden_marker: &str,
) -> TestResult<()> {
    let skills = value["snapshot"]["skills"]
        .as_array()
        .expect("native skills snapshot array");
    let alpha: Vec<_> = skills
        .iter()
        .filter(|skill| skill["name"] == ALPHA_SKILL)
        .collect();
    assert_eq!(alpha.len(), 1, "one winning alpha skill expected: {value}");
    assert_eq!(
        alpha[0]["source"], "project-dsh",
        "project rank must win: {value}"
    );
    assert_eq!(alpha[0]["provider"], "filesystem");
    assert_eq!(alpha[0]["description"], expected_description);
    assert_eq!(value["skill"]["source"], "project-dsh");
    assert_eq!(value["skill"]["description"], expected_description);
    let content = value["skill"]["content"]
        .as_str()
        .expect("loaded skill body content");
    assert!(
        content.contains(expected_body),
        "missing {expected_body}: {content}"
    );
    assert!(
        !content.contains(forbidden_marker),
        "unexpected stale/shadow marker {forbidden_marker}: {content}"
    );
    Ok(())
}

fn assert_observed_mutation_turn(result: &Value, expected_tool: &str, expected_final: &str) {
    assert_common_skill_envelope(result);
    let events = result["events"].as_array().expect("driver events");
    let calls = events_of_kind(events, "tool/call");
    let names: Vec<_> = calls
        .iter()
        .map(|call| call["data"]["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        names,
        ["read", expected_tool],
        "expected native read then {expected_tool} through B tool pipeline: {calls:?}"
    );
    let results = events_of_kind(events, "tool/result");
    assert_eq!(results.len(), 2);
    for item in &results {
        assert_eq!(
            item["data"]["error"],
            Value::Null,
            "native tool failed: {item}"
        );
        assert_ne!(
            item["data"]["message"]["isError"], true,
            "native tool error result: {item}"
        );
    }
    assert!(assistant_text(events).contains(expected_final));
}

/// Requires the very next native SkillRegistry snapshot/get after B's native
/// write/edit tools to observe the mutation with no watcher and no polling.
async fn run_observed_mutation_sequence(worker: &WorkerHandle, work: &Path) -> TestResult<Value> {
    let session_id = "observed-skill-session";
    let initial_turn = run_agent(
        worker,
        run_payload(session_id, "LOAD_ALPHA_SKILL initial", work, false),
    )
    .await?;
    assert_scripted_skill_turn(&initial_turn, OBS_BODY_V1);
    let initial_texts: Vec<_> =
        events_of_kind(initial_turn["events"].as_array().unwrap(), "tool/result")
            .into_iter()
            .map(result_text)
            .collect();
    assert!(!initial_texts.join("\n").contains(USER_SHADOW_BODY));

    let initial = skills_snapshot_with_body(worker, work, session_id).await?;
    assert_observed_skill_snapshot(&initial, OBS_INITIAL_DESC, OBS_BODY_V1, USER_SHADOW_BODY)?;
    let changes_before_edit = initial["skillsChanges"].as_u64().unwrap_or(0);

    let edit_turn = run_agent(
        worker,
        run_payload(session_id, "OBSERVED_EDIT_ALPHA mutate body", work, false),
    )
    .await?;
    assert_observed_mutation_turn(&edit_turn, "edit", "OBSERVED_EDIT_DONE");
    let after_edit = skills_snapshot_with_body(worker, work, session_id).await?;
    assert!(
        after_edit["skillsChanges"].as_u64().unwrap_or(0) > changes_before_edit,
        "native edit must emit skills/change via provider invalidation: initial={} after={}",
        changes_before_edit,
        after_edit["skillsChanges"]
    );
    assert_observed_skill_snapshot(&after_edit, OBS_INITIAL_DESC, OBS_BODY_V2, OBS_BODY_V1)?;

    let write_turn = run_agent(
        worker,
        run_payload(
            session_id,
            "OBSERVED_WRITE_ALPHA rewrite skill",
            work,
            false,
        ),
    )
    .await?;
    assert_observed_mutation_turn(&write_turn, "write", "OBSERVED_WRITE_DONE");
    let after_write = skills_snapshot_with_body(worker, work, session_id).await?;
    assert!(
        after_write["skillsChanges"].as_u64().unwrap_or(0)
            > after_edit["skillsChanges"].as_u64().unwrap_or(0),
        "native write must emit skills/change via provider invalidation: edit={} write={}",
        after_edit["skillsChanges"],
        after_write["skillsChanges"]
    );
    assert_observed_skill_snapshot(&after_write, OBS_WRITE_DESC, OBS_WRITE_BODY, OBS_BODY_V2)?;

    Ok(json!({
        "initial": initial["snapshot"],
        "initialContent": initial["skill"]["content"],
        "afterEdit": after_edit["snapshot"],
        "afterEditContent": after_edit["skill"]["content"],
        "afterWrite": after_write["snapshot"],
        "afterWriteContent": after_write["skill"]["content"],
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn observed_skill_mutation_without_watch_native_and_split() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 required at {}", node.display());
    let temp = tempfile::tempdir()?;
    let (work, config) = observed_fixture(temp.path())?;

    // Native root skill-filesystem with watch:false.
    let native_home = temp.path().join("obs-native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("obs-native-requests.jsonl");
    let (native_overlay, native_rules) = generate_observed_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        &config,
        &work,
        "obs-skill-native.patch.yml",
    )?;
    let native_root = temp.path().join("obs-native-interop");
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
        .insert("AIOS_DSH_MOCK_SKILL_RULES".into(), native_rules.to_string());
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let native_sequence = run_observed_mutation_sequence(&native_worker, &work).await?;
    dispose_agents(&native_worker).await?;
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    native_guard.0.clear();
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    // Split root skill-filesystem in A with watch:false, B native tool-fs/fs events.
    reset_observed_project_skill(&work)?;
    let split_home = temp.path().join("obs-split-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("obs-split-requests.jsonl");
    let (split_overlay, split_rules) = generate_observed_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        &config,
        &work,
        "obs-skill-split.patch.yml",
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
        .insert("AIOS_DSH_MOCK_SKILL_RULES".into(), split_rules.to_string());
    let split_root = temp.path().join("obs-split-interop");
    let host = DshHost::start_component_configured(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::SkillFilesystem,
        config.clone(),
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let stale_provider = host.provider_handle().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_skill_split_mount(&host.describe_plugin().await?, &config);

    let b_initial = host.describe_provider().await?;
    assert_eq!(
        b_initial["calls"]["dsh.skills.provider.registerProvider"],
        1
    );
    assert_eq!(b_initial["calls"]["dsh.fs.events.subscribeObserved"], 1);
    assert_eq!(b_initial["nativeRegistrations"], 2);
    let a_initial = host.describe_plugin().await?;
    assert_eq!(a_initial["mirror"]["callerRegistrations"], 2);
    assert_eq!(a_initial["mirror"]["callerRegistrationOwners"], 1);

    let split_sequence =
        run_observed_mutation_sequence(&host.provider_handle().await, &work).await?;
    assert_eq!(
        split_sequence, native_sequence,
        "native and split watch:false skill catalog/body snapshots must match"
    );

    // Provider invalidation forced re-discovery on B through mirrored fs.listDir
    // rather than serving the cached catalog revision.
    let list_calls_after_sequence = host.describe_provider().await?["calls"]["dsh.fs.listDir"]
        .as_u64()
        .unwrap_or(0);
    assert!(list_calls_after_sequence >= 2);

    // Out-of-contract and forged listener calls are denied without changing
    // the one provider + one observed-subscription registrations.
    for (service, method, args) in [
        (
            "dsh.fs.events",
            "subscribeObserved",
            json!([{ "$aiosRef": {
                "kind": "callback", "owner": first_provider.id,
                "ownerEpoch": first_provider.epoch + 10, "token": "stale-observed", "sync": true
            } }]),
        ),
        ("dsh.fs.mutations", "writeText", json!([{}, "x"])),
    ] {
        let error = host
            .plugin_handle()
            .call(
                service,
                "1",
                method,
                json!({ "args": args }),
                CallOptions::default(),
            )
            .await
            .expect_err("unauthorized observed subscription or fs mutation must be denied");
        assert!(matches!(
            error.code(),
            "permission_denied" | "binding_retired" | "worker_stopped"
        ));
    }
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);

    // Unmount disposes A caller registration and B's real fs/observed listener.
    let (a_refs_pre, b_refs_pre) = mirror_references(&host).await?;
    host.unmount_plugin().await?;
    let a_unmounted = host.describe_plugin().await?;
    assert!(mounts(&a_unmounted).is_empty());
    assert_eq!(a_unmounted["mirror"]["callerRegistrations"], 0);
    assert_eq!(a_unmounted["mirror"]["callerRegistrationOwners"], 0);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
    let b_refs_after_first_unmount = host.describe_provider().await?["references"].clone();
    let a_refs_after_first_unmount = a_unmounted["mirror"]["references"].clone();
    for key in [
        "localSignals",
        "remoteSignals",
        "localReferences",
        "remoteReferences",
    ] {
        assert!(
            a_refs_after_first_unmount[key].as_u64().unwrap_or(0)
                <= a_refs_pre[key].as_u64().unwrap_or(0)
        );
        assert!(
            b_refs_after_first_unmount[key].as_u64().unwrap_or(0)
                <= b_refs_pre[key].as_u64().unwrap_or(0)
        );
    }
    let quiet_before = skills_snapshot(
        &host.provider_handle().await,
        &work,
        Some("observed-skill-session"),
    )
    .await?;
    std::fs::write(
        work.join(".dsh/skills").join(ALPHA_SKILL).join("SKILL.md"),
        skill_markdown("Post-unmount observed 9A11", "POST_UNMOUNT_OBSERVED_BODY"),
    )?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let quiet_after = skills_snapshot(
        &host.provider_handle().await,
        &work,
        Some("observed-skill-session"),
    )
    .await?;
    assert_eq!(quiet_after["skillsChanges"], quiet_before["skillsChanges"]);

    // Remount re-subscribes exactly once, then explicit unmount converges to 0.
    let remounted = host.mount_plugin().await?;
    assert_eq!(remounted["fiberState"], 2);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        2
    );
    assert_eq!(
        host.describe_provider().await?["calls"]["dsh.fs.events.subscribeObserved"],
        2
    );
    assert_observed_skill_snapshot(
        &skills_snapshot_with_body(
            &host.provider_handle().await,
            &work,
            "observed-skill-session",
        )
        .await?,
        "Post-unmount observed 9A11",
        "POST_UNMOUNT_OBSERVED_BODY",
        OBS_WRITE_BODY,
    )?;
    host.unmount_plugin().await?;
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        0
    );
    // Repeated remount/unmount must not accumulate observed listeners or pin
    // execution handles / retain failed or pending releases per cycle.
    for _ in 0..2 {
        host.mount_plugin().await?;
        assert_eq!(host.describe_provider().await?["nativeRegistrations"], 2);
        assert_eq!(
            host.describe_plugin().await?["mirror"]["callerRegistrations"],
            2
        );
        host.unmount_plugin().await?;
        assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
        assert_eq!(
            host.describe_plugin().await?["mirror"]["callerRegistrations"],
            0
        );
        host.drain_mirror_releases().await?;
        let (a_cycle_refs, b_cycle_refs) = mirror_references(&host).await?;
        for mirror_refs in [a_cycle_refs, b_cycle_refs] {
            for key in ["pinnedRemoteHandles", "pendingReleases", "failedReleases"] {
                assert_eq!(
                    mirror_refs[key],
                    json!(0),
                    "{key} must stay zero: {mirror_refs}"
                );
            }
        }
    }
    assert_eq!(
        host.describe_provider().await?["calls"]["dsh.fs.events.subscribeObserved"],
        4
    );

    // Stale B epoch cannot invoke any dsh.fs.events method.
    let stale = stale_provider
        .call(
            "dsh.fs.events",
            "1",
            "subscribeObserved",
            json!({ "args": [null] }),
            CallOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale.code(),
        "binding_retired" | "worker_stopped" | "permission_denied" | "dependency_unavailable"
    ));

    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&first_provider.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_split_and_restarted_skill_filesystem() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = fixture_work(temp.path())?;
    let config = explicit_skill_config(temp.path())?;
    let unused_requests = temp.path().join("unused-real-requests.jsonl");

    let native_home = temp.path().join("real-native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        true,
        &config,
        true,
        "real-skill-native.patch.yml",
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
    let prompt = "Call the skill tool exactly once with name \"alpha-skill\". After receiving its full instructions, reply exactly AIOS_WEB_REAL_SKILL_DONE and nothing else.";
    let native = run_agent(
        &native_worker,
        run_payload("real-native-skill", prompt, &work, true),
    )
    .await?;
    assert_common_skill_envelope(&native);
    let native_events = native["events"].as_array().unwrap();
    let native_results = events_of_kind(native_events, "tool/result");
    assert_eq!(native_results.len(), 1);
    assert_ne!(native_results[0]["data"]["message"]["isError"], true);
    assert!(result_text(native_results[0]).contains("ALPHA_BODY_MARKER_0A71"));
    assert!(assistant_text(native_events).contains(REAL_FINAL_TEXT));
    dispose_agents(&native_worker).await?;
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(&native_id).exists());

    let split_overlay = generate_web_overlay(
        temp.path(),
        &dsh_root,
        false,
        &config,
        true,
        "real-skill-split.patch.yml",
    )?;
    assert!(!std::fs::read_to_string(&split_overlay)?.contains("mock-llm"));
    let split_home = temp.path().join("real-split-home");
    std::fs::create_dir(&split_home)?;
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
        SplitComponent::SkillFilesystem,
        config.clone(),
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_skill_split_mount(&host.describe_plugin().await?, &config);

    let first = run_agent(
        &host.provider_handle().await,
        run_payload("real-split-skill-first", prompt, &work, true),
    )
    .await?;
    assert_common_skill_envelope(&first);
    let first_events = first["events"].as_array().unwrap();
    assert!(
        result_text(events_of_kind(first_events, "tool/result")[0])
            .contains("ALPHA_BODY_MARKER_0A71")
    );
    assert!(assistant_text(first_events).contains(REAL_FINAL_TEXT));

    host.stop_provider().await?;
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert_skill_split_mount(&wait_fiber_state(&host, 2).await?, &config);

    let after = run_agent(
        &host.provider_handle().await,
        run_payload("real-split-skill-after-restart", prompt, &work, true),
    )
    .await?;
    assert_common_skill_envelope(&after);
    let after_events = after["events"].as_array().unwrap();
    assert!(
        result_text(events_of_kind(after_events, "tool/result")[0])
            .contains("ALPHA_BODY_MARKER_0A71")
    );
    assert!(assistant_text(after_events).contains(REAL_FINAL_TEXT));

    dispose_agents(&host.provider_handle().await).await?;
    host.unmount_plugin().await?;
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
    host.stop_provider().await?;
    let restarted_pid = restarted.pid;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted_pid));
    Ok(())
}
