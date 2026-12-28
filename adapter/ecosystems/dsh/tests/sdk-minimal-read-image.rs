//! Live native baseline for sdk-minimal's default image tool.

#[allow(dead_code)]
#[path = "common/mod.rs"]
mod common;

use std::{path::PathBuf, process::Command};

use common::{SdkClient, TestResult, assistant_text, tool_events};
use serde_json::{Value, json};
use unified_adapter_dsh::default_dsh_root;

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

/// This is deliberately native-only. The current A worker has no attachment or
/// blob contract, so a text-read split must not be presented as image parity.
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
