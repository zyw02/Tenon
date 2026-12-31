//! Live native baseline for sdk-minimal's default image tool.

#[allow(dead_code)]
#[path = "common/mod.rs"]
mod common;

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use common::{SdkClient, TestResult, assistant_text, tool_events};
use serde_json::{Value, json};
use unified_adapter_dsh::{default_dsh_root, plugin_worker_spec, provider_worker_spec};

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

/// Native baseline used to compare the split below. The native-only result is
/// never used by itself as image compatibility evidence.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_native_read_image() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let image = work.join("red.png");
    std::fs::write(&image, include_bytes!("fixtures/red-8x8.png"))?;
    let overlay = temp.path().join("sdk-minimal.read-image.patch.yml");
    std::fs::write(
        &overlay,
        "- id: tool-fs\n  config:\n    read: false\n    readImage: true\n    write: false\n    edit: false\n    applyPatch: false\n- id: tool-registry-native\n  config:\n    allow: [read_image]\n",
    )?;
    let mut native = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&overlay)
        .current_dir(&work)
        .env("DSH_HOME", &home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DEEPSEEK_API_KEY", &api_key)
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH M0 fixture")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let pid = native.id().unwrap();
    let mut sdk = SdkClient::new(native.stdin.take().unwrap(), native.stdout.take().unwrap());
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let prompt = format!(
        "Use the read_image tool exactly once to inspect {}. Do not use read, bash, or any other tool. After receiving the image tool result, reply exactly AIOS_REAL_IMAGE_DONE.",
        image.display()
    );
    let notifications = sdk.run_turn("real-native-read-image", &prompt).await?;
    let calls = tool_events(&notifications, "tool/call");
    assert_eq!(calls.len(), 1, "expected one image call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "read_image");
    let results = tool_events(&notifications, "tool/result");
    assert_eq!(results.len(), 1, "expected one image result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_eq!(results[0]["data"]["message"]["isError"], false);
    let content = results[0]["data"]["message"]["content"]
        .as_array()
        .expect("image result content must be an array");
    let image_block = content
        .iter()
        .find(|block| block["type"] == "image")
        .expect("image result must contain an image block");
    assert_eq!(image_block["attachment"]["mediaType"], "image/png");
    assert!(
        image_block["attachment"]["attachmentId"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(image_block["attachment"]["width"], 8);
    assert_eq!(image_block["attachment"]["height"], 8);
    assert!(assistant_text(&notifications).contains("AIOS_REAL_IMAGE_DONE"));
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    assert!(native.wait().await?.success());
    assert!(!process_alive(pid));
    Ok(())
}

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

/// Ignored live native + split + B-restarted read_image coverage using real DeepSeek.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_native_split_and_restarted_read_image() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let image = work.join("red.png");
    std::fs::write(&image, include_bytes!("fixtures/red-8x8.png"))?;
    let prompt = format!(
        "Use the read_image tool exactly once to inspect {}. Do not use read, bash, or any other tool. After receiving the image tool result, reply exactly AIOS_REAL_IMAGE_DONE.",
        image.display()
    );

    fn assert_image_turn(notifications: &[serde_json::Value]) {
        let calls = tool_events(notifications, "tool/call");
        assert_eq!(calls.len(), 1, "expected one image call: {calls:?}");
        assert_eq!(calls[0]["data"]["name"], "read_image");
        let results = tool_events(notifications, "tool/result");
        assert_eq!(results.len(), 1, "expected one image result: {results:?}");
        assert_eq!(results[0]["data"]["error"], serde_json::Value::Null);
        assert_eq!(results[0]["data"]["message"]["isError"], false);
        let content = results[0]["data"]["message"]["content"]
            .as_array()
            .expect("image result content must be an array");
        let image_block = content
            .iter()
            .find(|block| block["type"] == "image")
            .expect("image result must contain an image block");
        assert_eq!(image_block["attachment"]["mediaType"], "image/png");
        assert!(
            image_block["attachment"]["attachmentId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        assert_eq!(image_block["attachment"]["width"], 8);
        assert_eq!(image_block["attachment"]["height"], 8);
        assert!(assistant_text(notifications).contains("AIOS_REAL_IMAGE_DONE"));
    }

    // Native leg with the official native tool-fs + attachment-local + DeepSeek route.
    let native_overlay = temp.path().join("native.read-image.yml");
    std::fs::write(
        &native_overlay,
        "- id: tool-fs\n  config:\n    read: false\n    readImage: true\n    write: false\n    edit: false\n    applyPatch: false\n- id: tool-registry-native\n  config:\n    allow: [read_image]\n",
    )?;
    let mut native = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay)
        .current_dir(&work)
        .env("DSH_HOME", &home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DEEPSEEK_API_KEY", &api_key)
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH M0 fixture")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    {
        let mut sdk = SdkClient::new(native.stdin.take().unwrap(), native.stdout.take().unwrap());
        sdk.initialize_deepseek(&work, "deepseek-flash", 512)
            .await?;
        let native_turn = sdk.run_turn("real-native-image-leg", &prompt).await?;
        assert_image_turn(&native_turn);
        sdk.request("shutdown", serde_json::json!({})).await?;
        drop(sdk);
    }
    assert!(native.wait().await?.success());

    // Split leg: read_image runs in A; fs.bytes, attachments and llm mirror from B.
    let standin = manifest_path("node/standin-plugin.mjs");
    let split_overlay = temp.path().join("split.read-image.yml");
    std::fs::write(
        &split_overlay,
        format!(
            "- id: tool-fs\n  disabled: true\n- id: tool-registry-native\n  config:\n    allow: [read_image]\n- insert:\n    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n",
            standin.display()
        ),
    )?;
    let mut provider = provider_worker_spec(unified_adapter_dsh::ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &split_overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &image,
        requests_file: &temp.path().join("unused.jsonl"),
        final_text: "unused",
    });
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let host = unified_adapter_dsh::DshHost::start_component_configured(
        temp.path().join("interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        unified_adapter_dsh::SplitComponent::ToolFs,
        serde_json::json!({
            "read": false, "readImage": true, "write": false, "edit": false, "applyPatch": false,
        }),
    )
    .await?;
    let first_provider = host.provider_worker().await;
    {
        let (stdin, stdout) = host.take_provider_stdio().await?;
        let mut sdk = SdkClient::new(stdin, stdout);
        sdk.initialize_deepseek(&work, "deepseek-flash", 512)
            .await?;
        let split_turn = sdk.run_turn("real-split-image-leg", &prompt).await?;
        assert_image_turn(&split_turn);
        drop(sdk);
    }
    host.stop_provider().await?;
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    {
        let (stdin, stdout) = host.take_provider_stdio().await?;
        let mut sdk2 = SdkClient::new(stdin, stdout);
        sdk2.initialize_deepseek(&work, "deepseek-flash", 512)
            .await?;
        let restarted_turn = sdk2
            .run_turn("real-restarted-split-image-leg", &prompt)
            .await?;
        assert_image_turn(&restarted_turn);
        sdk2.request("shutdown", serde_json::json!({})).await?;
        drop(sdk2);
    }
    host.stop_provider().await?;
    host.shutdown().await?;
    Ok(())
}
