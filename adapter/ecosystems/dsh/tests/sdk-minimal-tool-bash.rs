//! Additional single-component split tests for the native persistent Bash tool.

mod common;

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use common::{SdkClient, TestResult, assistant_text, tool_events};
use serde_json::{Value, json};
use unified_adapter_dsh::{
    DshHost, ProviderWorkerOptions, SplitComponent, TOOL_BASH_MOUNT_ID, contracts,
    default_dsh_root, default_tool_bash_config, plugin_worker_spec, provider_worker_spec,
    tool_bash_mount_payload, worker_lifecycle_contract,
};
use unified_adapter_interop::{CallOptions, Interop};

const FINAL_TEXT: &str = "AIOS_DSH_SCRIPTED_BASH_FINAL_51C2";
const BASH_CONFIG_YAML: &str = "backendType: shell\n    timeoutMs: 300000\n    maxOutputChars: 16000\n    description: Run commands in a persistent bash shell. State, including the current directory and exported environment variables, persists across calls for this agent.";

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

fn mounts(description: &Value) -> &[Value] {
    description["mounts"].as_array().map_or(&[], Vec::as_slice)
}

fn scripted_commands() -> Vec<String> {
    vec![
        "export AIOS_BASH_STATE='persistent-ok'; cd /tmp; printf 'AIOS_BASH_FIRST_MARKER\\n'"
            .into(),
        "printf 'AIOS_BASH_SECOND_MARKER:%s:%s\\n' \"$PWD\" \"$AIOS_BASH_STATE\"".into(),
    ]
}

fn insert_standin() -> String {
    let standin = manifest_path("node/standin-plugin.mjs");
    format!(
        "    - id: dsh-standin\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        standin.display()
    )
}

fn insert_mock() -> String {
    let model = manifest_path("tests/fixtures/mock-llm.mjs");
    format!(
        "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          commands: !!js JSON.parse(process.env.AIOS_DSH_MOCK_BASH_COMMANDS)\n          finalText: !!js process.env.AIOS_DSH_MOCK_FINAL_TEXT\n",
        model.display()
    )
}

fn generate_scripted_overlay(directory: &Path, split: bool) -> TestResult<PathBuf> {
    let overlay = directory.join(if split {
        "sdk-minimal.bash-split.patch.yml"
    } else {
        "sdk-minimal.bash-native.patch.yml"
    });
    let component = if split {
        "- id: persistent-bash\n  disabled: true\n".to_owned()
    } else {
        format!("- id: persistent-bash\n  config:\n    {BASH_CONFIG_YAML}\n")
    };
    let standin = if split {
        insert_standin()
    } else {
        String::new()
    };
    let yaml = format!(
        "{component}- id: tool-registry-native\n  config:\n    allow: [bash]\n- insert:\n{standin}{}",
        insert_mock()
    );
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

fn generate_real_overlay(directory: &Path, split: bool) -> TestResult<PathBuf> {
    let overlay = directory.join(if split {
        "sdk-minimal.real-bash-split.patch.yml"
    } else {
        "sdk-minimal.real-bash-native.patch.yml"
    });
    let component = if split {
        "- id: persistent-bash\n  disabled: true\n".to_owned()
    } else {
        format!("- id: persistent-bash\n  config:\n    {BASH_CONFIG_YAML}\n")
    };
    let standin = if split {
        insert_standin()
    } else {
        String::new()
    };
    let yaml = format!(
        "{component}- id: tool-registry-native\n  config:\n    allow: [bash]\n- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n{}",
        if split {
            format!("- insert:\n{standin}")
        } else {
            String::new()
        }
    );
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

fn assert_single_bash_turn(notifications: &[Value], marker: &str, final_text: &str) {
    let calls = tool_events(notifications, "tool/call");
    assert_eq!(calls.len(), 1, "expected one Bash call: {calls:?}");
    assert_eq!(calls[0]["data"]["name"], "bash");
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 1, "expected one Bash result: {results:?}");
    assert_eq!(results[0]["data"]["error"], Value::Null);
    assert_eq!(results[0]["data"]["message"]["isError"], false);
    assert!(
        results[0]["data"]["message"].to_string().contains(marker),
        "Bash result does not contain {marker}: {}",
        results[0]
    );
    assert!(assistant_text(notifications).contains(final_text));
}

fn assert_bash_turn(notifications: &[Value]) {
    let calls = tool_events(notifications, "tool/call");
    assert_eq!(calls.len(), 2, "expected two Bash calls: {calls:?}");
    assert!(calls.iter().all(|call| call["data"]["name"] == "bash"));
    let results = tool_events(notifications, "tool/result");
    assert_eq!(results.len(), 2, "expected two Bash results: {results:?}");
    assert!(
        results
            .iter()
            .all(|result| result["data"]["error"].is_null())
    );
    assert!(
        results[0]["data"]["message"]
            .to_string()
            .contains("AIOS_BASH_FIRST_MARKER"),
        "unexpected first Bash result: {}",
        results[0]
    );
    assert!(
        results[1]["data"]["message"]
            .to_string()
            .contains("AIOS_BASH_SECOND_MARKER:/tmp:persistent-ok"),
        "unexpected second Bash result: {}",
        results[1]
    );
    assert!(assistant_text(notifications).contains(FINAL_TEXT));
}

async fn sdk_call(
    worker: &unified_adapter_interop::WorkerHandle,
    service: &str,
    method: &str,
    payload: Value,
) -> Result<Value, unified_adapter_interop::InteropError> {
    worker
        .call(service, "1", method, payload, CallOptions::default())
        .await
}

async fn shutdown_split(host: DshHost, mut sdk: SdkClient) -> TestResult<()> {
    let provider = host.provider_worker().await;
    host.unmount_plugin().await?;
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(provider.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "Bash provider did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_bash_native_and_split_preserve_state_and_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let commands = serde_json::to_string(&scripted_commands())?;

    // Native baseline with exactly the same tool configuration and script.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay = generate_scripted_overlay(temp.path(), false)?;
    let mut native = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay)
        .current_dir(&work)
        .env("DSH_HOME", &native_home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH M0 fixture")
        .env("DEEPSEEK_API_KEY", "unified-adapter-m0-not-a-credential")
        .env("AIOS_DSH_MOCK_BASH_COMMANDS", &commands)
        .env("AIOS_DSH_MOCK_REQUESTS_FILE", &native_requests)
        .env("AIOS_DSH_MOCK_FINAL_TEXT", FINAL_TEXT)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut sdk = SdkClient::new(native.stdin.take().unwrap(), native.stdout.take().unwrap());
    sdk.initialize(&work).await?;
    let native_notifications = sdk.run_turn("native-bash", "Run the two commands.").await?;
    assert_bash_turn(&native_notifications);
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    assert!(native.wait().await?.success());

    // Split persistent-bash only; all native PTY and directory services stay in B.
    let split_home = temp.path().join("split-home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay = generate_scripted_overlay(temp.path(), true)?;
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &split_overlay,
        dsh_home: &split_home,
        cwd: &work,
        read_path: &work,
        requests_file: &split_requests,
        final_text: FINAL_TEXT,
    });
    provider
        .env
        .insert("AIOS_DSH_MOCK_BASH_COMMANDS".into(), commands);
    let host = DshHost::start_component(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(mounts(&description)[0]["instance"], "persistent-bash");
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-bash-persistent"
    );
    assert_eq!(mounts(&description)[0]["fiberState"], 2);
    assert_eq!(
        mounts(&description)[0]["config"],
        default_tool_bash_config()
    );
    let mut services: Vec<_> = mounts(&description)[0]["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|service| service.as_str().unwrap())
        .collect();
    services.sort_unstable();
    assert_eq!(
        services,
        ["dsh.terminals", "dsh.tools", "dsh.workingDirectory"]
    );

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let split_notifications = sdk.run_turn("split-bash", "Run the two commands.").await?;
    assert_bash_turn(&split_notifications);
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["calls"]["dsh.terminals.spawn"], 1);
    assert!(
        provider_description["calls"]["dsh.terminals.startSend"]
            .as_u64()
            .unwrap_or(0)
            >= 3
    );

    let plugin_handle = host.plugin_handle();
    let error = sdk_call(
        &plugin_handle,
        "dsh.terminals",
        "signal",
        json!({ "args": [Value::Null, "pty-1", "SIGINT"] }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    let forged_agent = json!({
        "$aiosRef": {
            "kind": "handle",
            "owner": provider_snapshot.id,
            "ownerEpoch": provider_snapshot.epoch,
            "token": "forged-bash-agent",
            "sync": true,
        }
    });
    let before_list = host.describe_provider().await?["calls"]["dsh.terminals.list"]
        .as_u64()
        .unwrap_or(0);
    let error = sdk_call(
        &plugin_handle,
        "dsh.terminals",
        "list",
        json!({ "args": [forged_agent] }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "permission_denied");
    let after_list = host.describe_provider().await?["calls"]["dsh.terminals.list"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(after_list, before_list);

    // Unmount while B is alive so the native disposer must cross the bridge and
    // kill the actual PTY rather than relying on process teardown to hide it.
    let before_kill = host.describe_provider().await?["calls"]["dsh.terminals.kill"]
        .as_u64()
        .unwrap_or(0);
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    let after_kill = host.describe_provider().await?["calls"]["dsh.terminals.kill"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        after_kill > before_kill,
        "the live PTY was not explicitly killed"
    );
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(provider_snapshot.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "Bash provider did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    Ok(())
}

/// Shutdown without explicit unmount must dispose the live persistent-bash
/// fiber through A's original component unmount while B and its mirror
/// services are still live, so the real PTY receives `terminals.kill` in B.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_kills_live_persistent_pty_through_b_before_stopping_b() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let interop_root = temp.path().join("interop");
    let split_requests = temp.path().join("split-requests.jsonl");
    let overlay = generate_scripted_overlay(temp.path(), true)?;
    let kill_record = temp.path().join("terminals-kill.jsonl");
    let commands = serde_json::to_string(&[
        "export AIOS_BASH_STATE='persistent-ok'; cd /tmp; printf 'AIOS_BASH_FIRST_MARKER\\n'"
            .to_string(),
    ])?;
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &split_home,
        cwd: &work,
        read_path: &work,
        requests_file: &split_requests,
        final_text: FINAL_TEXT,
    });
    provider
        .env
        .insert("AIOS_DSH_MOCK_BASH_COMMANDS".into(), commands);
    provider.env.insert(
        "AIOS_DSH_TEST_KILL_RECORD_FILE".into(),
        kill_record.display().to_string(),
    );
    let host = DshHost::start_component(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("bash-before-shutdown", "Run the command.")
        .await?;
    assert_eq!(tool_events(&notifications, "tool/call").len(), 1);
    assert!(assistant_text(&notifications).contains(FINAL_TEXT));
    let before = host.describe_provider().await?;
    assert!(before["calls"]["dsh.terminals.spawn"].as_u64().unwrap_or(0) >= 1);
    assert!(
        before["calls"]["dsh.terminals.kill"].as_u64().unwrap_or(0) == 0,
        "PTY must still be alive right before shutdown: {before}"
    );

    // No explicit unmount_plugin() and no stop_provider(): host.shutdown() itself
    // must run A's native component unmount while B is still serving mirrors.
    host.shutdown().await?;
    drop(sdk);

    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());

    let records: Vec<Value> = std::fs::read_to_string(&kill_record)
        .map_err(|error| format!("missing B terminals.kill record: {error}"))?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert!(
        records.iter().any(|record| {
            record["service"] == "dsh.terminals"
                && record["method"] == "kill"
                && record["pid"] == provider_snapshot.pid
                && record["epoch"] == provider_snapshot.epoch
        }),
        "no live terminals.kill executed on original B before its death: {records:?}"
    );
    Ok(())
}

/// A unhealthy transport while its process is still alive (and its component
/// never host-unmounted, even if external fire-and-forget close disposal is
/// slow or failing) must make shutdown return Err while still reaping A and B.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_rejects_unhealthy_live_a_without_verified_unmount() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let interop_root = temp.path().join("interop");
    let overlay = generate_scripted_overlay(temp.path(), true)?;
    let close_flag = temp.path().join("close-a-endpoint.flag");
    let commands = serde_json::to_string(&["printf 'AIOS_BASH_FIRST_MARKER\\n'".to_string()])?;
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &split_home,
        cwd: &work,
        read_path: &work,
        requests_file: &temp.path().join("split-requests.jsonl"),
        final_text: FINAL_TEXT,
    });
    provider
        .env
        .insert("AIOS_DSH_MOCK_BASH_COMMANDS".into(), commands);
    let mut plugin_spec =
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root);
    plugin_spec.env.insert(
        "AIOS_DSH_TEST_CLOSE_ENDPOINT_FLAG".into(),
        close_flag.display().to_string(),
    );
    let host = DshHost::start_component(
        &interop_root,
        plugin_spec,
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;

    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk.run_turn("pty-before-close", "Run command.").await?;
    assert_eq!(tool_events(&notifications, "tool/call").len(), 1);
    assert!(
        host.describe_provider().await?["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    std::fs::write(&close_flag, "close")?;
    let _ = host.describe_plugin().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while host.plugin_worker().healthy {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "A endpoint did not become unhealthy after test close hook")?;

    assert!(process_alive(plugin.pid), "A process must still be alive");
    assert!(host.describe_plugin().await.is_err());
    let error = host
        .shutdown()
        .await
        .expect_err("unhealthy A with unverified mount disposal must fail shutdown");
    assert!(
        error.to_string().contains("plugin worker is not healthy"),
        "{error}"
    );
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    drop(sdk);
    Ok(())
}

/// Opt-in live model check that `exit N` resets the shell and the next call
/// starts with fresh cwd/environment on the same owner session.
async fn assert_real_shell_exit_and_fresh_turns(
    sdk: &mut SdkClient,
    session: &str,
    work: &Path,
) -> TestResult<()> {
    let exit_prompt = "Use the bash tool exactly once to run this exact command: export AIOS_REAL_BASH_RESET_VAR=stale; cd /tmp; printf 'REAL_EXIT_PRE\\n'; exit 6. Do not use any other tool. After receiving the tool result, reply exactly AIOS_REAL_BASH_EXIT6_DONE.";
    let exit_turn = sdk.run_turn(session, exit_prompt).await?;
    let exit_results = tool_events(&exit_turn, "tool/result");
    assert_eq!(exit_results.len(), 1, "expected one exit-6 bash result");
    assert_eq!(exit_results[0]["data"]["error"], Value::Null);
    assert_eq!(exit_results[0]["data"]["message"]["isError"], false);
    let exit_text = exit_results[0]["data"]["message"].to_string();
    for needle in [
        "REAL_EXIT_PRE",
        "[shell exited: code 6]",
        "The persistent bash shell was reset",
    ] {
        assert!(
            exit_text.contains(needle),
            "missing {needle} in {exit_text}"
        );
    }
    assert!(assistant_text(&exit_turn).contains("AIOS_REAL_BASH_EXIT6_DONE"));

    let fresh_prompt = "Use the bash tool exactly once to run this exact command: printf 'REAL_FRESH_PWD:%s:VAR:%s\\n' \"$PWD\" \"${AIOS_REAL_BASH_RESET_VAR-unset}\". Do not use any other tool. After receiving the tool result, reply exactly AIOS_REAL_BASH_FRESH_DONE.";
    let fresh_turn = sdk.run_turn(session, fresh_prompt).await?;
    let fresh_results = tool_events(&fresh_turn, "tool/result");
    assert_eq!(
        fresh_results.len(),
        1,
        "expected one fresh-shell bash result"
    );
    assert_eq!(fresh_results[0]["data"]["message"]["isError"], false);
    let expected_fresh = format!("REAL_FRESH_PWD:{}:VAR:unset", work.display());
    assert!(
        fresh_results[0]["data"]["message"]
            .to_string()
            .contains(&expected_fresh),
        "expected {expected_fresh} in {fresh_results:?}"
    );
    assert!(assistant_text(&fresh_turn).contains("AIOS_REAL_BASH_FRESH_DONE"));
    Ok(())
}

/// Opt-in live API evidence for the second independently split component.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_native_and_split_bash() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let marker = "AIOS_DSH_REAL_BASH_MARKER_2A81E9";
    let final_text = "AIOS_REAL_BASH_DONE";
    let prompt = format!(
        "Use the bash tool exactly once to run this exact command: printf '{marker}\\n'. Do not use any other tool. After receiving the command result, reply exactly {final_text}."
    );

    let native_home = temp.path().join("real-native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_real_overlay(temp.path(), false)?;
    let mut native = tokio::process::Command::new(&node)
        .arg(&cli)
        .args(["--profile", "sdk-minimal", "--patch"])
        .arg(&native_overlay)
        .current_dir(&work)
        .env("DSH_HOME", &native_home)
        .env("AIOS_DSH_ROOT", &dsh_root)
        .env("DSH_SYSTEM_PROMPT", "AIOS DSH M0 fixture")
        .env("DEEPSEEK_API_KEY", &api_key)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut sdk = SdkClient::new(native.stdin.take().unwrap(), native.stdout.take().unwrap());
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-native-bash", &prompt).await?;
    assert_single_bash_turn(&notifications, marker, final_text);
    assert_real_shell_exit_and_fresh_turns(&mut sdk, "real-native-bash", &work).await?;
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    assert!(native.wait().await?.success());

    let split_home = temp.path().join("real-split-home");
    let interop_root = temp.path().join("real-interop");
    std::fs::create_dir(&split_home)?;
    let split_overlay = generate_real_overlay(temp.path(), true)?;
    let unused_requests = temp.path().join("unused-real-bash-requests.jsonl");
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &split_overlay,
        dsh_home: &split_home,
        cwd: &work,
        read_path: &work,
        requests_file: &unused_requests,
        final_text: "unused-real-bash-model",
    });
    provider
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    let host = DshHost::start_component(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let description = host.describe_plugin().await?;
    assert_eq!(mounts(&description).len(), 1);
    assert_eq!(
        mounts(&description)[0]["module"],
        "@deepseek-ai/dsh-tool-bash-persistent"
    );
    assert_eq!(mounts(&description)[0]["fiberState"], 2);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-split-bash", &prompt).await?;
    assert_single_bash_turn(&notifications, marker, final_text);
    assert_real_shell_exit_and_fresh_turns(&mut sdk, "real-split-bash", &work).await?;
    let provider_description = host.describe_provider().await?;
    assert!(
        provider_description["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "shell exit reset must spawn a fresh PTY before the next command: {provider_description}"
    );
    assert!(
        provider_description["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    assert!(
        provider_description["calls"]["dsh.terminals.startSend"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    );
    let before_kill = provider_description["calls"]["dsh.terminals.kill"]
        .as_u64()
        .unwrap_or(0);
    host.unmount_plugin().await?;
    let after_kill = host.describe_provider().await?["calls"]["dsh.terminals.kill"]
        .as_u64()
        .unwrap_or(0);
    assert!(after_kill > before_kill);
    drop(sdk);
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert!(!process_alive(provider_snapshot.pid));
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, provider_snapshot.epoch + 1);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize_deepseek(&work, "deepseek-flash", 512)
        .await?;
    let notifications = sdk.run_turn("real-split-bash-restarted", &prompt).await?;
    assert_single_bash_turn(&notifications, marker, final_text);
    assert!(
        host.describe_provider().await?["calls"]["dsh.terminals.spawn"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    host.unmount_plugin().await?;
    sdk.request("shutdown", json!({})).await?;
    drop(sdk);
    tokio::time::timeout(Duration::from_secs(10), async {
        while process_alive(restarted.pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "real Bash provider did not exit after SDK shutdown")?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_bash_failure_restart_and_cleanup() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let overlay = generate_scripted_overlay(temp.path(), true)?;
    let requests = temp.path().join("requests.jsonl");
    let stop_before_send = temp.path().join("stop-before-send.flag");
    let commands = serde_json::to_string(&["printf 'AIOS_BASH_RESTART_MARKER\\n'"])?;
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &requests,
        final_text: FINAL_TEXT,
    });
    provider
        .env
        .insert("AIOS_DSH_MOCK_BASH_COMMANDS".into(), commands);
    provider.env.insert(
        "AIOS_DSH_TEST_STOP_BEFORE_TERMINAL_SEND".into(),
        stop_before_send.display().to_string(),
    );
    let host = DshHost::start_component(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk.run_turn("bash-before-stop", "Run the command.").await?;
    assert_single_bash_turn(&notifications, "AIOS_BASH_RESTART_MARKER", FINAL_TEXT);

    std::fs::write(&stop_before_send, "stop")?;
    let failing_turn = tokio::spawn(async move { sdk.run_turn("bash-stopped", "Stop now.").await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while stop_before_send.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "B did not enter the held terminals.startSend call")?;
    host.stop_provider().await?;
    assert!(failing_turn.await?.is_err());
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(first_provider.pid));
    let stopped = host.describe_plugin().await?;
    assert_eq!(mounts(&stopped).len(), 1);
    assert_eq!(stopped["mounts"][0]["fiberState"], 0);

    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.id, first_provider.id);
    assert_eq!(restarted.epoch, first_provider.epoch + 1);
    assert_ne!(restarted.pid, first_provider.pid);
    assert_eq!(mounts(&host.describe_plugin().await?).len(), 1);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let notifications = sdk
        .run_turn("bash-after-restart", "Run after restart.")
        .await?;
    assert_single_bash_turn(&notifications, "AIOS_BASH_RESTART_MARKER", FINAL_TEXT);
    shutdown_split(host, sdk).await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}

/// Explicit slow-test evidence that the native 300-second Bash timeout is not
/// truncated by the interop reference invocation's former 30-second default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "takes approximately 31 seconds"]
async fn scripted_bash_callback_exceeds_thirty_seconds() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let overlay = generate_scripted_overlay(temp.path(), true)?;
    let requests = temp.path().join("requests.jsonl");
    let commands = serde_json::to_string(&["sleep 31; printf 'AIOS_BASH_AFTER_31_SECONDS\\n'"])?;
    let mut provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &requests,
        final_text: FINAL_TEXT,
    });
    provider
        .env
        .insert("AIOS_DSH_MOCK_BASH_COMMANDS".into(), commands);
    let host = DshHost::start_component(
        &interop_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolBashPersistent,
    )
    .await?;
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let mut sdk = SdkClient::new(stdin, stdout);
    sdk.initialize(&work).await?;
    let started = std::time::Instant::now();
    let notifications = sdk
        .run_turn("bash-long-running", "Run the slow command.")
        .await?;
    assert!(started.elapsed() >= Duration::from_secs(30));
    assert_single_bash_turn(&notifications, "AIOS_BASH_AFTER_31_SECONDS", FINAL_TEXT);
    shutdown_split(host, sdk).await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(provider_snapshot.pid));
    assert!(!interop_root.join(&plugin.id).exists());
    assert!(!interop_root.join(&provider_snapshot.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bash_worker_config_admission_and_valid_custom_values() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let interop = Interop::new(temp.path().join("interop"))?;
    let worker = interop
        .spawn(plugin_worker_spec(
            &node,
            &manifest_path("node/worker.mjs"),
            temp.path(),
            &dsh_root,
        ))
        .await?;
    interop.bind_remote(worker.id(), worker.id(), worker_lifecycle_contract())?;
    let call_options = || CallOptions {
        timeout: Some(Duration::from_secs(15)),
        parent_request_id: None,
    };
    let invalid_configs = vec![
        Value::Null,
        json!([]),
        json!("shell"),
        json!(42),
        json!(true),
        json!({ "unknown": 1 }),
        json!({ "shellPath": "/bin/bash" }),
        json!({ "backend": "shell" }),
        // backendType
        json!({ "backendType": "" }),
        json!({ "backendType": "   " }),
        json!({ "backendType": "\n\t" }),
        json!({ "backendType": null }),
        json!({ "backendType": 123 }),
        json!({ "backendType": true }),
        json!({ "backendType": [] }),
        // timeoutMs
        json!({ "timeoutMs": 0 }),
        json!({ "timeoutMs": -1 }),
        json!({ "timeoutMs": 1.5 }),
        json!({ "timeoutMs": "300000" }),
        json!({ "timeoutMs": null }),
        json!({ "timeoutMs": true }),
        json!({ "timeoutMs": 9007199254740992u64 }),
        // maxOutputChars
        json!({ "maxOutputChars": 0 }),
        json!({ "maxOutputChars": -16 }),
        json!({ "maxOutputChars": 16.25 }),
        json!({ "maxOutputChars": "16000" }),
        json!({ "maxOutputChars": null }),
        json!({ "maxOutputChars": false }),
        json!({ "maxOutputChars": 9007199254740992u64 }),
        // description
        json!({ "description": "" }),
        json!({ "description": "   " }),
        json!({ "description": "\t\n " }),
        json!({ "description": null }),
        json!({ "description": 123 }),
        json!({ "description": true }),
        json!({ "description": [] }),
        // Mixed valid defaults with one invalid field must not partially mount.
        json!({ "backendType": "shell", "timeoutMs": 0, "maxOutputChars": 100, "description": "ok" }),
    ];
    for config in invalid_configs {
        let mut payload = tool_bash_mount_payload();
        payload["config"] = config.clone();
        let error = worker
            .call(
                contracts::WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                payload,
                call_options(),
            )
            .await
            .expect_err("invalid bash config must be rejected: {config}");
        assert_eq!(error.code(), "invalid_request", "config {config}: {error}");
    }
    async fn describe(
        worker: &unified_adapter_interop::WorkerHandle,
    ) -> Result<Value, unified_adapter_interop::InteropError> {
        sdk_call(
            worker,
            contracts::WORKER_MOUNT_CONTRACT,
            "describe",
            json!({}),
        )
        .await
    }
    let after_invalid = describe(&worker).await?;
    assert_eq!(after_invalid["mounts"], json!([]));
    assert_eq!(after_invalid["nativeDependencies"], json!([]));

    // Valid default (empty override), partial override, and full custom override values.
    let mut partial_expected = default_tool_bash_config();
    partial_expected["maxOutputChars"] = json!(2048);
    let custom = json!({
        "backendType": "shell",
        "timeoutMs": 4321,
        "maxOutputChars": 999,
        "description": "Custom bash description for admission",
    });
    for (supplied, expected) in [
        (json!({}), default_tool_bash_config()),
        (json!({ "maxOutputChars": 2048 }), partial_expected),
        (custom.clone(), custom.clone()),
    ] {
        let mut payload = tool_bash_mount_payload();
        payload["config"] = supplied;
        let mounted = worker
            .call(
                contracts::WORKER_MOUNT_CONTRACT,
                "1",
                "mount",
                payload,
                call_options(),
            )
            .await?;
        assert_eq!(mounted["instance"], TOOL_BASH_MOUNT_ID);
        assert_eq!(mounted["config"], expected);
        let described = describe(&worker).await?;
        assert_eq!(described["mounts"].as_array().map(Vec::len), Some(1));
        assert_eq!(described["mounts"][0]["config"], expected);
        worker
            .call(
                contracts::WORKER_MOUNT_CONTRACT,
                "1",
                "unmount",
                json!({ "instance": TOOL_BASH_MOUNT_ID }),
                call_options(),
            )
            .await?;
        assert_eq!(describe(&worker).await?["mounts"], json!([]));
    }

    // Rust configured-host admission propagates worker invalid_request and cleans up.
    let error = DshHost::start_component_configured(
        temp.path().join("configured-invalid"),
        plugin_worker_spec(
            &node,
            &manifest_path("node/worker.mjs"),
            temp.path(),
            &dsh_root,
        ),
        plugin_worker_spec(
            &node,
            &manifest_path("node/worker.mjs"),
            temp.path(),
            &dsh_root,
        ),
        SplitComponent::ToolBashPersistent,
        json!({ "timeoutMs": 0 }),
    )
    .await
    .err()
    .expect("start_component_configured must reject invalid bash timeoutMs");
    assert!(
        error.to_string().contains("timeoutMs") || error.to_string().contains("invalid_request"),
        "unexpected configured mount error: {error}"
    );

    let pid = worker.pid();
    interop.shutdown().await?;
    assert!(!process_alive(pid));
    Ok(())
}
