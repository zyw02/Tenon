//! Offline phase-2 large-file streamText parity and native/split cleanup evidence.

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
    DshHost, ProviderWorkerOptions, SplitComponent, default_dsh_root, plugin_worker_spec,
    provider_worker_spec,
};

const SESSION_ID: &str = "session-tool-fs-stream";
const FINAL_TEXT: &str = "AIOS_TOOL_FS_STREAM_FINAL";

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

fn call(name: &str, arguments: Value) -> Value {
    json!({ "name": name, "arguments": arguments })
}

fn rules() -> Value {
    json!([
        {
            "when": "CASE_00_WARM",
            "calls": [call("read", json!({ "file_path": "window.txt" }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_01_WINDOW",
            "calls": [call("read", json!({ "file_path": "window.txt", "offset": 12, "limit": 5 }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_02_LINE_CAP",
            "calls": [call("read", json!({ "file_path": "window.txt", "offset": 2, "limit": 2 }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_03_BYTE_CAP",
            "calls": [call("read", json!({ "file_path": "window.txt", "offset": 1, "limit": 50 }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_04_BOUNDARY",
            "calls": [call("read", json!({ "file_path": "boundary.txt", "offset": 67, "limit": 2 }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_05_BINARY",
            "calls": [call("read", json!({ "file_path": "binary.dat" }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_06_ABSENT",
            "calls": [call("read", json!({ "file_path": "absent.txt" }))],
            "finalText": FINAL_TEXT,
        },
        {
            "when": "CASE_07_SMALL",
            "calls": [call("read", json!({ "file_path": "small.txt" }))],
            "finalText": FINAL_TEXT,
        },
    ])
}

fn small_stream_config() -> Value {
    json!({
        "read": true,
        "readImage": false,
        "write": false,
        "edit": false,
        "applyPatch": false,
        "readLimit": 100,
        "readMaxLineLength": 120,
        "readMaxBytes": 1200,
        "readStreamMinSize": 65_536,
    })
}

fn config_yaml(config: &Value) -> String {
    let mut out = String::from("  config:\n");
    for key in [
        "read",
        "readImage",
        "write",
        "edit",
        "applyPatch",
        "readLimit",
        "readMaxLineLength",
        "readMaxBytes",
        "readStreamMinSize",
    ] {
        if let Some(value) = config.get(key) {
            if value.is_boolean() {
                out.push_str(&format!("    {key}: {}\n", value.as_bool().unwrap()));
            } else if let Some(integer) = value.as_u64() {
                out.push_str(&format!("    {key}: {integer}\n"));
            }
        }
    }
    out
}

fn overlay_yaml(split: bool, config: &Value) -> String {
    let component = if split {
        "- id: tool-fs\n  disabled: true\n".to_owned()
    } else {
        format!("- id: tool-fs\n{}", config_yaml(config))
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
        "{component}- id: tool-registry-native\n  config:\n    allow: [read]\n- insert:\n{standin}    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          rules: !!js JSON.parse(process.env.AIOS_STREAM_RULES)\n          finalText: '{FINAL_TEXT}'\n",
        manifest_path("tests/fixtures/mock-llm.mjs").display(),
    )
}

fn write_stream_fixtures(work: &Path, include_over_default: bool) -> TestResult<()> {
    let window = (0..500)
        .map(|index| format!("line-{index:03}-🙂-{}", "abcdefgh".repeat(25)))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(work.join("window.txt"), window)?;

    let mut prefix = String::new();
    for _ in 0..65 {
        prefix.push_str(&"a".repeat(1000));
        prefix.push('\n');
    }
    prefix.push_str(&"b".repeat(434));
    prefix.push('\n');
    assert_eq!(prefix.len(), 65_500);
    let boundary = format!(
        "{prefix}{}🙂\nafter-boundary-尾\n{}\n",
        "p".repeat(35),
        "tail\n".repeat(2000)
    );
    assert!(boundary.len() > 65_536);
    fs::write(work.join("boundary.txt"), boundary)?;

    let mut binary = vec![0_u8; 70_000];
    for (index, byte) in binary.iter_mut().enumerate() {
        *byte = if index % 97 == 0 { b'\n' } else { b'x' };
    }
    // NUL and invalid UTF-8 land in the second 64 KiB chunk, after a real pull.
    binary.extend_from_slice(&[0, 0xff, 0xfe, b'\n']);
    fs::write(work.join("binary.dat"), binary)?;
    fs::write(work.join("small.txt"), "small text read\n".repeat(50))?;

    if include_over_default {
        let mut over = String::new();
        let unit = format!("{}\n", "u".repeat(60));
        while over.len() < 10 * 1024 * 1024 {
            over.push_str(&unit);
        }
        assert!(over.len() >= 10 * 1024 * 1024);
        fs::write(work.join("over-10mib.txt"), over)?;
    }
    Ok(())
}

async fn run_native(
    node: &Path,
    dsh_root: &Path,
    work: &Path,
    home: &Path,
    overlay: &Path,
    requests: &Path,
    rules_json: &str,
) -> TestResult<Vec<Vec<Value>>> {
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let mut child = tokio::process::Command::new(node)
        .arg(cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(overlay)
        .current_dir(work)
        .env("DSH_HOME", home)
        .env("AIOS_DSH_ROOT", dsh_root)
        .env("DEEPSEEK_API_KEY", "unified-adapter-stream-offline")
        .env("DSH_SYSTEM_PROMPT", "AIOS streamText fixture")
        .env("AIOS_DSH_MOCK_REQUESTS_FILE", requests)
        .env("AIOS_STREAM_RULES", rules_json)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut sdk = SdkClient::new(child.stdin.take().unwrap(), child.stdout.take().unwrap());
    sdk.initialize(work).await?;
    let keys = [
        "CASE_00_WARM",
        "CASE_01_WINDOW",
        "CASE_02_LINE_CAP",
        "CASE_03_BYTE_CAP",
        "CASE_04_BOUNDARY",
        "CASE_05_BINARY",
        "CASE_06_ABSENT",
        "CASE_07_SMALL",
    ];
    let mut all = Vec::new();
    for key in keys {
        all.push(sdk.run_turn(SESSION_ID, key).await?);
    }
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    assert!(child.wait().await?.success());
    Ok(all)
}

fn case_result(notifications: &[Value]) -> TestResult<Value> {
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 1, "expected one tool result: {results:?}");
    let result = results[0];
    Ok(json!({
        "isError": result["data"]["message"]["isError"] == true || !result["data"]["error"].is_null(),
        "content": result["data"]["message"]["content"],
        "error": result["data"]["error"],
    }))
}

fn call_count(description: &Value, address: &str) -> u64 {
    description["calls"][address].as_u64().unwrap_or(0)
}

async fn assert_clean_streams(host: &DshHost) -> TestResult<Value> {
    let provider = host.describe_provider().await?;
    let plugin = host.describe_plugin().await?;
    assert_eq!(
        provider["liveStreams"],
        json!(0),
        "B live streams: {provider}"
    );
    assert_eq!(
        plugin["mirror"]["liveLocalStreams"],
        json!(0),
        "A live local streams: {plugin}"
    );
    assert_eq!(
        plugin["mirror"]["liveStreams"],
        json!(0),
        "A mirror native stream table"
    );
    Ok(provider)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_and_split_large_stream_windows_utf8_caps_bare_read_and_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    fs::create_dir(&work)?;
    write_stream_fixtures(&work, false)?;
    let rules_json = serde_json::to_string(&rules())?;
    let config = small_stream_config();

    let native_home = temp.path().join("native-home");
    fs::create_dir(&native_home)?;
    let native_overlay = temp.path().join("native.patch.yml");
    fs::write(&native_overlay, overlay_yaml(false, &config))?;
    let native_turns = run_native(
        &node,
        &dsh_root,
        &work,
        &native_home,
        &native_overlay,
        &temp.path().join("native-requests.jsonl"),
        &rules_json,
    )
    .await?;
    let native_cases: Vec<Value> = native_turns
        .iter()
        .map(|turn| case_result(turn))
        .collect::<TestResult<_>>()?;

    assert_eq!(native_cases[1]["isError"], false);
    let window_text = native_cases[1]["content"].to_string();
    for expected in ["line-011", "line-015", "🙂"] {
        assert!(
            window_text.contains(expected),
            "missing {expected}: {window_text}"
        );
    }
    assert!(!window_text.contains("line-010-"), "{window_text}");
    assert!(!window_text.contains("line-016-"), "{window_text}");
    assert!(
        native_cases[2]["content"]
            .to_string()
            .contains("line truncated to 120 chars")
    );
    assert!(
        native_cases[3]["content"]
            .to_string()
            .contains("Output capped.")
    );
    assert!(
        native_cases[4]["content"]
            .to_string()
            .contains(&format!("{}🙂", "p".repeat(35)))
    );
    assert!(
        native_cases[4]["content"]
            .to_string()
            .contains("after-boundary-尾")
    );
    assert_eq!(
        native_cases[5]["isError"], true,
        "binary must fail: {}",
        native_cases[5]
    );
    assert_eq!(
        native_cases[6]["isError"], true,
        "absent must fail: {}",
        native_cases[6]
    );
    assert_eq!(native_cases[7]["isError"], false);

    // Split: only original tool-fs runs in A; B keeps native fs and SDK Agent.
    let split_home = temp.path().join("split-home");
    fs::create_dir(&split_home)?;
    let split_overlay = temp.path().join("split.patch.yml");
    fs::write(&split_overlay, overlay_yaml(true, &config))?;
    let interop_root = temp.path().join("interop");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &split_overlay,
        dsh_home: &split_home,
        cwd: &work,
        read_path: &work,
        requests_file: &temp.path().join("split-requests.jsonl"),
        final_text: FINAL_TEXT,
    });
    provider
        .env
        .insert("AIOS_STREAM_RULES".into(), rules_json.clone());
    let host = DshHost::start_component_configured(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolFs,
        config,
    )
    .await?;
    let plugin = host.plugin_worker();
    let initial_provider = host.provider_worker().await;
    let mount = &host.describe_plugin().await?["mounts"][0];
    assert_eq!(mount["fiberState"], json!(2));
    assert!(
        mount["services"]
            .as_array()
            .unwrap()
            .contains(&json!("dsh.fs.stream"))
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    sdk.run_turn(SESSION_ID, "CASE_00_WARM").await?;
    host.drain_mirror_releases().await?;
    let warm_a = host.describe_plugin().await?["mirror"]["references"].clone();
    let warm_b = host.describe_provider().await?["references"].clone();

    let case_keys = [
        (1, "CASE_01_WINDOW"),
        (2, "CASE_02_LINE_CAP"),
        (3, "CASE_03_BYTE_CAP"),
        (4, "CASE_04_BOUNDARY"),
        (5, "CASE_05_BINARY"),
        (6, "CASE_06_ABSENT"),
        (7, "CASE_07_SMALL"),
    ];
    let mut split_cases = Vec::new();
    for (index, key) in case_keys {
        let before = host.describe_provider().await?;
        let notifications = sdk.run_turn(SESSION_ID, key).await?;
        assert!(assistant_text(&notifications).contains(FINAL_TEXT));
        let after = assert_clean_streams(&host).await?;
        let streams_delta = call_count(&after, "dsh.fs.stream.streamText")
            .saturating_sub(call_count(&before, "dsh.fs.stream.streamText"));
        let read_text_delta = call_count(&after, "dsh.fs.readText")
            .saturating_sub(call_count(&before, "dsh.fs.readText"));
        match index {
            1..=5 => {
                assert!(
                    streams_delta >= 1,
                    "case {index} did not use streamText: {after}"
                );
                assert_eq!(read_text_delta, 0, "case {index} fell back to readText");
            }
            6 => {
                // Absent path fails at stat before opening a stream.
                assert_eq!(streams_delta, 0);
            }
            7 => {
                assert_eq!(streams_delta, 0, "small file must not stream");
                assert_eq!(read_text_delta, 1, "small file must use readText");
            }
            _ => unreachable!(),
        }
        split_cases.push(case_result(&notifications)?);
    }
    assert_eq!(
        split_cases,
        native_cases[1..].to_vec(),
        "native and split read outcomes differ"
    );

    host.drain_mirror_releases().await?;
    let after_a = host.describe_plugin().await?;
    let after_b = host.describe_provider().await?;
    assert_eq!(
        after_a["mirror"]["references"], warm_a,
        "A references leaked"
    );
    assert_eq!(after_b["references"], warm_b, "B references leaked");

    // B restart on a new epoch re-binds the proxy and serves fresh streams.
    host.stop_provider().await?;
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, initial_provider.epoch + 1);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut restarted_sdk = SdkClient::new(stdin, stdout);
    restarted_sdk.initialize(&work).await?;
    let before_restart_case = host.describe_provider().await?;
    let notifications = restarted_sdk
        .run_turn("session-tool-fs-stream-after-restart", "CASE_01_WINDOW")
        .await?;
    assert_eq!(case_result(&notifications)?, native_cases[1]);
    let after_restart_case = assert_clean_streams(&host).await?;
    assert!(
        call_count(&after_restart_case, "dsh.fs.stream.streamText")
            > call_count(&before_restart_case, "dsh.fs.stream.streamText")
    );

    // Plugin disposal withdraws mirrored callers cleanly without touching B fs.
    host.unmount_plugin().await?;
    assert_eq!(
        host.describe_plugin().await?["mirror"]["liveLocalStreams"],
        json!(0)
    );
    assert_eq!(host.describe_provider().await?["liveStreams"], json!(0));
    assert!(process_alive(plugin.pid) && process_alive(restarted.pid));
    restarted_sdk.request("shutdown", json!({})).await?;
    drop(restarted_sdk);
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(restarted.pid));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_ten_mib_threshold_routes_stream_text_and_read_text() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    fs::create_dir(&work)?;
    fs::create_dir(&home)?;
    write_stream_fixtures(&work, true)?;
    let mut default_rules = rules();
    default_rules.as_array_mut().unwrap().push(json!({
        "when": "CASE_08_OVER_10MIB",
        "calls": [call("read", json!({ "file_path": "over-10mib.txt", "offset": 1, "limit": 2 }))],
        "finalText": FINAL_TEXT,
    }));
    default_rules.as_array_mut().unwrap().push(json!({
        "when": "CASE_09_SMALL_DEFAULT",
        "calls": [call("read", json!({ "file_path": "window.txt", "offset": 1, "limit": 2 }))],
        "finalText": FINAL_TEXT,
    }));
    // window.txt is ~230 KiB, strictly below the default 10 MiB threshold.
    assert!(fs::metadata(work.join("window.txt"))?.len() < 10 * 1024 * 1024);
    let rules_json = serde_json::to_string(&default_rules)?;
    let overlay = temp.path().join("split-default.patch.yml");
    fs::write(&overlay, overlay_yaml(true, &json!({})))?;
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &temp.path().join("requests.jsonl"),
        final_text: FINAL_TEXT,
    });
    provider.env.insert("AIOS_STREAM_RULES".into(), rules_json);
    let mut mount_config = small_stream_config();
    for key in [
        "readLimit",
        "readMaxLineLength",
        "readMaxBytes",
        "readStreamMinSize",
    ] {
        mount_config.as_object_mut().unwrap().remove(key);
    }
    let host = DshHost::start_component_configured(
        temp.path().join("interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolFs,
        mount_config,
    )
    .await?;
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;

    let before = host.describe_provider().await?;
    sdk.run_turn(SESSION_ID, "CASE_08_OVER_10MIB").await?;
    let after_stream = assert_clean_streams(&host).await?;
    assert!(
        call_count(&after_stream, "dsh.fs.stream.streamText")
            > call_count(&before, "dsh.fs.stream.streamText")
    );
    assert_eq!(
        call_count(&after_stream, "dsh.fs.readText"),
        call_count(&before, "dsh.fs.readText")
    );

    sdk.run_turn(SESSION_ID, "CASE_09_SMALL_DEFAULT").await?;
    let after_small = assert_clean_streams(&host).await?;
    assert_eq!(
        call_count(&after_small, "dsh.fs.stream.streamText"),
        call_count(&after_stream, "dsh.fs.stream.streamText")
    );
    assert_eq!(
        call_count(&after_small, "dsh.fs.readText"),
        call_count(&after_stream, "dsh.fs.readText") + 1
    );

    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    host.stop_provider().await?;
    host.shutdown().await?;
    Ok(())
}

/// Opt-in live evidence for a large read driven by real DeepSeek; never run offline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_large_file_read_uses_stream_text() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    fs::create_dir(&work)?;
    fs::create_dir(&home)?;
    let marker = "AIOS_LARGE_STREAM_REAL_MARKER_81C4";
    let mut content = String::new();
    for line in 1..=170_000 {
        if line == 1500 {
            content.push_str(&format!("line {line} marker {marker}\n"));
        } else {
            content.push_str(&format!("line {line} {}\n", "payload".repeat(10)));
        }
    }
    assert!(content.len() as u64 > 10 * 1024 * 1024);
    let large = work.join("real-large.txt");
    fs::write(&large, content)?;

    let standin = manifest_path("node/standin-plugin.mjs");
    let overlay = temp.path().join("real-split.patch.yml");
    fs::write(
        &overlay,
        format!(
            "- id: tool-fs\n  disabled: true\n- id: tool-registry-native\n  config:\n    allow: [read]\n- insert:\n    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n",
            standin.display()
        ),
    )?;
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &large,
        requests_file: &temp.path().join("unused.jsonl"),
        final_text: "unused",
    });
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let host = DshHost::start_component_configured(
        temp.path().join("interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolFs,
        json!({
            "read": true, "readImage": false, "write": false, "edit": false, "applyPatch": false,
        }),
    )
    .await?;
    let prompt = format!(
        "Use the read tool once to read {} (you may use offset 1450 limit 120 to reach line 1500). Report the marker token from the file, then reply AIOS_LARGE_STREAM_DONE.",
        large.display()
    );
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-large-stream", &prompt).await?;
    assert!(assistant_text(&notifications).contains("AIOS_LARGE_STREAM_DONE"));
    assert!(
        host.describe_provider().await?["calls"]["dsh.fs.stream.streamText"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    assert!(serde_json::to_string(&notifications)?.contains(marker));
    assert_eq!(host.describe_provider().await?["liveStreams"], json!(0));
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    host.stop_provider().await?;
    host.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open_stream_across_b_stop_cleans_local_tracking_and_recovers_after_restart()
-> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    fs::create_dir(&work)?;
    fs::create_dir(&home)?;
    let window = (0..400)
        .map(|index| format!("row-{index:03}-🙂-{}", "chunk".repeat(40)))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(work.join("window.txt"), window)?;

    let test_rules = json!([
        {
            "when": "CASE_HOLD_STREAM",
            "calls": [call("read", json!({ "file_path": "window.txt", "limit": 20 }))],
            "finalText": FINAL_TEXT,
        }
    ]);
    let overlay = temp.path().join("split-hold.patch.yml");
    fs::write(&overlay, overlay_yaml(true, &json!({})))?;
    let hold_flag = temp.path().join("hold-stream.flag");
    let hold_flag_text = hold_flag.display().to_string();
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &temp.path().join("requests.jsonl"),
        final_text: FINAL_TEXT,
    });
    provider.env.insert(
        "AIOS_STREAM_RULES".into(),
        serde_json::to_string(&test_rules)?,
    );
    provider.env.insert(
        "AIOS_DSH_TEST_STREAM_NEXT_HOLD".into(),
        hold_flag_text.clone(),
    );

    let config = json!({
        "read": true, "readImage": false, "write": false, "edit": false, "applyPatch": false,
        "readStreamMinSize": 1024,
    });
    let host = DshHost::start_component_configured(
        temp.path().join("interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolFs,
        config,
    )
    .await?;
    let plugin = host.plugin_worker();
    let initial_provider = host.provider_worker().await;
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;

    fs::write(&hold_flag, "hold")?;
    let held = tokio::spawn(async move { sdk.run_turn(SESSION_ID, "CASE_HOLD_STREAM").await });
    let entered_flag = PathBuf::from(format!("{hold_flag_text}.entered"));
    tokio::time::timeout(Duration::from_secs(15), async {
        while !entered_flag.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "B never entered the held stream next")?;
    assert_eq!(host.describe_provider().await?["liveStreams"], json!(1));

    host.stop_provider().await?;
    let held_outcome = tokio::time::timeout(Duration::from_secs(15), held)
        .await
        .map_err(|_| "held SDK turn did not settle after B stop")??;
    assert!(
        held_outcome.is_err(),
        "held read unexpectedly survived B process death"
    );

    let stopped_a = host.describe_plugin().await?;
    assert_eq!(stopped_a["mirror"]["liveLocalStreams"], json!(0));
    let closes_after_stop = call_count(&stopped_a["mirror"], "dsh.fs.stream.close");
    assert_eq!(
        closes_after_stop, 1,
        "one close attempt, then revoked convergence"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let still_stopped_a = host.describe_plugin().await?;
    assert_eq!(still_stopped_a["mirror"]["liveLocalStreams"], json!(0));
    assert_eq!(
        call_count(&still_stopped_a["mirror"], "dsh.fs.stream.close"),
        closes_after_stop,
        "dead stream id was closed repeatedly after local convergence"
    );
    assert!(plugin.healthy);

    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, initial_provider.epoch + 1);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let description = host.describe_plugin().await?;
            if description["mounts"][0]["fiberState"] == json!(2) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await
    .map_err(|_| "tool-fs did not reactivate after B restart")??;

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk2 = SdkClient::new(stdin, stdout);
    sdk2.initialize(&work).await?;
    let notifications = sdk2
        .run_turn("session-after-stream-restart", "CASE_HOLD_STREAM")
        .await?;
    let results = tool_events(&notifications, "tool/result");
    assert_eq!(results.len(), 1);
    assert_ne!(results[0]["data"]["message"]["isError"], true);
    assert!(
        results[0]["data"]["message"]
            .to_string()
            .contains("row-000-🙂")
    );
    let after_restart = assert_clean_streams(&host).await?;
    assert!(call_count(&after_restart, "dsh.fs.stream.streamText") >= 1);

    sdk2.request("shutdown", json!({})).await?;
    drop(sdk2);
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(restarted.pid));
    Ok(())
}
