//! Offline phase-1 text write/edit/apply_patch parity with official observation policy.

#[allow(dead_code)]
#[path = "common/mod.rs"]
mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use common::{SdkClient, TestResult, assistant_text, tool_events};
use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshHost, ProviderWorkerOptions, SplitComponent, default_dsh_root, default_tool_fs_config,
    plugin_worker_spec, provider_worker_spec,
};
use unified_adapter_interop::CallOptions;

const SESSION_ID: &str = "session-tool-fs-phase1";
const FINAL_TEXT: &str = "AIOS_TOOL_FS_PHASE1_FINAL";

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn node_24() -> PathBuf {
    std::env::var_os("AIOS_NODE").map_or_else(
        || PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node"),
        Into::into,
    )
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

fn patch_operations() -> String {
    [
        "*** Begin Patch",
        "*** Add File: p_added.txt",
        "+added-content",
        "*** Update File: p_update.txt",
        "@@",
        "-before-update",
        "+after-update",
        "*** Delete File: p_delete.txt",
        "*** Update File: p_move.txt",
        "*** Move to: p_moved.txt",
        "@@",
        "-move-one",
        "+move-two",
        "*** End Patch",
    ]
    .join("\n")
}

fn patch_mismatch() -> String {
    [
        "*** Begin Patch",
        "*** Update File: pm_a.txt",
        "@@",
        "-pm-a-original",
        "+pm-a-changed",
        "*** Update File: pm_b.txt",
        "@@",
        "-WRONG-CONTEXT",
        "+should-not-land",
        "*** End Patch",
    ]
    .join("\n")
}

fn patch_stale() -> String {
    [
        "*** Begin Patch",
        "*** Update File: stale_patch.txt",
        "@@",
        "-patch-original",
        "+patch-attempted",
        "*** End Patch",
    ]
    .join("\n")
}

fn call(name: &str, arguments: Value) -> Value {
    json!({ "name": name, "arguments": arguments })
}

fn rules() -> Value {
    json!([
        {
            "when": "CASE_00_WARM",
            "calls": [call("read", json!({ "file_path": "warm.txt" }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_01_WRITE_UNREAD",
            "calls": [call("write", json!({
                "file_path": "unread_existing.txt",
                "content": "must-not-overwrite\n",
            }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_02_READ_WRITE",
            "calls": [
                call("read", json!({ "file_path": "rw.txt" })),
                call("write", json!({ "file_path": "rw.txt", "content": "after-read-write\n" })),
            ],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_03_EDIT_UNREAD",
            "calls": [call("edit", json!({
                "file_path": "edit_unread.txt",
                "old_string": "edit original",
                "new_string": "must-not-edit",
            }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_04_READ_EDIT",
            "calls": [
                call("read", json!({ "file_path": "edit_read.txt" })),
                call("edit", json!({
                    "file_path": "edit_read.txt",
                    "old_string": "beta",
                    "new_string": "BETA",
                })),
            ],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_05_PATCH_OPS",
            "calls": [
                call("read", json!({ "file_path": "p_update.txt" })),
                call("read", json!({ "file_path": "p_delete.txt" })),
                call("read", json!({ "file_path": "p_move.txt" })),
                call("apply_patch", json!({ "input": patch_operations() })),
            ],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_06_WRITE_STALE",
            "calls": [
                call("read", json!({ "file_path": "stale_write.txt" })),
                call("bash", json!({
                    "command": "sleep 0.05; printf 'external-stale-write-longer\\n' > stale_write.txt",
                })),
                call("write", json!({ "file_path": "stale_write.txt", "content": "stale-attempt\n" })),
            ],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_07_PATCH_MISMATCH",
            "calls": [
                call("read", json!({ "file_path": "pm_a.txt" })),
                call("read", json!({ "file_path": "pm_b.txt" })),
                call("apply_patch", json!({ "input": patch_mismatch() })),
            ],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_08_PATCH_STALE",
            "calls": [
                call("read", json!({ "file_path": "stale_patch.txt" })),
                call("bash", json!({
                    "command": "sleep 0.05; printf 'external-stale-patch-longer\\n' > stale_patch.txt",
                })),
                call("apply_patch", json!({ "input": patch_stale() })),
            ],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_09_OBSERVER_THROW",
            "calls": [call("read", json!({ "file_path": "observer_throw.txt" }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_BARE_WRITE",
            "calls": [call("write", json!({
                "file_path": "bare_new.txt",
                "content": "bare-write\n",
            }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_BARE_PATCH",
            "calls": [call("apply_patch", json!({ "input": ([
                "*** Begin Patch",
                "*** Add File: bare_patch_added.txt",
                "+bare-added",
                "*** Update File: bare_patch_base.txt",
                "@@",
                "-bare-base",
                "+bare-after",
                "*** End Patch"
            ].join("\n")) }))],
            "finalText": FINAL_TEXT,
        }
    ])
}

fn write_fixture_files(work: &Path) -> TestResult<()> {
    let files = [
        ("warm.txt", "warm\n"),
        ("unread_existing.txt", "original unread\n"),
        ("rw.txt", "write before\n"),
        ("edit_unread.txt", "edit original\n"),
        ("edit_read.txt", "alpha\nbeta\n"),
        ("p_update.txt", "before-update\n"),
        ("p_delete.txt", "delete-me\n"),
        ("p_move.txt", "move-one\n"),
        ("stale_write.txt", "stale original\n"),
        ("stale_patch.txt", "patch-original\n"),
        ("pm_a.txt", "pm-a-original\n"),
        ("pm_b.txt", "pm-b-original\n"),
        ("observer_throw.txt", "observe me\n"),
        ("bare_patch_base.txt", "bare-base\n"),
    ];
    for (name, content) in files {
        fs::write(work.join(name), content)?;
    }
    Ok(())
}

fn overlay_yaml(split: bool) -> String {
    overlay_yaml_with_policy(split, true)
}

fn overlay_yaml_with_policy(split: bool, with_policy: bool) -> String {
    let component = if split {
        "- id: tool-fs\n  disabled: true\n".to_owned()
    } else {
        "- id: tool-fs\n  config:\n    read: true\n    readImage: false\n    write: true\n    edit: true\n    applyPatch: true\n"
            .to_owned()
    };
    let policy = if with_policy {
        "    - id: fs-observation-policy\n      name: '@deepseek-ai/dsh-fs-observation-policy'\n"
    } else {
        ""
    };
    let standin = if split {
        format!(
            "    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
            manifest_path("node/standin-plugin.mjs").display()
        )
    } else {
        String::new()
    };
    format!(
        "{component}- id: tool-registry-native\n  config:\n    allow: [read, write, edit, apply_patch, bash]\n- insert:\n{standin}{policy}    - id: fs-event-probe\n      name: '{}'\n      config:\n        logFile: !!js process.env.AIOS_DSH_FS_EVENT_LOG\n        throwFlagFile: !!js process.env.AIOS_DSH_FS_THROW_FLAG\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          rules: !!js JSON.parse(process.env.AIOS_DSH_TOOL_FS_RULES)\n          finalText: '{FINAL_TEXT}'\n",
        manifest_path("tests/fixtures/fs-event-probe.mjs").display(),
        manifest_path("tests/fixtures/mock-llm.mjs").display(),
    )
}

struct CaseOutput {
    traces: Vec<Vec<Value>>,
}

async fn run_cases(
    sdk: &mut SdkClient,
    work: &Path,
    log_file: &Path,
    flag_file: &Path,
    warm: bool,
) -> TestResult<CaseOutput> {
    if warm {
        sdk.run_turn(SESSION_ID, "CASE_00_WARM").await?;
        fs::write(log_file, "")?;
    }
    let cases: Vec<(&str, Vec<bool>, &str)> = vec![
        ("CASE_01_WRITE_UNREAD", vec![true], "not been read"),
        ("CASE_02_READ_WRITE", vec![false, false], ""),
        ("CASE_03_EDIT_UNREAD", vec![true], "not been read"),
        ("CASE_04_READ_EDIT", vec![false, false], ""),
        ("CASE_05_PATCH_OPS", vec![false, false, false, false], ""),
        (
            "CASE_06_WRITE_STALE",
            vec![false, false, true],
            "FS_STALE_VERSION",
        ),
        (
            "CASE_07_PATCH_MISMATCH",
            vec![false, false, true],
            "Patch rejected",
        ),
        (
            "CASE_08_PATCH_STALE",
            vec![false, false, true],
            "FS_STALE_VERSION",
        ),
        ("CASE_09_OBSERVER_THROW", vec![true], ""),
    ];
    let mut traces = Vec::new();
    for (key, expected_errors, message_part) in &cases {
        let offset = fs::metadata(log_file)?.len();
        if *key == "CASE_09_OBSERVER_THROW" {
            fs::write(flag_file, "observer_throw.txt")?;
        }
        let notifications = sdk.run_turn(SESSION_ID, &format!("Run {key} now.")).await?;
        if *key == "CASE_09_OBSERVER_THROW" {
            let _ = fs::remove_file(flag_file);
        }
        assert!(
            assistant_text(&notifications).contains(FINAL_TEXT),
            "{key} final text: {notifications:?}"
        );
        let results = tool_events(&notifications, "tool/result");
        assert_eq!(
            results.len(),
            expected_errors.len(),
            "{key} results: {results:?}"
        );
        for (index, expected) in expected_errors.iter().enumerate() {
            let is_error = results[index]["data"]["message"]["isError"] == true
                || !results[index]["data"]["error"].is_null();
            assert_eq!(is_error, *expected, "{key} result {index}: {results:?}");
        }
        if !message_part.is_empty() {
            let failed = results.last().unwrap().to_string();
            assert!(
                failed.contains(message_part),
                "{key} diagnostic missing {message_part}: {failed}"
            );
            if *key == "CASE_06_WRITE_STALE" || *key == "CASE_08_PATCH_STALE" {
                assert!(
                    failed.contains("re-read"),
                    "{key} missing re-read remedy: {failed}"
                );
            }
            if *key == "CASE_07_PATCH_MISMATCH" {
                assert!(
                    failed.contains("Patch rejected"),
                    "missing pre-commit rejection: {failed}"
                );
            }
        }
        let all = fs::read(log_file)?;
        let mut entries: Vec<Value> = std::str::from_utf8(&all[offset as usize..])?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<_>, _>>()?;
        for entry in &mut entries {
            if let Some(path) = entry["path"].as_str() {
                entry["path"] = json!(path.replacen(work.to_str().unwrap(), "$WORK", 1));
            }
        }
        traces.push(entries);
    }
    Ok(CaseOutput { traces })
}
fn intent_sequence(entries: &[Value]) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| entry["type"] == "intent-start")
        .map(|entry| entry["event"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn observed_entries(entries: &[Value]) -> Vec<&Value> {
    entries
        .iter()
        .filter(|entry| entry["type"] == "observed")
        .collect()
}

fn assert_suite_semantics(work: &Path, output: &CaseOutput) -> TestResult<()> {
    let t = &output.traces;
    assert_eq!(t.len(), 9);

    assert_eq!(intent_sequence(&t[0]), ["write-intent"]);
    assert_eq!(
        t[0].iter().filter(|e| e["type"] == "intent-return").count(),
        1
    );
    assert_eq!(
        t[0].iter().find(|e| e["type"] == "intent-return").unwrap()["outcome"],
        json!({"kind":"createIfAbsent","hasVersion":false})
    );
    assert!(observed_entries(&t[0]).is_empty());
    assert_eq!(
        fs::read_to_string(work.join("unread_existing.txt"))?,
        "original unread\n"
    );

    assert_eq!(observed_entries(&t[1]).len(), 2);
    assert_eq!(
        t[1].iter()
            .filter(|e| e["type"] == "intent-return" && e["event"] == "write-intent")
            .count(),
        1
    );
    assert_eq!(
        fs::read_to_string(work.join("rw.txt"))?,
        "after-read-write\n"
    );

    assert_eq!(
        t[2].iter()
            .filter(|e| e["type"] == "intent-throw" && e["code"] == "FS_NOT_OBSERVED")
            .count(),
        1
    );
    assert!(observed_entries(&t[2]).is_empty());
    assert_eq!(
        fs::read_to_string(work.join("edit_unread.txt"))?,
        "edit original\n"
    );

    assert_eq!(observed_entries(&t[3]).len(), 2);
    assert_eq!(
        fs::read_to_string(work.join("edit_read.txt"))?,
        "alpha\nBETA\n"
    );

    let patch_observed = observed_entries(&t[4]);
    assert_eq!(
        patch_observed.len(),
        8,
        "patch observed events: {patch_observed:?}"
    );
    let observed_summary: Vec<_> = patch_observed
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap(),
                e["path"]
                    .as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    assert_eq!(
        observed_summary,
        [
            ("present", "p_update.txt".into()),
            ("present", "p_delete.txt".into()),
            ("present", "p_move.txt".into()),
            ("present", "p_added.txt".into()),
            ("present", "p_update.txt".into()),
            ("absent", "p_delete.txt".into()),
            ("present", "p_moved.txt".into()),
            ("absent", "p_move.txt".into()),
        ]
    );
    assert_eq!(
        intent_sequence(&t[4]),
        [
            "write-intent",
            "edit-intent",
            "delete-intent",
            "edit-intent",
            "write-intent",
            "write-intent",
            "edit-intent",
            "delete-intent",
            "edit-intent",
            "write-intent",
        ]
    );
    assert_eq!(
        fs::read_to_string(work.join("p_added.txt"))?,
        "added-content\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("p_update.txt"))?,
        "after-update\n"
    );
    assert!(!work.join("p_delete.txt").exists());
    assert!(!work.join("p_move.txt").exists());
    assert_eq!(fs::read_to_string(work.join("p_moved.txt"))?, "move-two\n");

    assert_eq!(
        fs::read_to_string(work.join("stale_write.txt"))?,
        "external-stale-write-longer\n"
    );
    assert_eq!(intent_sequence(&t[5]), ["write-intent"]);
    assert_eq!(
        fs::read_to_string(work.join("pm_a.txt"))?,
        "pm-a-original\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("pm_b.txt"))?,
        "pm-b-original\n"
    );
    assert_eq!(observed_entries(&t[6]).len(), 2);
    assert_eq!(
        fs::read_to_string(work.join("stale_patch.txt"))?,
        "external-stale-patch-longer\n"
    );
    assert_eq!(observed_entries(&t[8]).len(), 1);
    assert_eq!(observed_entries(&t[8])[0]["throws"], true);
    Ok(())
}

fn assert_visible_text_tools(description: &Value, present: bool) {
    let tools = description["visibleTools"]
        .as_array()
        .expect("visibleTools array");
    for name in ["read", "write", "edit", "apply_patch"] {
        assert_eq!(
            tools.iter().any(|tool| tool == name),
            present,
            "tool {name} visibility mismatch in {tools:?}"
        );
    }
}

async fn shutdown_native(mut sdk: SdkClient, mut child: tokio::process::Child) -> TestResult<()> {
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), child.wait()).await??;
    Ok(())
}

async fn shutdown_split(host: DshHost, mut sdk: SdkClient, root: &Path) -> TestResult<()> {
    let plugin = host.plugin_worker();
    let provider = host.provider_worker().await;
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(provider.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider.pid));
    assert!(!root.join(&plugin.id).exists());
    assert!(!root.join(&provider.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_text_mutations_policy_parity_and_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    assert!(node.exists(), "Node 24 required: {}", node.display());
    assert!(cli.exists(), "DSH 0.3.0-rc.4 required");

    let temp = tempfile::tempdir()?;
    let rules_json = serde_json::to_string(&rules())?;

    // Native baseline: official tool-fs and official fs-observation-policy in B.
    let native_work = temp.path().join("native-work");
    let native_home = temp.path().join("native-home");
    fs::create_dir(&native_work)?;
    fs::create_dir(&native_home)?;
    write_fixture_files(&native_work)?;
    let native_overlay = temp.path().join("native.patch.yml");
    fs::write(&native_overlay, overlay_yaml(false))?;
    let native_log = temp.path().join("native-events.jsonl");
    fs::write(&native_log, "")?;
    let native_flag = temp.path().join("native-throw.flag");
    let mut native_child = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay)
        .current_dir(&native_work)
        .env("DSH_HOME", &native_home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DEEPSEEK_API_KEY", "unified-adapter-m0-not-a-credential")
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH phase1 fixture")
        .env(
            "AIOS_DSH_MOCK_REQUESTS_FILE",
            temp.path().join("native-requests.jsonl"),
        )
        .env("AIOS_DSH_TOOL_FS_RULES", &rules_json)
        .env("AIOS_DSH_FS_EVENT_LOG", &native_log)
        .env("AIOS_DSH_FS_THROW_FLAG", &native_flag)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut native_sdk = SdkClient::new(
        native_child.stdin.take().unwrap(),
        native_child.stdout.take().unwrap(),
    );
    native_sdk.initialize(&native_work).await?;
    let native_out = run_cases(
        &mut native_sdk,
        &native_work,
        &native_log,
        &native_flag,
        true,
    )
    .await?;
    assert_suite_semantics(&native_work, &native_out)?;
    shutdown_native(native_sdk, native_child).await?;

    // Root seam split: original A tool-fs plus only mirror proxies; policy stays native in B.
    let split_work = temp.path().join("split-work");
    let split_home = temp.path().join("split-home");
    let interop_root = temp.path().join("interop");
    fs::create_dir(&split_work)?;
    fs::create_dir(&split_home)?;
    write_fixture_files(&split_work)?;
    let split_overlay = temp.path().join("split.patch.yml");
    fs::write(&split_overlay, overlay_yaml(true))?;
    let split_log = temp.path().join("split-events.jsonl");
    fs::write(&split_log, "")?;
    let split_flag = temp.path().join("split-throw.flag");
    let requests_file = temp.path().join("split-requests.jsonl");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &split_overlay,
        dsh_home: &split_home,
        cwd: &split_work,
        read_path: &split_work,
        requests_file: &requests_file,
        final_text: FINAL_TEXT,
    });
    provider
        .env
        .insert("AIOS_DSH_TOOL_FS_RULES".into(), rules_json);
    provider.env.insert(
        "AIOS_DSH_FS_EVENT_LOG".into(),
        split_log.display().to_string(),
    );
    provider.env.insert(
        "AIOS_DSH_FS_THROW_FLAG".into(),
        split_flag.display().to_string(),
    );

    let host = DshHost::start_component_configured(
        &interop_root,
        plugin_worker_spec(
            &node,
            &manifest_path("node/worker.mjs"),
            &split_work,
            &dsh_root,
        ),
        provider,
        SplitComponent::ToolFs,
        default_tool_fs_config(),
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    assert!(process_alive(plugin.pid) && process_alive(provider_snapshot.pid));
    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    let mount = &description["mounts"][0];
    assert_eq!(mount["module"], "@deepseek-ai/dsh-tool-fs");
    assert_eq!(mount["config"], default_tool_fs_config());
    assert_eq!(mount["fiberState"], 2);
    let mut services: Vec<_> = mount["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    services.sort_unstable();
    assert_eq!(
        services,
        [
            "dsh.attachments",
            "dsh.fs",
            "dsh.fs.bytes",
            "dsh.fs.events",
            "dsh.fs.mutations",
            "dsh.fs.stream",
            "dsh.llm",
            "dsh.systemPrompt",
            "dsh.tools",
            "dsh.workingDirectory"
        ]
    );
    let mounted_provider = host.describe_provider().await?;
    assert_visible_text_tools(&mounted_provider, true);
    assert_eq!(mounted_provider["nativeRegistrations"], json!(4));
    assert_eq!(description["mirror"]["callerRegistrations"], json!(4));

    let handle = host.plugin_handle();
    for (service, method) in [
        ("dsh.fs", "streamText"),
        ("dsh.fs", "readBytes"),
        ("dsh.fs", "writeText"),
        ("dsh.fs", "editText"),
        ("dsh.fs", "patchText"),
        ("dsh.fs", "deleteFile"),
        ("dsh.fs", "moveFile"),
    ] {
        let error = handle
            .call(
                service,
                "1",
                method,
                json!({ "args": [{}] }),
                CallOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.code(),
            "permission_denied",
            "{service}.{method}: {error:?}"
        );
    }

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut split_sdk = SdkClient::new(stdin, stdout);
    split_sdk.initialize(&split_work).await?;
    split_sdk.run_turn(SESSION_ID, "CASE_00_WARM").await?;
    host.drain_mirror_releases().await?;
    let warm_a = host.describe_plugin().await?["mirror"]["references"].clone();
    let warm_b = host.describe_provider().await?["references"].clone();

    let split_out = run_cases(&mut split_sdk, &split_work, &split_log, &split_flag, false).await?;
    assert_suite_semantics(&split_work, &split_out)?;
    assert_eq!(
        split_out.traces, native_out.traces,
        "native and split fs event/intent traces differ"
    );

    host.drain_mirror_releases().await?;
    let after_a = host.describe_plugin().await?;
    let after_b = host.describe_provider().await?;
    assert_eq!(
        after_a["mirror"]["references"], warm_a,
        "A references after drain"
    );
    assert_eq!(after_b["references"], warm_b, "B references after drain");
    for (service, key) in [
        ("dsh.fs.mutations", "writeText"),
        ("dsh.fs.mutations", "editText"),
        ("dsh.fs.mutations", "patchText"),
        ("dsh.fs.mutations", "deleteFile"),
        ("dsh.fs.mutations", "moveFile"),
        ("dsh.fs.events", "observed"),
        ("dsh.fs.events", "writeIntent"),
        ("dsh.fs.events", "editIntent"),
        ("dsh.fs.events", "deleteIntent"),
    ] {
        assert!(
            after_b["calls"][format!("{service}.{key}")]
                .as_u64()
                .unwrap_or(0)
                > 0,
            "missing remote call {service}.{key}"
        );
    }

    host.unmount_plugin().await?;
    assert_eq!(
        host.describe_plugin().await?["mounts"]
            .as_array()
            .map_or(0, Vec::len),
        0
    );
    let unmounted_provider = host.describe_provider().await?;
    assert_visible_text_tools(&unmounted_provider, false);
    assert_eq!(unmounted_provider["nativeRegistrations"], json!(0));
    assert_eq!(
        host.describe_plugin().await?["mirror"]["callerRegistrations"],
        json!(0)
    );
    assert!(process_alive(plugin.pid) && process_alive(provider_snapshot.pid));

    shutdown_split(host, split_sdk, &interop_root).await?;
    Ok(())
}

async fn run_bare_cases(
    sdk: &mut SdkClient,
    work: &Path,
    log_file: &Path,
) -> TestResult<Vec<Vec<Value>>> {
    let mut traces = Vec::new();
    for key in ["CASE_BARE_WRITE", "CASE_BARE_PATCH"] {
        let offset = fs::metadata(log_file)?.len();
        let notifications = sdk.run_turn(SESSION_ID, &format!("Run {key} now.")).await?;
        assert!(assistant_text(&notifications).contains(FINAL_TEXT));
        let results = tool_events(&notifications, "tool/result");
        assert_eq!(results.len(), 1, "{key}: {results:?}");
        assert_ne!(
            results[0]["data"]["message"]["isError"], true,
            "{key}: {results:?}"
        );
        assert!(results[0]["data"]["error"].is_null(), "{key}: {results:?}");
        let all = fs::read(log_file)?;
        let mut entries: Vec<Value> = std::str::from_utf8(&all[offset as usize..])?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<_>, _>>()?;
        for entry in &mut entries {
            if let Some(path) = entry["path"].as_str() {
                entry["path"] = json!(path.replacen(work.to_str().unwrap(), "$WORK", 1));
            }
        }
        traces.push(entries);
    }

    assert_eq!(traces.len(), 2);
    assert_eq!(intent_sequence(&traces[0]), ["write-intent"]);
    assert_eq!(
        intent_sequence(&traces[1]),
        ["write-intent", "edit-intent", "write-intent", "edit-intent"]
    );
    for trace in &traces {
        let returns: Vec<_> = trace
            .iter()
            .filter(|entry| entry["type"] == "intent-return")
            .collect();
        assert!(!returns.is_empty());
        for outcome in returns {
            assert_eq!(
                outcome["outcome"],
                json!({ "kind": "undefined" }),
                "bare intent outcome: {outcome}"
            );
        }
        assert!(
            trace
                .iter()
                .all(|entry| entry["outcome"]["kind"] != json!("null"))
        );
    }
    assert_eq!(observed_entries(&traces[0]).len(), 1);
    assert_eq!(observed_entries(&traces[1]).len(), 2);
    assert_eq!(
        fs::read_to_string(work.join("bare_new.txt"))?,
        "bare-write\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("bare_patch_added.txt"))?,
        "bare-added\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("bare_patch_base.txt"))?,
        "bare-after\n"
    );
    Ok(traces)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bare_text_write_and_patch_without_policy_preserve_undefined() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let rules_json = serde_json::to_string(&rules())?;

    let native_work = temp.path().join("bare-native-work");
    let native_home = temp.path().join("bare-native-home");
    fs::create_dir(&native_work)?;
    fs::create_dir(&native_home)?;
    write_fixture_files(&native_work)?;
    let native_overlay = temp.path().join("bare-native.patch.yml");
    fs::write(&native_overlay, overlay_yaml_with_policy(false, false))?;
    let native_log = temp.path().join("bare-native-events.jsonl");
    fs::write(&native_log, "")?;
    let mut native_child = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay)
        .current_dir(&native_work)
        .env("DSH_HOME", &native_home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DEEPSEEK_API_KEY", "unified-adapter-m0-not-a-credential")
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH bare phase1 fixture")
        .env(
            "AIOS_DSH_MOCK_REQUESTS_FILE",
            temp.path().join("bare-native-requests.jsonl"),
        )
        .env("AIOS_DSH_TOOL_FS_RULES", &rules_json)
        .env("AIOS_DSH_FS_EVENT_LOG", &native_log)
        .env(
            "AIOS_DSH_FS_THROW_FLAG",
            temp.path().join("bare-native-throw.flag"),
        )
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut native_sdk = SdkClient::new(
        native_child.stdin.take().unwrap(),
        native_child.stdout.take().unwrap(),
    );
    native_sdk.initialize(&native_work).await?;
    let native_traces = run_bare_cases(&mut native_sdk, &native_work, &native_log).await?;
    shutdown_native(native_sdk, native_child).await?;

    let split_work = temp.path().join("bare-split-work");
    let split_home = temp.path().join("bare-split-home");
    let interop_root = temp.path().join("bare-interop");
    fs::create_dir(&split_work)?;
    fs::create_dir(&split_home)?;
    write_fixture_files(&split_work)?;
    let split_overlay = temp.path().join("bare-split.patch.yml");
    fs::write(&split_overlay, overlay_yaml_with_policy(true, false))?;
    let split_log = temp.path().join("bare-split-events.jsonl");
    fs::write(&split_log, "")?;
    let requests_file = temp.path().join("bare-split-requests.jsonl");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &split_overlay,
        dsh_home: &split_home,
        cwd: &split_work,
        read_path: &split_work,
        requests_file: &requests_file,
        final_text: FINAL_TEXT,
    });
    provider
        .env
        .insert("AIOS_DSH_TOOL_FS_RULES".into(), rules_json);
    provider.env.insert(
        "AIOS_DSH_FS_EVENT_LOG".into(),
        split_log.display().to_string(),
    );
    provider.env.insert(
        "AIOS_DSH_FS_THROW_FLAG".into(),
        temp.path()
            .join("bare-split-throw.flag")
            .display()
            .to_string(),
    );

    let host = DshHost::start_component(
        &interop_root,
        plugin_worker_spec(
            &node,
            &manifest_path("node/worker.mjs"),
            &split_work,
            &dsh_root,
        ),
        provider,
        SplitComponent::ToolFs,
    )
    .await?;
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut split_sdk = SdkClient::new(stdin, stdout);
    split_sdk.initialize(&split_work).await?;
    let split_traces = run_bare_cases(&mut split_sdk, &split_work, &split_log).await?;
    assert_eq!(
        split_traces, native_traces,
        "bare no-policy native/split traces differ"
    );

    let provider_description = host.describe_provider().await?;
    assert!(
        provider_description["calls"]["dsh.fs.mutations.writeText"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(
        provider_description["calls"]["dsh.fs.mutations.patchText"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(provider_description["calls"]["dsh.fs.writeText"].is_null());
    shutdown_split(host, split_sdk, &interop_root).await?;
    Ok(())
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

const REAL_MUTATION_FINAL: &str = "AIOS_TOOL_FS_REAL_PHASE1_DONE_9C4E2B";

fn write_real_mutation_overlays(directory: &Path) -> TestResult<(PathBuf, PathBuf)> {
    let native_overlay = directory.join("real-mutation-native.patch.yml");
    fs::write(
        &native_overlay,
        "- id: tool-fs\n  config:\n    read: true\n    readImage: false\n    write: true\n    edit: true\n    applyPatch: true\n- id: tool-registry-native\n  config:\n    allow: [read, write, edit, apply_patch]\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n- insert:\n    - id: fs-observation-policy\n      name: '@deepseek-ai/dsh-fs-observation-policy'\n",
    )?;

    let standin = manifest_path("node/standin-plugin.mjs");
    let split_overlay = directory.join("real-mutation-split.patch.yml");
    fs::write(
        &split_overlay,
        format!(
            "- id: tool-fs\n  disabled: true\n- id: tool-registry-native\n  config:\n    allow: [read, write, edit, apply_patch]\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n- insert:\n    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n    - id: fs-observation-policy\n      name: '@deepseek-ai/dsh-fs-observation-policy'\n",
            standin.display()
        ),
    )?;
    Ok((native_overlay, split_overlay))
}

struct LiveMutationPlan {
    file_name: String,
    initial_marker: String,
    edited_marker: String,
    final_marker: String,
    final_content: String,
    prompt: String,
}

fn live_mutation_plan(label: &str) -> LiveMutationPlan {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let initial_marker = format!("INIT_{suffix}");
    let edited_marker = format!("EDIT_{suffix}");
    let final_marker = format!("FINAL_{suffix}");
    let file_name = format!("live-{label}-{suffix}.txt");
    let initial_content = format!("line one\n{initial_marker}\nline three\n");
    let final_content = format!("line one\n{final_marker}\nline three\n");
    let patch = [
        "*** Begin Patch",
        &format!("*** Update File: {file_name}"),
        "@@",
        &format!("-{edited_marker}"),
        &format!("+{final_marker}"),
        "*** End Patch",
    ]
    .join("\n");
    let write_args = json!({ "file_path": file_name, "content": initial_content });
    let read_args = json!({ "file_path": file_name });
    let edit_args = json!({
        "file_path": file_name,
        "old_string": initial_marker,
        "new_string": edited_marker,
    });
    let patch_args = json!({ "input": patch });
    let prompt = format!(
        "Perform exactly four tool calls in this exact order, one at a time, with no other tools and no bash. \
         Pass the decoded JSON string values (real newline characters) in these exact argument objects:\n\
         1. write: {write_args}\n\
         2. read: {read_args}\n\
         3. edit: {edit_args}\n\
         4. apply_patch: {patch_args}\n\
         After all four calls succeed, reply with exactly {REAL_MUTATION_FINAL} and nothing else."
    );
    LiveMutationPlan {
        file_name,
        initial_marker,
        edited_marker,
        final_marker,
        final_content,
        prompt,
    }
}

fn last_assistant_text(notifications: &[Value]) -> String {
    notifications
        .iter()
        .rev()
        .find(|notification| {
            notification["method"] == "session.event"
                && notification["params"]["event"]["type"] == "assistant/message"
        })
        .and_then(|notification| {
            notification["params"]["event"]["data"]["message"]["content"].as_array()
        })
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block["type"] == "text")
                .map(|block| block["text"].as_str().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn assert_live_mutation_turn(
    notifications: &[Value],
    work: &Path,
    plan: &LiveMutationPlan,
) -> TestResult<()> {
    let calls = tool_events(notifications, "tool/call");
    let names: Vec<_> = calls
        .iter()
        .map(|call| call["data"]["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        names,
        ["write", "read", "edit", "apply_patch"],
        "unexpected live tool sequence: {calls:?}"
    );
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 4, "expected four live results: {results:?}");
    for (index, result) in results.iter().enumerate() {
        assert_ne!(
            result["data"]["message"]["isError"], true,
            "live tool failed: {result:?}"
        );
        assert!(
            result["data"]["error"].is_null(),
            "live tool error: {result:?}"
        );
        assert_eq!(
            result["data"]["message"]["toolCallId"], calls[index]["data"]["callId"],
            "tool result order mismatch: {results:?}"
        );
    }
    assert_eq!(
        fs::read_to_string(work.join(&plan.file_name))?,
        plan.final_content
    );
    assert_eq!(
        last_assistant_text(notifications).trim(),
        REAL_MUTATION_FINAL
    );
    assert!(plan.initial_marker != plan.edited_marker && plan.edited_marker != plan.final_marker);
    Ok(())
}

/// Opt-in live API evidence for phase-1 mutations and observation policy. Not
/// executed by offline suites; requires DEEPSEEK_API_KEY in the parent environment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_native_split_and_restarted_text_mutations() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty() && api_key != "unified-adapter-m0-not-a-credential");
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    assert!(cli.exists());

    let temp = tempfile::tempdir()?;
    let (native_overlay, split_overlay) = write_real_mutation_overlays(temp.path())?;
    assert!(!fs::read_to_string(&native_overlay)?.contains("mock-llm"));
    assert!(!fs::read_to_string(&split_overlay)?.contains("mock-llm"));

    // Native B: real DeepSeek key and native official policy/tool-fs.
    let native_work = temp.path().join("real-native-work");
    let native_home = temp.path().join("real-native-home");
    fs::create_dir(&native_work)?;
    fs::create_dir(&native_home)?;
    let mut native_child = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay)
        .current_dir(&native_work)
        .env("DSH_HOME", &native_home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DEEPSEEK_API_KEY", &api_key)
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH real phase1 fixture")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let native_pid = native_child.id().unwrap();
    let mut native_guard = KillOnDrop(vec![native_pid]);
    let mut native_sdk = SdkClient::new(
        native_child.stdin.take().unwrap(),
        native_child.stdout.take().unwrap(),
    );
    native_sdk
        .initialize_deepseek(&native_work, "deepseek-flash", 512)
        .await?;
    let native_plan = live_mutation_plan("native");
    let native_turn = native_sdk
        .run_turn("real-mutation-native", &native_plan.prompt)
        .await?;
    assert_live_mutation_turn(&native_turn, &native_work, &native_plan)?;
    native_sdk.request("shutdown", json!({})).await?;
    drop(native_sdk);
    let native_status =
        tokio::time::timeout(Duration::from_secs(15), native_child.wait()).await??;
    assert!(native_status.success());
    assert!(!process_alive(native_pid));
    native_guard.0.clear();

    // Split: A receives only the dummy credential and no model/mock plugin; B has the real key.
    let split_work = temp.path().join("real-split-work");
    let split_home = temp.path().join("real-split-home");
    let interop_root = temp.path().join("real-interop");
    fs::create_dir(&split_work)?;
    fs::create_dir(&split_home)?;
    let dummy_requests = temp.path().join("unused-mock-requests.jsonl");
    let plugin_spec = plugin_worker_spec(
        &node,
        &manifest_path("node/worker.mjs"),
        &split_work,
        &dsh_root,
    );
    assert_eq!(
        plugin_spec.env.get("DEEPSEEK_API_KEY").map(String::as_str),
        Some("unified-adapter-m0-not-a-credential")
    );
    assert_ne!(plugin_spec.env["DEEPSEEK_API_KEY"], api_key);

    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &split_overlay,
        dsh_home: &split_home,
        cwd: &split_work,
        read_path: &split_work,
        requests_file: &dummy_requests,
        final_text: "unused-no-mock-model",
    });
    provider
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    assert_eq!(provider.env["DEEPSEEK_API_KEY"], api_key);

    let host =
        DshHost::start_component(&interop_root, plugin_spec, provider, SplitComponent::ToolFs)
            .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut split_guard = KillOnDrop(vec![plugin.pid, first_provider.pid]);
    assert_ne!(plugin.pid, first_provider.pid);
    assert_eq!(
        host.describe_plugin().await?["nativeDependencies"],
        json!([])
    );
    assert_eq!(
        host.describe_plugin().await?["mounts"][0]["module"],
        "@deepseek-ai/dsh-tool-fs"
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut split_sdk = SdkClient::new(stdin, stdout);
    split_sdk
        .initialize_deepseek(&split_work, "deepseek-flash", 512)
        .await?;
    let split_plan = live_mutation_plan("split");
    let split_turn = split_sdk
        .run_turn("real-mutation-split", &split_plan.prompt)
        .await?;
    assert_live_mutation_turn(&split_turn, &split_work, &split_plan)?;
    assert!(!dummy_requests.exists());

    drop(split_sdk);
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy && process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    split_guard.0.push(restarted.pid);

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut restarted_sdk = SdkClient::new(stdin, stdout);
    restarted_sdk
        .initialize_deepseek(&split_work, "deepseek-flash", 512)
        .await?;
    let restarted_plan = live_mutation_plan("restarted");
    let restarted_turn = restarted_sdk
        .run_turn("real-mutation-restarted", &restarted_plan.prompt)
        .await?;
    assert_live_mutation_turn(&restarted_turn, &split_work, &restarted_plan)?;
    assert!(!dummy_requests.exists());

    let calls = host.describe_provider().await?;
    for method in ["writeText", "editText", "patchText"] {
        assert!(
            calls["calls"][format!("dsh.fs.mutations.{method}")]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
    }
    shutdown_split(host, restarted_sdk, &interop_root).await?;
    split_guard.0.clear();
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!process_alive(restarted.pid));
    Ok(())
}
