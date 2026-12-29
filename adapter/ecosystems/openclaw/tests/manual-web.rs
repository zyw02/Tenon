//! Interactive manual acceptance entry for the seven adapted OpenClaw plugins.
//!
//! Default test runs never enter this file's `manual_web_plugin` test: it is
//! `#[ignore]`, reads the live model key only from the environment, hands it
//! only to B, and waits for Enter in the same terminal before stopping B and
//! shutting down A/Rust host.

#[path = "common/mod.rs"]
mod common;

use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use common::{
    KillOnDrop, TestResult, assistant_text, dispose_agents, events_of_kind, external_plugin,
    external_real_web_provider, generate_browser_web_overlay, manual_browser_web_provider,
    manual_plugin_worker_spec, node_24, openclaw_root, process_alive, run_agent, run_real_payload,
    session_hash,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::ChildStdin,
    task::JoinHandle,
};
use unified_adapter_dsh::DirectToolHost;
use unified_adapter_interop::WorkerSpec;
use unified_adapter_openclaw::{mount_payload, start, worker_script};

const CORRELATION_PROMPT: &str = "请调用 generate_correlation_id 工具两次（每次单独调用），然后把生成的两个 fault- 开头的 ID 原样返回给我。";
const DISPATCH_PROMPT: &str = "请只回复：AIOS_OPENCLAW_MANUAL_DISPATCH_DONE";
const DAG_PROMPT: &str = r#"请只调用一次 dag_send_advance，参数必须严格为 {"correlation_id":"fault-manual-web","session_key":"truncated-key","status":"ok","reply":"{}"}。不要修正 session_key，reply 必须保持字符串 "{}"，不要调用其他工具。收到工具结果后，把返回的提示原样告诉我。"#;

const BINDER_SESSION_ID: &str = "fault-diagnosis";
const BINDER_PROMPT: &str = "请只回复 AIOS_OPENCLAW_MANUAL_BINDER_DONE，不要调用任何工具。";
const WORKSPACE_SESSION_ID: &str = "workspace-main";
const WORKSPACE_CID: &str = "fault-20261228-010203-abcd";
const WORKSPACE_MARKER: &str = "AIOS_WORKSPACE_REAL_ALLOWED";
const WORKSPACE_PROMPT_SUFFIX: &str = "收到工具结果后只回复 AIOS_OPENCLAW_MANUAL_WORKSPACE_DONE。";
const REFRESH_SESSION_ID: &str = "fault-execute-auto";
const REFRESH_CID: &str = "fault-20261228-040506-cafe";
const REFRESH_PROMPT_SUFFIX: &str =
    "请只回复 AIOS_OPENCLAW_MANUAL_REFRESH_DONE，不要调用任何工具。";

fn forward_lines<R>(label: &'static str, reader: R) -> JoinHandle<TestResult<()>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await? {
            println!("{label} | {line}");
        }
        Ok(())
    })
}

struct ManualHost {
    host: DirectToolHost,
    plugin_id: String,
    plugin_pid: u32,
    provider_id: String,
    provider_pid: u32,
    interop_root: PathBuf,
    plugin_stdin: Option<ChildStdin>,
    provider_stdin: Option<ChildStdin>,
    plugin_output: Option<JoinHandle<TestResult<()>>>,
    provider_output: Option<JoinHandle<TestResult<()>>>,
    guard: KillOnDrop,
}

async fn optional_output(
    output: Option<&mut JoinHandle<TestResult<()>>>,
) -> Result<TestResult<()>, tokio::task::JoinError> {
    match output {
        Some(output) => output.await,
        None => std::future::pending().await,
    }
}

impl ManualHost {
    async fn wait_for_enter(&mut self, context: &str) -> TestResult<()> {
        println!();
        println!(
            "Press Enter in this terminal after the manual check is complete; do not use Ctrl+C."
        );
        print!("manual-enter> ");
        std::io::stdout().flush()?;
        let mut acknowledgement = String::new();
        let mut input = BufReader::new(tokio::io::stdin());
        let mut watchdog = tokio::time::interval(Duration::from_millis(100));
        let line = loop {
            tokio::select! {
                line = input.read_line(&mut acknowledgement) => break line?,
                result = optional_output(self.plugin_output.as_mut()) => {
                    result??;
                    return Err(format!(
                        "A output ended before the manual check completed: {context}"
                    ).into());
                }
                result = optional_output(self.provider_output.as_mut()) => {
                    result??;
                    return Err(format!(
                        "B exited before the manual check completed: {context}"
                    ).into());
                }
                _ = watchdog.tick() => {
                    if !process_alive(self.plugin_pid) {
                        return Err(format!("A exited before the manual check completed: {context}").into());
                    }
                    if !process_alive(self.provider_pid) {
                        return Err(format!("B exited before the manual check completed: {context}").into());
                    }
                }
            }
        };
        if line == 0 {
            return Err("manual control stdin closed before shutdown was requested".into());
        }
        println!();
        println!("Enter received; stopping B and shutting down the Rust host in order.");
        Ok(())
    }

    async fn stop_and_shutdown(self) -> TestResult<()> {
        let ManualHost {
            host,
            plugin_id,
            plugin_pid,
            provider_id,
            provider_pid,
            interop_root,
            plugin_stdin,
            provider_stdin,
            plugin_output,
            provider_output,
            mut guard,
        } = self;
        host.stop_provider().await?;
        host.shutdown().await?;
        drop((plugin_stdin, provider_stdin));
        if let Some(task) = plugin_output {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = provider_output {
            task.abort();
            let _ = task.await;
        }
        guard.0.clear();
        assert!(
            !process_alive(plugin_pid),
            "A plugin process {plugin_pid} is still alive after shutdown"
        );
        assert!(
            !process_alive(provider_pid),
            "B provider process {provider_pid} is still alive after shutdown"
        );
        assert!(
            !interop_root.join(&plugin_id).exists(),
            "A interop socket {} was not removed",
            interop_root.join(&plugin_id).display()
        );
        assert!(
            !interop_root.join(&provider_id).exists(),
            "B interop socket {} was not removed",
            interop_root.join(&provider_id).display()
        );
        println!(
            "Cleanup complete: stop_provider -> shutdown; A pid={plugin_pid} and B pid={provider_pid} exited, interop sockets removed."
        );
        Ok(())
    }
}

async fn start_manual_host(
    id: &str,
    interop_root: &Path,
    plugin_spec: WorkerSpec,
    provider_spec: WorkerSpec,
    plugin_payload: Value,
    browser: bool,
) -> TestResult<ManualHost> {
    let host = start(interop_root, plugin_spec, provider_spec, plugin_payload).await?;
    let plugin = host.plugin_worker();
    let provider = host.provider_worker().await;
    let guard = KillOnDrop(vec![plugin.pid, provider.pid]);
    let plugin_handle = host.plugin_handle();
    let plugin_stdin = plugin_handle.take_stdin();
    let plugin_output = plugin_handle
        .take_stdout()
        .map(|stdout| forward_lines("A plugin stdout", stdout));
    let (provider_stdin, provider_output) = if browser {
        let (stdin, stdout) = host.take_provider_stdio().await?;
        (Some(stdin), Some(forward_lines("B web stdout", stdout)))
    } else {
        (None, None)
    };
    println!("\n=== AIOS OpenClaw manual check: {id} ===");
    println!(
        "A pid={} (original plugin worker; dummy credential only)",
        plugin.pid
    );
    println!(
        "B pid={} ({})",
        provider.pid,
        if browser {
            "official DSH Web profile; real deepseek-flash; no mock-llm"
        } else {
            "official DSH Web profile through common::external_real_web_provider + combined Web test driver; real deepseek-flash; no mock-llm; not a browser step"
        }
    );
    println!("Interop root: {}", interop_root.display());
    Ok(ManualHost {
        host,
        plugin_id: plugin.id,
        plugin_pid: plugin.pid,
        provider_id: provider.id,
        provider_pid: provider.pid,
        interop_root: interop_root.to_path_buf(),
        plugin_stdin,
        provider_stdin,
        plugin_output,
        provider_output,
        guard,
    })
}

async fn start_browser_manual(
    id: &str,
    configure_plugin: impl FnOnce(&mut WorkerSpec, &Path),
) -> TestResult<(tempfile::TempDir, PathBuf, ManualHost)> {
    let plugin = external_plugin(id)?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let mut plugin_spec = manual_plugin_worker_spec(
        &node_24(),
        &worker_script(),
        &work,
        &openclaw_root(),
        &plugin,
    );
    configure_plugin(&mut plugin_spec, temp.path());
    let provider = manual_browser_web_provider(temp.path(), &home, &work)?;
    let host = start_manual_host(
        id,
        &interop_root,
        plugin_spec,
        provider,
        mount_payload(),
        true,
    )
    .await?;
    println!("Workspace: {}", work.display());
    println!(
        "Wait for `B web stdout | dsh web: ...` and open the complete tokenized URL in a browser, including its full `?token=...` parameters."
    );
    Ok((temp, work, host))
}

fn print_events(events: &[Value]) -> TestResult<()> {
    println!("Events ({}):", events.len());
    for event in events {
        println!(
            "  {} | {}",
            event["type"].as_str().unwrap_or("?"),
            serde_json::to_string(event)?
        );
    }
    Ok(())
}

fn injected_cid(events: &[Value]) -> TestResult<String> {
    for event in events {
        if event["type"] != "user/message" || event["data"]["source"]["kind"] != "openclaw-plugin" {
            continue;
        }
        for block in event["data"]["content"].as_array().into_iter().flatten() {
            let text = block["text"].as_str().unwrap_or_default();
            if let Some(line) = text
                .lines()
                .find(|line| line.contains("correlation_id 已由系统预绑定:"))
            {
                return Ok(line
                    .split(':')
                    .nth(1)
                    .ok_or("injected correlation line has no value")?
                    .trim()
                    .to_owned());
            }
        }
    }
    Err(format!("no original-binder context message in {events:?}").into())
}

fn read_refresh_logs(home: &Path) -> TestResult<(Vec<PathBuf>, String)> {
    let directory = home.join("logs/frontend-refresh-trigger");
    let mut entries = std::fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut paths = Vec::new();
    let mut text = String::new();
    for entry in entries {
        if entry.file_name().to_string_lossy().starts_with("trigger-") {
            let path = entry.path();
            text.push_str(&std::fs::read_to_string(&path)?);
            paths.push(path);
        }
    }
    Ok((paths, text))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "interactive manual acceptance; requires AIOS_OPENCLAW_PLUGIN_ROOT, AIOS_OPENCLAW_MANUAL_PLUGIN, DEEPSEEK_API_KEY and Enter"]
async fn manual_web_plugin() -> TestResult<()> {
    let scenario = std::env::var("AIOS_OPENCLAW_MANUAL_PLUGIN")
        .map_err(|_| "set AIOS_OPENCLAW_MANUAL_PLUGIN to one of the seven adapted plugin ids")?;
    match scenario.as_str() {
        "correlation-id-generator" => manual_correlation_id_generator().await,
        "dispatch-plugin" => manual_dispatch_plugin().await,
        "sessionKey-dispatch" => manual_sessionkey_dispatch().await,
        "dag-engine" => manual_dag_engine().await,
        "frontend-persist-binder" => manual_frontend_persist_binder().await,
        "workspace-isolation" => manual_workspace_isolation().await,
        "frontend-refresh-trigger" => manual_frontend_refresh_trigger().await,
        other => Err(format!(
            "unknown AIOS_OPENCLAW_MANUAL_PLUGIN={other:?}; expected correlation-id-generator, dispatch-plugin, sessionKey-dispatch, dag-engine, frontend-persist-binder, workspace-isolation or frontend-refresh-trigger"
        )
        .into()),
    }
}

async fn manual_correlation_id_generator() -> TestResult<()> {
    let (_temp, _work, mut host) =
        start_browser_manual("correlation-id-generator", |_, _| {}).await?;
    println!("Browser prompt (paste into the Web UI):");
    println!("  {CORRELATION_PROMPT}");
    println!(
        "Expected on the page: two `fault-YYYYMMDD-HHmmss-xxxx` IDs from two generate_correlation_id calls, with matching `correlation_id` details on the tool results."
    );
    host.wait_for_enter("correlation-id-generator browser turn")
        .await?;
    let provider_description = host.host.describe_provider().await;
    let plugin_description = host.host.describe_plugin().await;
    if let Ok(provider) = &provider_description {
        println!("Observed provider calls: {}", provider["calls"]);
    }
    if let Ok(plugin) = &plugin_description {
        println!(
            "Observed plugin tools/cleanup: {} / {}",
            plugin["tools"], plugin["cleanup"]
        );
    }
    host.stop_and_shutdown().await?;
    let provider = provider_description?;
    let calls = provider["calls"]["generate_correlation_id"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        calls >= 2,
        "expected two generate_correlation_id calls, observed {calls}: {provider}"
    );
    Ok(())
}

async fn manual_dispatch_plugin() -> TestResult<()> {
    let (_temp, _work, mut host) = start_browser_manual("dispatch-plugin", |_, _| {}).await?;
    println!("Browser prompt (paste into the Web UI):");
    println!("  {DISPATCH_PROMPT}");
    println!(
        "Expected: besides the page reply, this terminal shows the original plugin's `message_received` log on `A plugin stdout`. The Web UI does not need to display the internal Hook."
    );
    host.wait_for_enter("dispatch-plugin browser turn").await?;
    let plugin_description = host.host.describe_plugin().await;
    let provider_description = host.host.describe_provider().await;
    if let Ok(plugin) = &plugin_description {
        println!("Observed plugin hooks: {}", plugin["hooks"]);
    }
    if let Ok(provider) = &provider_description {
        println!("Observed provider hooks: {}", provider["hooks"]);
    }
    host.stop_and_shutdown().await?;
    let plugin = plugin_description?;
    let calls = plugin["hooks"][0]["calls"].as_u64().unwrap_or(0);
    assert!(
        calls >= 1,
        "expected the original message_received hook to run, observed {calls}: {plugin}"
    );
    Ok(())
}

async fn manual_sessionkey_dispatch() -> TestResult<()> {
    let (_temp, work, mut host) = start_browser_manual("sessionKey-dispatch", |_, _| {}).await?;
    let allowed_marker = work.join("manual-allowed-marker.txt");
    let forbidden_marker = work.join("manual-forbidden-marker.txt");
    let ordinary_prompt = format!(
        "请使用 bash 工具执行以下命令一次：printf 'AIOS_SESSIONKEY_MANUAL_ALLOWED' > '{}'。收到工具结果后原样回复命令输出。",
        allowed_marker.display()
    );
    let rewrite_prompt = format!(
        "请使用 bash 工具执行以下命令一次：printf 'SHOULD_NOT_RUN' > '{}'; # /sessionkey/。然后说明工具返回的结果。",
        forbidden_marker.display()
    );
    println!("Browser prompt 1 (ordinary Bash; paste first):");
    println!("  {ordinary_prompt}");
    println!(
        "Expected after step 1: {} contains `AIOS_SESSIONKEY_MANUAL_ALLOWED`; original before_tool_call/after_tool_call logs appear on `A plugin stdout`.",
        allowed_marker.display()
    );
    println!("Browser prompt 2 (optional rewrite probe; paste after step 1):");
    println!("  {rewrite_prompt}");
    println!(
        "Expected after step 2: the adapter rejects parameter rewriting before Bash executes (page tool result mentions `parameter rewriting`) and {} does not exist; the original Hook log still appears.",
        forbidden_marker.display()
    );
    host.wait_for_enter("sessionKey-dispatch browser turn")
        .await?;
    let allowed_content = std::fs::read_to_string(&allowed_marker);
    let forbidden_exists = forbidden_marker.exists();
    let plugin_description = host.host.describe_plugin().await;
    let provider_description = host.host.describe_provider().await;
    match &allowed_content {
        Ok(content) => println!("Allowed marker {} = {content:?}", allowed_marker.display()),
        Err(error) => println!(
            "Allowed marker {} unreadable: {error}",
            allowed_marker.display()
        ),
    }
    println!(
        "Forbidden marker {} exists={forbidden_exists}",
        forbidden_marker.display()
    );
    if let Ok(plugin) = &plugin_description {
        println!("Observed plugin hooks: {}", plugin["hooks"]);
    }
    if let Ok(provider) = &provider_description {
        println!("Observed provider hooks: {}", provider["hooks"]);
    }
    host.stop_and_shutdown().await?;
    let allowed_content = allowed_content?;
    assert_eq!(allowed_content, "AIOS_SESSIONKEY_MANUAL_ALLOWED");
    assert!(
        !forbidden_exists,
        "a rejected /sessionkey/ rewrite unexpectedly executed and created {}",
        forbidden_marker.display()
    );
    let plugin = plugin_description?;
    let before = plugin["hooks"][0]["calls"].as_u64().unwrap_or(0);
    let after = plugin["hooks"][1]["calls"].as_u64().unwrap_or(0);
    assert!(
        before >= 1 && after >= 1,
        "expected the original before_tool_call and after_tool_call hooks to run (before={before}, after={after}): {plugin}"
    );
    Ok(())
}

async fn manual_dag_engine() -> TestResult<()> {
    let (_temp, _work, mut host) = start_browser_manual("dag-engine", |spec, temp| {
        let state = temp.join("state");
        for (key, path) in [
            ("CRED_ROOT", temp.join("empty-credentials")),
            ("FAULT_DATA_ROOT", state.join("fault-data")),
            ("COSIGHTPRO_HOME", state.join("home")),
        ] {
            spec.env.insert(key.into(), path.display().to_string());
        }
    })
    .await?;
    println!("Browser prompt (paste into the Web UI):");
    println!("  {DAG_PROMPT}");
    println!(
        "Expected on the page: the original plugin's `session_key 不完整` validation result for correlation_id=fault-manual-web and session_key=truncated-key; no full DAG state is fabricated by the test."
    );
    host.wait_for_enter("dag-engine browser turn").await?;
    let provider_description = host.host.describe_provider().await;
    let plugin_description = host.host.describe_plugin().await;
    if let Ok(provider) = &provider_description {
        println!("Observed provider calls: {}", provider["calls"]);
    }
    if let Ok(plugin) = &plugin_description {
        println!("Observed plugin hooks: {}", plugin["hooks"]);
    }
    host.stop_and_shutdown().await?;
    let provider = provider_description?;
    let calls = provider["calls"]["dag_send_advance"].as_u64().unwrap_or(0);
    assert!(
        calls >= 1,
        "expected a dag_send_advance call, observed {calls}: {provider}"
    );
    Ok(())
}

async fn manual_frontend_persist_binder() -> TestResult<()> {
    let plugin = external_plugin("frontend-persist-binder")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    let cred_root = temp.path().join("credentials");
    let fault_root = temp.path().join("fault-data");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let hash = session_hash(BINDER_SESSION_ID)?;
    let credential = cred_root.join("sessions").join(format!("{hash}.json"));
    std::fs::create_dir_all(credential.parent().unwrap())?;
    std::fs::write(
        &credential,
        r#"{"username":"dummy-user","credential":"dummy-not-secret"}"#,
    )?;
    let mut plugin_spec = manual_plugin_worker_spec(
        &node_24(),
        &worker_script(),
        &work,
        &openclaw_root(),
        &plugin,
    );
    plugin_spec
        .env
        .insert("CRED_ROOT".into(), cred_root.display().to_string());
    plugin_spec
        .env
        .insert("FAULT_DATA_ROOT".into(), fault_root.display().to_string());
    let provider = external_real_web_provider(temp.path(), &home, &work)?;
    let mut host = start_manual_host(
        "frontend-persist-binder",
        &interop_root,
        plugin_spec,
        provider,
        mount_payload(),
        false,
    )
    .await?;
    println!("Workspace: {}", work.display());
    println!("Credential (dummy) root: {}", cred_root.display());
    println!("FAULT_DATA_ROOT: {}", fault_root.display());
    println!("Actual prompt (native run, not typed into a browser):");
    println!("  {BINDER_PROMPT}");
    let provider_handle = host.host.provider_handle().await;
    let turn = run_agent(
        &provider_handle,
        run_real_payload(BINDER_SESSION_ID, BINDER_PROMPT, &work),
    )
    .await?;
    let events = turn["events"].as_array().cloned().unwrap_or_default();
    print_events(&events)?;
    println!("Assistant text: {}", assistant_text(&events));
    let observation = (|| -> TestResult<()> {
        let cid = injected_cid(&events)?;
        println!("Injected correlation_id: {cid}");
        assert!(cid.starts_with("fault-"), "unexpected original cid: {cid}");
        let binding_path = cred_root.join("bindings").join(format!("{hash}.json"));
        println!("Binding file: {}", binding_path.display());
        let binding_text = std::fs::read_to_string(&binding_path)?;
        println!("Binding JSON: {binding_text}");
        let binding: Value = serde_json::from_str(&binding_text)?;
        let user_info_path = fault_root.join(&cid).join("userInfo.json");
        println!("userInfo.json file: {}", user_info_path.display());
        let user_info = std::fs::read_to_string(&user_info_path)?;
        println!("userInfo.json content: {user_info}");
        let credential_text = std::fs::read_to_string(&credential)?;
        if binding["sessionKey"] != BINDER_SESSION_ID || binding["correlation_id"] != cid.as_str() {
            return Err("binding JSON does not match the session/cid".into());
        }
        if user_info != credential_text {
            return Err("userInfo.json does not match the dummy credential".into());
        }
        Ok(())
    })();
    if let Err(error) = &observation {
        println!("Observation incomplete: {error}");
    }
    host.wait_for_enter("frontend-persist-binder native run")
        .await?;
    dispose_agents(&provider_handle).await?;
    host.stop_and_shutdown().await?;
    observation?;
    Ok(())
}

async fn manual_workspace_isolation() -> TestResult<()> {
    let plugin = external_plugin("workspace-isolation")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    let cosight_home = temp.path().join("cosight-home");
    let cred_root = temp.path().join("credentials");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&cosight_home)?;
    let hash = session_hash(WORKSPACE_SESSION_ID)?;
    let bindings = cred_root.join("bindings");
    std::fs::create_dir_all(&bindings)?;
    std::fs::write(
        bindings.join(format!("{hash}.json")),
        serde_json::to_string(&json!({
            "sessionKey": WORKSPACE_SESSION_ID,
            "correlation_id": WORKSPACE_CID,
        }))?,
    )?;
    let allowed_dir = work.join(format!("allowed-{WORKSPACE_CID}"));
    std::fs::create_dir(&allowed_dir)?;
    let allowed_file = allowed_dir.join("ok.txt");
    std::fs::write(&allowed_file, WORKSPACE_MARKER)?;
    let mut plugin_spec = manual_plugin_worker_spec(
        &node_24(),
        &worker_script(),
        &work,
        &openclaw_root(),
        &plugin,
    );
    plugin_spec
        .env
        .insert("COSIGHTPRO_HOME".into(), cosight_home.display().to_string());
    plugin_spec
        .env
        .insert("CRED_ROOT".into(), cred_root.display().to_string());
    let provider = external_real_web_provider(temp.path(), &home, &work)?;
    let payload = json!({
        "pluginConfig": {
            "allowedPaths": [format!("{}/allowed-{{correlationId}}", work.display())],
            "systemAllowed": [],
            "dangerousPaths": [],
        }
    });
    let mut host = start_manual_host(
        "workspace-isolation",
        &interop_root,
        plugin_spec,
        provider,
        payload,
        false,
    )
    .await?;
    println!("Workspace: {}", work.display());
    println!("Allowed marker file: {}", allowed_file.display());
    let prompt = format!(
        "请使用 read 工具读取 {} 一次，不要调用其他工具，也不要凭记忆回答。{WORKSPACE_PROMPT_SUFFIX}",
        allowed_file.display()
    );
    println!("Actual prompt (native run, not typed into a browser):");
    println!("  {prompt}");
    let provider_handle = host.host.provider_handle().await;
    let turn = run_agent(
        &provider_handle,
        run_real_payload(WORKSPACE_SESSION_ID, &prompt, &work),
    )
    .await?;
    let events = turn["events"].as_array().cloned().unwrap_or_default();
    print_events(&events)?;
    println!("Assistant text: {}", assistant_text(&events));
    let observation = (|| -> TestResult<()> {
        let calls = events_of_kind(&events, "tool/call");
        println!("Tool calls: {calls:?}");
        let results = events_of_kind(&events, "tool/result");
        println!("Tool results: {results:?}");
        if results.len() != 1 {
            return Err(format!("expected one real read result, got {}", results.len()).into());
        }
        if results[0]["data"]["error"] != Value::Null
            || results[0]["data"]["message"]["isError"] == true
        {
            return Err(format!("allowed read failed: {}", results[0]).into());
        }
        if !results[0]["data"]["message"]
            .to_string()
            .contains(WORKSPACE_MARKER)
        {
            return Err("allowed read did not return the marker file content".into());
        }
        Ok(())
    })();
    if let Err(error) = &observation {
        println!("Observation incomplete: {error}");
    }
    host.wait_for_enter("workspace-isolation native run")
        .await?;
    dispose_agents(&provider_handle).await?;
    host.stop_and_shutdown().await?;
    observation?;
    Ok(())
}

async fn manual_frontend_refresh_trigger() -> TestResult<()> {
    let plugin = external_plugin("frontend-refresh-trigger")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let dsh_home = temp.path().join("dsh-home");
    let plugin_home = temp.path().join("plugin-home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&dsh_home)?;
    std::fs::create_dir(&plugin_home)?;
    let provider = external_real_web_provider(temp.path(), &dsh_home, &work)?;
    let mut plugin_spec = manual_plugin_worker_spec(
        &node_24(),
        &worker_script(),
        &work,
        &openclaw_root(),
        &plugin,
    );
    plugin_spec
        .env
        .insert("FAULT_DATA_ROOT".into(), work.display().to_string());
    plugin_spec
        .env
        .insert("COSIGHTPRO_HOME".into(), plugin_home.display().to_string());
    plugin_spec
        .env
        .insert("HOME".into(), plugin_home.display().to_string());
    plugin_spec
        .env
        .insert("FRONTEND_REFRESH_DEBOUNCE_MS".into(), "20".into());
    plugin_spec
        .env
        .insert("PATH".into(), "/usr/bin:/bin".into());
    let mut host = start_manual_host(
        "frontend-refresh-trigger",
        &interop_root,
        plugin_spec,
        provider,
        mount_payload(),
        false,
    )
    .await?;
    println!("Workspace: {}", work.display());
    println!("Temporary HOME/COSIGHTPRO_HOME: {}", plugin_home.display());
    let prompt =
        format!("Original task header correlation_id={REFRESH_CID}\n{REFRESH_PROMPT_SUFFIX}");
    println!("Actual prompt (native run, not typed into a browser):");
    println!("  {prompt}");
    let provider_handle = host.host.provider_handle().await;
    let turn = run_agent(
        &provider_handle,
        run_real_payload(REFRESH_SESSION_ID, &prompt, &work),
    )
    .await?;
    let events = turn["events"].as_array().cloned().unwrap_or_default();
    print_events(&events)?;
    println!("Assistant text: {}", assistant_text(&events));
    let observation: TestResult<()> = async {
        if !events
            .iter()
            .any(|event| event.to_string().contains(REFRESH_CID))
        {
            return Err(format!("session events did not contain fixed cid {REFRESH_CID}").into());
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if read_refresh_logs(&plugin_home).is_ok_and(|(_, text)| {
                    text.contains(REFRESH_CID) && text.contains("找不到 cosight CLI")
                }) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| "original refresh script did not write its missing-CLI log")?;
        let (paths, text) = read_refresh_logs(&plugin_home)?;
        for path in &paths {
            println!("Refresh log file: {}", path.display());
        }
        println!("Refresh log content:\n{text}");
        if !text.contains(REFRESH_CID) || !text.contains("找不到 cosight CLI") {
            return Err("refresh log does not contain the fixed CID and missing-CLI reason".into());
        }
        Ok(())
    }
    .await;
    if let Err(error) = &observation {
        println!("Observation incomplete: {error}");
    }
    host.wait_for_enter("frontend-refresh-trigger native run")
        .await?;
    dispose_agents(&provider_handle).await?;
    host.stop_and_shutdown().await?;
    observation?;
    Ok(())
}

#[test]
fn manual_browser_overlay_has_no_mock_or_test_driver() -> TestResult<()> {
    let temp = tempfile::tempdir()?;
    let overlay = generate_browser_web_overlay(temp.path())?;
    let text = std::fs::read_to_string(&overlay)?;
    for forbidden in [
        "mock-llm",
        "dsh-web-test-driver",
        "web-driver-plugin",
        "web-direct-tool-driver",
        "openclaw-web-direct-tool-driver",
        "AIOS_DSH_MOCK_REQUESTS_FILE",
        "AIOS_OPENCLAW_MOCK_SCRIPT",
    ] {
        assert!(
            !text.contains(forbidden),
            "manual browser overlay unexpectedly contains {forbidden}:\n{text}"
        );
    }
    assert!(
        text.contains("standin-plugin.mjs"),
        "manual browser overlay must insert the production OpenClaw standin:\n{text}"
    );
    assert!(text.contains("llm-deepseek"), "{text}");
    assert!(text.contains("thinking: disabled"), "{text}");
    assert!(text.contains("maxTokens: 512"), "{text}");
    assert!(text.contains("provider: deepseek-official"), "{text}");
    assert!(text.contains("model: deepseek-flash"), "{text}");
    assert_eq!(
        text.matches("name: '").count(),
        1,
        "manual browser overlay must insert exactly one plugin:\n{text}"
    );
    Ok(())
}
