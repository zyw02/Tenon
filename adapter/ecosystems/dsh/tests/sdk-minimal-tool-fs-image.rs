//! Offline phase-3 read_image split parity, native attachment-store bytes, model image blocks,
//! route/model/byte-cap gates, cleanup and restart evidence.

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
use unified_adapter_interop::CallOptions;

const SESSION_ID: &str = "session-tool-fs-image";
const FINAL_TEXT: &str = "AIOS_IMAGE_FINAL_DONE";

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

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

struct CaseSpec {
    key: &'static str,
    path: &'static str,
}

const SUCCESS_CASES: &[CaseSpec] = &[
    CaseSpec {
        key: "IMG_01_PNG",
        path: "red.png",
    },
    CaseSpec {
        key: "IMG_02_JPEG",
        path: "sample.jpg",
    },
    CaseSpec {
        key: "IMG_03_WEBP",
        path: "sample.webp",
    },
    CaseSpec {
        key: "IMG_04_GIF",
        path: "sample.gif",
    },
    CaseSpec {
        key: "IMG_05_UPPER",
        path: "UPPER.JPG",
    },
    CaseSpec {
        key: "IMG_06_SNIFF_PNG",
        path: "extensionless-png",
    },
    CaseSpec {
        key: "IMG_07_SNIFF_WEBP",
        path: "extensionless-webp",
    },
];

const ERROR_CASES: &[CaseSpec] = &[
    CaseSpec {
        key: "IMG_08_BAD_EXT",
        path: "notes.txt",
    },
    CaseSpec {
        key: "IMG_09_BAD_SNIFF",
        path: "extensionless-text",
    },
    CaseSpec {
        key: "IMG_10_MISMATCH",
        path: "wrong.png",
    },
    CaseSpec {
        key: "IMG_11_MISSING",
        path: "missing.png",
    },
];

fn rules() -> Value {
    let mut rules = Vec::new();
    for spec in SUCCESS_CASES.iter().chain(ERROR_CASES) {
        rules.push(json!({
            "when": spec.key,
            "calls": [call("read_image", json!({ "file_path": spec.path }))],
            "finalText": FINAL_TEXT,
        }));
    }
    Value::Array(rules)
}

fn write_fixtures(node: &Path, dsh_root: &Path, work: &Path) -> TestResult<()> {
    let red_png = include_bytes!("fixtures/red-8x8.png");
    fs::write(work.join("red.png"), red_png)?;
    fs::write(work.join("extensionless-png"), red_png)?;
    let script = r#"
import { createRequire } from 'node:module';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
const require = createRequire(join(process.env.DSH_ROOT, 'package.json'));
const sharp = (await import(require.resolve('sharp'))).default;
const base = sharp({ create: { width: 4, height: 3, channels: 3, background: { r: 200, g: 10, b: 10 } } });
const jpeg = await base.jpeg().toBuffer();
const webp = await base.webp().toBuffer();
const gif = await base.gif().toBuffer();
const work = process.env.WORK_DIR;
writeFileSync(join(work, 'sample.jpg'), jpeg);
writeFileSync(join(work, 'sample.webp'), webp);
writeFileSync(join(work, 'sample.gif'), gif);
writeFileSync(join(work, 'UPPER.JPG'), jpeg);
writeFileSync(join(work, 'extensionless-webp'), webp);
writeFileSync(join(work, 'wrong.png'), jpeg);
"#;
    let status = Command::new(node)
        .args(["--input-type=module", "-e", script])
        .env("DSH_ROOT", dsh_root)
        .env("WORK_DIR", work)
        .status()?;
    if !status.success() {
        return Err(format!("sharp fixture generation failed: {status}").into());
    }
    fs::write(work.join("notes.txt"), b"plain text, not an image\n")?;
    fs::write(
        work.join("extensionless-text"),
        b"definitely not raster bytes at all\n",
    )?;
    Ok(())
}

fn model_overlay_config() -> String {
    format!(
        "        modelInfoFile: !!js process.env.AIOS_IMAGE_MODEL_INFO_FILE\n        models:\n          scripted-vision:\n            inputModalities: [text, image]\n          scripted-text:\n            inputModalities: [text]\n        script:\n          rules: !!js JSON.parse(process.env.AIOS_IMAGE_RULES)\n          finalText: '{FINAL_TEXT}'\n"
    )
}

fn native_overlay() -> String {
    format!(
        "- id: tool-fs\n  config:\n    read: false\n    readImage: true\n    write: false\n    edit: false\n    applyPatch: false\n- id: tool-registry-native\n  config:\n    allow: [read_image]\n- insert:\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n{}\n    - id: attachment-probe\n      name: '{}'\n      config:\n        outputFile: !!js process.env.AIOS_IMAGE_PROBE_FILE\n",
        manifest_path("tests/fixtures/mock-llm.mjs").display(),
        model_overlay_config(),
        manifest_path("tests/fixtures/attachment-probe.mjs").display(),
    )
}

fn split_overlay(attachment_local_yaml: Option<&str>, include_probe: bool) -> String {
    let attachment_block = attachment_local_yaml.map_or_else(String::new, |config| {
        format!("- id: attachment-local\n  config:\n{config}")
    });
    let probe = if include_probe {
        format!(
            "    - id: attachment-probe\n      name: '{}'\n      config:\n        outputFile: !!js process.env.AIOS_IMAGE_PROBE_FILE\n",
            manifest_path("tests/fixtures/attachment-probe.mjs").display()
        )
    } else {
        String::new()
    };
    format!(
        "- id: tool-fs\n  disabled: true\n- id: tool-registry-native\n  config:\n    allow: [read_image]\n{attachment_block}- insert:\n    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n{}{}",
        manifest_path("node/standin-plugin.mjs").display(),
        manifest_path("tests/fixtures/mock-llm.mjs").display(),
        model_overlay_config(),
        probe,
    )
}

async fn initialize_model(sdk: &mut SdkClient, work: &Path, model: &str) -> TestResult<()> {
    sdk.request(
        "initialize",
        json!({
            "cwd": work,
            "provider": "mock",
            "model": model,
            "approvalRequests": false,
        }),
    )
    .await?;
    Ok(())
}

fn read_jsonl(path: &Path) -> TestResult<Vec<Value>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path)?;
    let mut out = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        out.push(serde_json::from_str(line)?);
    }
    Ok(out)
}

fn find_image_blocks(value: &Value, out: &mut Vec<Value>) {
    match value {
        Value::Array(items) => {
            for item in items {
                find_image_blocks(item, out);
            }
        }
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image")
                && map.get("attachment").is_some_and(Value::is_object)
            {
                out.push(value.clone());
            }
            for item in map.values() {
                find_image_blocks(item, out);
            }
        }
        _ => {}
    }
}

fn image_block_of(result: &Value) -> Value {
    let content = result["data"]["message"]["content"]
        .as_array()
        .expect("image tool result content must be an array");
    content
        .iter()
        .find(|block| block["type"] == "image")
        .unwrap_or_else(|| panic!("expected image block in {content:?}"))["attachment"]
        .clone()
}

fn contains_image_block(value: &Value, attachment_id: &str) -> bool {
    let mut blocks = Vec::new();
    find_image_blocks(value, &mut blocks);
    blocks
        .iter()
        .any(|block| block["attachment"]["attachmentId"].as_str() == Some(attachment_id))
}

fn non_title_requests(requests: &[Value]) -> Vec<&Value> {
    requests
        .iter()
        .filter(|entry| entry.get("purpose").and_then(Value::as_str) != Some("session-title"))
        .collect()
}

#[derive(Debug)]
struct CaseObservation {
    is_error: bool,
    result: Value,
    prompt_key: String,
}

async fn run_cases(
    sdk: &mut SdkClient,
    session_id: &str,
    cases: &[&CaseSpec],
) -> TestResult<Vec<CaseObservation>> {
    let mut out = Vec::new();
    for spec in cases {
        let notifications = sdk.run_turn(session_id, spec.key).await?;
        assert!(
            assistant_text(&notifications).contains(FINAL_TEXT),
            "{} did not finish with final text: {notifications:?}",
            spec.key
        );
        let results = tool_events(&notifications, "tool/result");
        assert_eq!(
            results.len(),
            1,
            "{} expected one tool result: {results:?}",
            spec.key
        );
        let result = results[0].clone();
        let is_error =
            result["data"]["message"]["isError"] == true || !result["data"]["error"].is_null();
        out.push(CaseObservation {
            is_error,
            result,
            prompt_key: spec.key.to_owned(),
        });
    }
    Ok(out)
}

async fn wait_for_probe_count(path: &Path, expected: usize) -> TestResult<Vec<Value>> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let records = read_jsonl(path)?;
            if records.len() >= expected {
                return Ok(records);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for {expected} attachment probe records"))?
}

fn assert_store_proof(records: &[Value], refs: &[Value], _work: &Path) -> TestResult<()> {
    for record in records {
        assert!(record.get("error").is_none(), "probe read failed: {record}");
        let ref_value = &record["ref"];
        let id = ref_value["attachmentId"].as_str().unwrap();
        let sha256_hex = id
            .strip_prefix("sha256:")
            .expect("sha256 attachment id prefix");
        assert_eq!(
            record["sha256Hex"].as_str(),
            Some(sha256_hex),
            "store sha256 must match attachment id"
        );
        assert_eq!(
            record["byteLength"].as_u64(),
            ref_value["bytes"].as_u64(),
            "stored byte length must match ref bytes"
        );
    }
    for ref_value in refs {
        let id = ref_value["attachmentId"].as_str().unwrap();
        assert!(
            records
                .iter()
                .any(|record| record["ref"]["attachmentId"] == json!(id)),
            "B native attachment store proof missing ref {id}"
        );
    }
    // Pass-through PNG/JPEG/WebP sources must be stored byte-for-byte identically.
    let work = _work;
    for (path, width, height) in [
        ("red.png", 8_u64, 8_u64),
        ("sample.jpg", 4, 3),
        ("sample.webp", 4, 3),
    ] {
        let expected = fs::read(work.join(path))?;
        let expected_hex = hex_encode(&expected);
        assert!(
            records.iter().any(|record| {
                record["bytesHex"].as_str() == Some(expected_hex.as_str())
                    && record["ref"]["bytes"] == json!(expected.len())
                    && record["ref"]["width"] == json!(width)
                    && record["ref"]["height"] == json!(height)
            }),
            "expected pass-through store bytes for {path}"
        );
    }
    Ok(())
}

fn assert_model_received_images(
    requests: &[Value],
    observations: &[CaseObservation],
) -> TestResult<()> {
    let requests = non_title_requests(requests);
    assert!(
        requests.len() >= observations.len() * 2,
        "expected at least two model requests per case, got {} for {}",
        requests.len(),
        observations.len()
    );
    // Match each image result's attachmentId to a model request that carried it as an image block.
    for observation in observations.iter().filter(|item| !item.is_error) {
        let attachment_id = image_block_of(&observation.result)["attachmentId"]
            .as_str()
            .expect("attachment id string")
            .to_owned();
        assert!(
            requests
                .iter()
                .any(|req| contains_image_block(req, &attachment_id)),
            "{} model never received image block for {attachment_id}; observation={}",
            observation.prompt_key,
            observation.result
        );
    }
    Ok(())
}

fn error_text(observation: &CaseObservation) -> String {
    observation.result["data"].to_string()
}

fn image_tool_fs_config() -> Value {
    json!({
        "read": false,
        "readImage": true,
        "write": false,
        "edit": false,
        "applyPatch": false,
    })
}

struct SplitHostOptions<'a> {
    temp: &'a Path,
    node: &'a Path,
    dsh_root: &'a Path,
    work: &'a Path,
    home: &'a Path,
    overlay_text: &'a str,
    rules_value: &'a Value,
    config: Value,
}

async fn start_split_host(options: SplitHostOptions<'_>) -> TestResult<DshHost> {
    let SplitHostOptions {
        temp,
        node,
        dsh_root,
        work,
        home,
        overlay_text,
        rules_value,
        config,
    } = options;
    fs::create_dir_all(home)?;
    let overlay = temp.join("overlay.patch.yml");
    fs::write(&overlay, overlay_text)?;
    let requests_file = home.join("requests.jsonl");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node,
        dsh_root,
        overlay: &overlay,
        dsh_home: home,
        cwd: work,
        read_path: work,
        requests_file: &requests_file,
        final_text: FINAL_TEXT,
    });
    provider.env.insert(
        "AIOS_IMAGE_RULES".into(),
        serde_json::to_string(rules_value)?,
    );
    provider.env.insert(
        "AIOS_IMAGE_MODEL_INFO_FILE".into(),
        home.join("model-info.jsonl").display().to_string(),
    );
    provider.env.insert(
        "AIOS_IMAGE_PROBE_FILE".into(),
        home.join("probe.jsonl").display().to_string(),
    );
    let host = DshHost::start_component_configured(
        temp.join("interop"),
        plugin_worker_spec(node, &manifest_path("node/worker.mjs"), work, dsh_root),
        provider,
        SplitComponent::ToolFs,
        config,
    )
    .await?;
    Ok(host)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_and_split_image_formats_store_bytes_restart_and_unmount_parity() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;

    // Native baseline over the unmodified tool-fs, real attachment-local and scripted vision route.
    let native_root = temp.path().join("native");
    let native_work = native_root.join("work");
    let native_home = native_root.join("home");
    fs::create_dir_all(&native_work)?;
    fs::create_dir_all(&native_home)?;
    write_fixtures(&node, &dsh_root, &native_work)?;
    let native_overlay_path = native_root.join("native.patch.yml");
    fs::write(&native_overlay_path, native_overlay())?;
    let native_requests_path = native_root.join("native-requests.jsonl");
    let native_probe_path = native_home.join("native-probe.jsonl");

    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let rules_json = serde_json::to_string(&rules())?;
    let mut native_child = tokio::process::Command::new(&node)
        .arg(cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay_path)
        .current_dir(&native_work)
        .env("DSH_HOME", &native_home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DEEPSEEK_API_KEY", "unified-adapter-image-offline")
        .env("DSH_SYSTEM_PROMPT", "AIOS image fixture")
        .env("AIOS_DSH_MOCK_REQUESTS_FILE", &native_requests_path)
        .env(
            "AIOS_IMAGE_MODEL_INFO_FILE",
            native_root.join("native-model-info.jsonl"),
        )
        .env("AIOS_IMAGE_PROBE_FILE", &native_probe_path)
        .env("AIOS_IMAGE_RULES", &rules_json)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let native_all_cases: Vec<&CaseSpec> = SUCCESS_CASES.iter().chain(ERROR_CASES.iter()).collect();
    let native_obs;
    let native_model_info_lines;
    {
        let mut native_sdk = SdkClient::new(
            native_child.stdin.take().unwrap(),
            native_child.stdout.take().unwrap(),
        );
        initialize_model(&mut native_sdk, &native_work, "scripted-vision").await?;
        native_obs = run_cases(&mut native_sdk, SESSION_ID, &native_all_cases).await?;
        native_sdk.request("shutdown", json!({})).await?;
        drop(native_sdk);
        assert!(native_child.wait().await?.success());
        native_model_info_lines = read_jsonl(&native_root.join("native-model-info.jsonl"))?;
    }
    assert!(
        native_model_info_lines
            .iter()
            .all(|line| line["provider"] == "mock")
    );

    for (obs, (width, height)) in native_obs.iter().take(SUCCESS_CASES.len()).zip([
        (8, 8),
        (4, 3),
        (4, 3),
        (4, 3),
        (4, 3),
        (8, 8),
        (4, 3),
    ]) {
        assert!(
            !obs.is_error,
            "{} unexpectedly failed: {}",
            obs.prompt_key, obs.result
        );
        let block = image_block_of(&obs.result);
        assert_eq!(block["width"], json!(width), "{}", obs.prompt_key);
        assert_eq!(block["height"], json!(height), "{}", obs.prompt_key);
    }
    assert_eq!(
        image_block_of(&native_obs[0].result)["mediaType"],
        json!("image/png")
    );
    assert_eq!(
        image_block_of(&native_obs[1].result)["mediaType"],
        json!("image/jpeg")
    );
    assert_eq!(
        image_block_of(&native_obs[2].result)["mediaType"],
        json!("image/webp")
    );
    assert_eq!(
        image_block_of(&native_obs[4].result)["mediaType"],
        json!("image/jpeg")
    );
    assert_eq!(
        image_block_of(&native_obs[5].result)["mediaType"],
        json!("image/png")
    );
    assert_eq!(
        image_block_of(&native_obs[6].result)["mediaType"],
        json!("image/webp")
    );
    for (index, obs) in native_obs.iter().skip(SUCCESS_CASES.len()).enumerate() {
        assert!(obs.is_error, "{} should fail: {obs:?}", obs.prompt_key);
        let text = error_text(obs);
        match index {
            0 => assert!(
                text.contains("does not declare a supported image format"),
                "{text}"
            ),
            1 => assert!(text.contains("is not a supported image format"), "{text}"),
            2 => assert!(text.contains("different image format"), "{text}"),
            3 => assert!(text.contains("not found"), "{text}"),
            _ => unreachable!(),
        }
    }
    let native_refs: Vec<Value> = native_obs
        .iter()
        .filter(|obs| !obs.is_error)
        .map(|obs| image_block_of(&obs.result))
        .collect();
    let native_probe_records = wait_for_probe_count(&native_probe_path, native_refs.len()).await?;
    assert_store_proof(&native_probe_records, &native_refs, &native_work)?;
    let native_requests = read_jsonl(&native_requests_path)?;
    assert_model_received_images(&native_requests, &native_obs)?;

    // Split: original tool-fs in A, fs/attachments/llm/models and store in B.
    let split_root = temp.path().join("split");
    let split_work = split_root.join("work");
    let split_home = split_root.join("home");
    fs::create_dir_all(&split_work)?;
    fs::create_dir_all(&split_home)?;
    write_fixtures(&node, &dsh_root, &split_work)?;
    let host = start_split_host(SplitHostOptions {
        temp: &split_root,
        node: &node,
        dsh_root: &dsh_root,
        work: &split_work,
        home: &split_home,
        overlay_text: &split_overlay(None, true),
        rules_value: &rules(),
        config: image_tool_fs_config(),
    })
    .await?;
    let provider_snapshot = host.provider_worker().await;
    let plugin_pid = host.plugin_worker().pid;
    assert!(provider_snapshot.pid != plugin_pid);

    {
        let description = host.describe_plugin().await?;
        assert_eq!(description["mounts"][0]["fiberState"], json!(2));
        assert_eq!(
            description["mounts"][0]["services"]
                .as_array()
                .unwrap()
                .len(),
            10
        );
        assert_eq!(
            description["mirror"]["mirroredServices"]
                .as_array()
                .unwrap()
                .len(),
            10
        );
    }
    let initial_provider = host.describe_provider().await?;
    assert!(
        initial_provider["visibleTools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "read_image"),
        "read_image must be visible on B: {initial_provider}"
    );

    let split_obs;
    let split_requests_path = split_home.join("requests.jsonl");
    let split_probe_path = split_home.join("probe.jsonl");
    {
        let (stdin, stdout) = host.take_provider_stdio().await?;
        let mut sdk = SdkClient::new(stdin, stdout);
        initialize_model(&mut sdk, &split_work, "scripted-vision").await?;
        split_obs = run_cases(&mut sdk, SESSION_ID, &native_all_cases).await?;

        for (native_item, split_item) in native_obs.iter().zip(split_obs.iter()) {
            assert_eq!(
                native_item.is_error, split_item.is_error,
                "native/split isError mismatch for {}: native={} split={}",
                native_item.prompt_key, native_item.result, split_item.result
            );
            if native_item.is_error {
                let native_text = native_item.result["data"]["message"]["content"]
                    .to_string()
                    .replace(&native_work.display().to_string(), "<WORK>");
                let split_text = split_item.result["data"]["message"]["content"]
                    .to_string()
                    .replace(&split_work.display().to_string(), "<WORK>");
                assert_eq!(
                    native_text, split_text,
                    "native/split error content mismatch for {}",
                    native_item.prompt_key
                );
            } else {
                let native_block = image_block_of(&native_item.result);
                let split_block = image_block_of(&split_item.result);
                for field in ["mediaType", "width", "height", "bytes"] {
                    assert_eq!(
                        native_block[field], split_block[field],
                        "field {field} mismatch"
                    );
                }
                // Same content-addressed native store on identical bytes yields identical refs.
                assert_eq!(native_block["attachmentId"], split_block["attachmentId"]);
            }
        }

        let split_refs: Vec<Value> = split_obs
            .iter()
            .filter(|obs| !obs.is_error)
            .map(|obs| image_block_of(&obs.result))
            .collect();
        let split_probe_records = wait_for_probe_count(&split_probe_path, split_refs.len()).await?;
        assert_store_proof(&split_probe_records, &split_refs, &split_work)?;
        let split_requests = read_jsonl(&split_requests_path)?;
        assert_model_received_images(&split_requests, &split_obs)?;

        // Direct authorized saveImage through the contract stores real bytes in B's store.
        let handle = host.plugin_handle();
        let red_png = include_bytes!("fixtures/red-8x8.png");
        let direct_saved = handle
            .call(
                "dsh.attachments",
                "1",
                "saveImage",
                json!({ "args": [{ "data": base64_encode(red_png), "mediaType": "image/png", "name": "direct.png" }] }),
                CallOptions::default(),
            )
            .await?;
        assert_eq!(direct_saved["width"], json!(8));
        assert_eq!(direct_saved["height"], json!(8));
        assert_eq!(
            direct_saved["attachmentId"],
            image_block_of(&split_obs[0].result)["attachmentId"]
        );
        let direct_limits = handle
            .call(
                "dsh.attachments",
                "1",
                "imageLimits",
                json!({ "args": [] }),
                CallOptions::default(),
            )
            .await?;
        assert!(
            direct_limits["mediaTypes"]
                .as_array()
                .is_some_and(|m| m.contains(&json!("image/png")))
        );
        let direct_bytes = handle
            .call(
                "dsh.fs.bytes",
                "1",
                "readBytes",
                json!({ "args": [handle.call("dsh.fs", "1", "resolve", json!({ "args": [split_work.join("red.png"), {}] }), CallOptions::default()).await?, null, 1024] }),
                CallOptions::default(),
            )
            .await?;
        assert_eq!(direct_bytes.as_str(), Some(base64_encode(red_png).as_str()));

        // Model-info was really resolved through B's LlmRuntime + adapter resolveModel.
        let model_info_records = read_jsonl(&split_home.join("model-info.jsonl"))?;
        assert!(
            model_info_records
                .iter()
                .any(|entry| entry["provider"] == "mock" && entry["model"] == "scripted-vision")
        );
        let b_desc = host.describe_provider().await?;
        assert!(
            b_desc["calls"]["dsh.fs.bytes.readBytes"]
                .as_u64()
                .unwrap_or(0)
                >= 7
        );
        assert!(
            b_desc["calls"]["dsh.attachments.saveImage"]
                .as_u64()
                .unwrap_or(0)
                >= 8
        );
        assert!(
            b_desc["calls"]["dsh.llm.resolveModelInfo"]
                .as_u64()
                .unwrap_or(0)
                >= 7
        );

        host.drain_mirror_releases().await?;
        assert_eq!(
            host.describe_plugin().await?["mirror"]["references"]["failedContinuationReleases"],
            json!(0)
        );

        // Explicit unmount removes the tool from B's native registry; remount creates one copy.
        host.unmount_plugin().await?;
        let unmounted_b = host.describe_provider().await?;
        assert!(
            !unmounted_b["visibleTools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "read_image")
        );
        host.mount_plugin().await?;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let a_desc = host.describe_plugin().await?;
                let b_desc = host.describe_provider().await?;
                if a_desc["mounts"][0]["fiberState"] == json!(2)
                    && b_desc["visibleTools"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|name| name == "read_image"))
                {
                    return Ok::<(), Box<dyn std::error::Error + Send + Sync>>(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await??;

        sdk.request("shutdown", json!({})).await?;
        drop(sdk);
    }

    // Stop and restart B: A reactivates attachments injection and read_image works again.
    host.stop_provider().await?;
    assert!(!process_alive(provider_snapshot.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    assert_eq!(
        host.describe_plugin().await?["mounts"][0]["fiberState"],
        json!(2)
    );
    {
        let (stdin, stdout) = host.take_provider_stdio().await?;
        let mut sdk2 = SdkClient::new(stdin, stdout);
        initialize_model(&mut sdk2, &split_work, "scripted-vision").await?;
        let after_restart = run_cases(
            &mut sdk2,
            "session-after-image-restart",
            &[&SUCCESS_CASES[0]],
        )
        .await?;
        assert!(
            !after_restart[0].is_error,
            "restart read_image failed: {}",
            after_restart[0].result
        );
        let b_after = host.describe_provider().await?;
        let names = b_after["visibleTools"].as_array().unwrap();
        assert_eq!(
            names
                .iter()
                .filter(|name| name.as_str() == Some("read_image"))
                .count(),
            1,
            "exactly one read_image registration after restart"
        );
        // The persisted B store still serves the pre-restart ref bytes after B restart.
        let pre_restart_ref = image_block_of(&split_obs[0].result);
        assert_eq!(
            image_block_of(&after_restart[0].result)["attachmentId"],
            pre_restart_ref["attachmentId"]
        );
        let post_probe =
            wait_for_probe_count(&split_home.join("probe.jsonl"), SUCCESS_CASES.len() + 1).await?;
        let expected_red_hex = hex_encode(include_bytes!("fixtures/red-8x8.png"));
        assert!(post_probe.iter().any(|record| {
            record["ref"]["attachmentId"] == pre_restart_ref["attachmentId"]
                && record["bytesHex"].as_str() == Some(expected_red_hex.as_str())
        }));
        sdk2.request("shutdown", json!({})).await?;
        drop(sdk2);
    }

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_pid));
    assert!(!process_alive(restarted.pid));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn image_byte_cap_non_image_model_no_attachments_and_contract_boundaries() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;

    // 1) Byte cap via attachment-local maxImageBytes smaller than the 74-byte PNG.
    let cap_root = temp.path().join("cap");
    let cap_work = cap_root.join("work");
    let cap_home = cap_root.join("home");
    fs::create_dir_all(&cap_work)?;
    write_fixtures(&node, &dsh_root, &cap_work)?;
    let cap_overlay = split_overlay(Some("    maxImageBytes: 32\n"), true);
    let cap_host = start_split_host(SplitHostOptions {
        temp: &cap_root,
        node: &node,
        dsh_root: &dsh_root,
        work: &cap_work,
        home: &cap_home,
        overlay_text: &cap_overlay,
        rules_value: &rules(),
        config: image_tool_fs_config(),
    })
    .await?;
    {
        let (stdin, stdout) = cap_host.take_provider_stdio().await?;
        let mut sdk = SdkClient::new(stdin, stdout);
        initialize_model(&mut sdk, &cap_work, "scripted-vision").await?;
        let obs = run_cases(&mut sdk, "session-byte-cap", &[&SUCCESS_CASES[0]]).await?;
        assert!(obs[0].is_error, "byte cap must reject: {}", obs[0].result);
        let text = error_text(&obs[0]);
        assert!(
            text.contains("32-byte limit") || text.contains("FS_TOO_LARGE"),
            "{text}"
        );
        let b_desc = cap_host.describe_provider().await?;
        assert!(
            b_desc["calls"]["dsh.fs.bytes.readBytes"]
                .as_u64()
                .unwrap_or(0)
                >= 1
        );
        assert_eq!(b_desc["calls"]["dsh.attachments.saveImage"], Value::Null);

        // Direct authorized contract calls from A's handle.
        let handle = cap_host.plugin_handle();
        let target = handle
            .call(
                "dsh.fs",
                "1",
                "resolve",
                json!({ "args": [cap_work.join("red.png"), {}] }),
                CallOptions::default(),
            )
            .await?;
        let encoded = handle
            .call(
                "dsh.fs.bytes",
                "1",
                "readBytes",
                json!({ "args": [target, null, 1024] }),
                CallOptions::default(),
            )
            .await?;
        let encoded_str = encoded
            .as_str()
            .expect("base64 string result from dsh.fs.bytes.readBytes");
        let red_png = include_bytes!("fixtures/red-8x8.png");
        assert_eq!(encoded_str, base64_encode(red_png));

        // Reverse/plain read-only dsh.fs stays unable to read bytes or write.
        let denied = handle
            .call(
                "dsh.fs",
                "1",
                "readBytes",
                json!({ "args": [target, null, 1024] }),
                CallOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code(), "permission_denied");

        let info = handle
            .call(
                "dsh.llm",
                "1",
                "resolveModelInfo",
                json!({ "args": ["mock", "scripted-vision", null] }),
                CallOptions::default(),
            )
            .await?;
        assert_eq!(info["inputModalities"], json!(["text", "image"]));

        let limits = handle
            .call(
                "dsh.attachments",
                "1",
                "imageLimits",
                json!({ "args": [] }),
                CallOptions::default(),
            )
            .await?;
        assert_eq!(limits["maxImageBytes"], json!(32));
        assert!(
            limits["mediaTypes"]
                .as_array()
                .is_some_and(|m| m.contains(&json!("image/png")))
        );

        // The native store's own maxImageBytes cap is also enforced through dsh.attachments.saveImage.
        let too_large = handle
            .call(
                "dsh.attachments",
                "1",
                "saveImage",
                json!({ "args": [{ "data": base64_encode(red_png), "mediaType": "image/png", "name": "direct.png" }] }),
                CallOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(
            too_large.to_string().contains("byte limit"),
            "{too_large:?}"
        );

        sdk.request("shutdown", json!({})).await?;
        drop(sdk);
    }
    cap_host.stop_provider().await?;
    cap_host.shutdown().await?;

    // 2) Non-image model route refuses read_image on native and split, never saving bytes.
    for split in [false, true] {
        let label = if split {
            "non-image-split"
        } else {
            "non-image-native"
        };
        let root = temp.path().join(label);
        let work = root.join("work");
        let home = root.join("home");
        fs::create_dir_all(&work)?;
        fs::create_dir_all(&home)?;
        write_fixtures(&node, &dsh_root, &work)?;
        let prompt_case = CaseSpec {
            key: "NI_CASE",
            path: "red.png",
        };
        let rules_value = json!([{
            "when": "NI_CASE",
            "calls": [call("read_image", json!({ "file_path": "red.png" }))],
            "finalText": FINAL_TEXT,
        }]);
        let requests_file = root.join("requests.jsonl");
        if split {
            let overlay = split_overlay(None, true);
            let host = start_split_host(SplitHostOptions {
                temp: &root,
                node: &node,
                dsh_root: &dsh_root,
                work: &work,
                home: &home,
                overlay_text: &overlay,
                rules_value: &rules_value,
                config: image_tool_fs_config(),
            })
            .await?;
            {
                let (stdin, stdout) = host.take_provider_stdio().await?;
                let mut sdk = SdkClient::new(stdin, stdout);
                initialize_model(&mut sdk, &work, "scripted-text").await?;
                let obs = run_cases(&mut sdk, "session-ni-split", &[&prompt_case]).await?;
                assert!(obs[0].is_error);
                assert!(
                    error_text(&obs[0]).contains("does not declare image input"),
                    "{}",
                    error_text(&obs[0])
                );
                assert_eq!(
                    host.describe_provider().await?["calls"]["dsh.attachments.saveImage"],
                    Value::Null
                );
                assert!(
                    host.describe_provider().await?["calls"]["dsh.llm.resolveModelInfo"]
                        .as_u64()
                        .unwrap_or(0)
                        >= 1
                );
                sdk.request("shutdown", json!({})).await?;
                drop(sdk);
            }
            host.stop_provider().await?;
            host.shutdown().await?;
        } else {
            let overlay_path = root.join("native-ni.yml");
            let native_ol = format!(
                "- id: tool-fs\n  config:\n    read: false\n    readImage: true\n    write: false\n    edit: false\n    applyPatch: false\n- id: tool-registry-native\n  config:\n    allow: [read_image]\n- insert:\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n{}",
                manifest_path("tests/fixtures/mock-llm.mjs").display(),
                model_overlay_config(),
            );
            fs::write(&overlay_path, native_ol)?;
            let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
            let mut child = tokio::process::Command::new(&node)
                .arg(cli)
                .args(["--profile", "sdk-minimal", "--patch"])
                .arg(&overlay_path)
                .current_dir(&work)
                .env("DSH_HOME", &home)
                .env("AIOS_DSH_ROOT", &dsh_root)
                .env("DEEPSEEK_API_KEY", "unified-adapter-image-offline")
                .env("AIOS_DSH_MOCK_REQUESTS_FILE", &requests_file)
                .env("AIOS_IMAGE_MODEL_INFO_FILE", root.join("model-info.jsonl"))
                .env("AIOS_IMAGE_RULES", serde_json::to_string(&rules_value)?)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .kill_on_drop(true)
                .spawn()?;
            {
                let mut sdk =
                    SdkClient::new(child.stdin.take().unwrap(), child.stdout.take().unwrap());
                initialize_model(&mut sdk, &work, "scripted-text").await?;
                let obs = run_cases(&mut sdk, "session-ni-native", &[&prompt_case]).await?;
                assert!(obs[0].is_error);
                assert!(error_text(&obs[0]).contains("does not declare image input"));
                sdk.request("shutdown", json!({})).await?;
                drop(sdk);
            }
            assert!(child.wait().await?.success());
        }
        let reqs = read_jsonl(&requests_file)?;
        for req in non_title_requests(&reqs) {
            let mut blocks = Vec::new();
            find_image_blocks(req, &mut blocks);
            assert!(
                blocks.is_empty(),
                "non-image model must not receive image blocks: {req}"
            );
        }
    }

    // 3) No native attachments on B: ctx.inject keeps read_image unregistered and unsaved.
    let no_att_root = temp.path().join("no-attachments");
    let no_att_work = no_att_root.join("work");
    let no_att_home = no_att_root.join("home");
    fs::create_dir_all(&no_att_work)?;
    fs::create_dir_all(&no_att_home)?;
    write_fixtures(&node, &dsh_root, &no_att_work)?;
    let no_att_rules = json!([{
        "when": "NO_ATT",
        "calls": [call("read_image", json!({ "file_path": "red.png" }))],
        "finalText": FINAL_TEXT,
    }]);
    let no_att_overlay = "- id: attachment-local\n  disabled: true\n- id: tool-fs\n  disabled: true\n- id: tool-registry-native\n  config:\n    allow: [read_image]\n- insert:\n    - id: dsh-standin\n      name: '".to_owned()
        + &manifest_path("node/standin-plugin.mjs").display().to_string()
        + &format!(
            "'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n{}",
            manifest_path("tests/fixtures/mock-llm.mjs").display(),
            model_overlay_config(),
        );
    let no_att_host = start_split_host(SplitHostOptions {
        temp: &no_att_root,
        node: &node,
        dsh_root: &dsh_root,
        work: &no_att_work,
        home: &no_att_home,
        overlay_text: &no_att_overlay,
        rules_value: &no_att_rules,
        config: image_tool_fs_config(),
    })
    .await?;
    let b_desc = no_att_host.describe_provider().await?;
    assert!(
        !b_desc["visibleTools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "read_image")
    );
    let a_desc = no_att_host.describe_plugin().await?;
    assert!(
        !a_desc["mirror"]["mirroredServices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|service| service["service"] == "dsh.attachments")
    );
    assert!(
        a_desc["mirror"]["mirroredServices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|service| service["service"] == "dsh.fs.bytes")
    );
    {
        let (stdin, stdout) = no_att_host.take_provider_stdio().await?;
        let mut sdk = SdkClient::new(stdin, stdout);
        initialize_model(&mut sdk, &no_att_work, "scripted-vision").await?;
        let case = CaseSpec {
            key: "NO_ATT",
            path: "red.png",
        };
        let obs = run_cases(&mut sdk, "session-no-att", &[&case]).await?;
        assert!(
            obs[0].is_error,
            "missing read_image must error: {}",
            obs[0].result
        );
        assert_eq!(
            no_att_host.describe_provider().await?["calls"]["dsh.attachments.saveImage"],
            Value::Null
        );
        sdk.request("shutdown", json!({})).await?;
        drop(sdk);
    }
    no_att_host.stop_provider().await?;
    no_att_host.shutdown().await?;
    Ok(())
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
