//! External frontend-persist-binder through a real Web Agent pre-step.

#[path = "common/mod.rs"]
mod common;

use common::{
    KillOnDrop, TestResult, assert_web_standard, assistant_text, dispose_agents, external_plugin,
    external_real_web_provider, external_web_provider, node_24, openclaw_root, process_alive,
    run_agent, run_payload, run_real_payload, session_hash,
};
use serde_json::{Value, json};
use unified_adapter_openclaw::{external_plugin_worker_spec, mount_payload, start, worker_script};

const FINAL_TEXT: &str = "AIOS_OPENCLAW_FRONTEND_BINDER_DONE";
const SESSION_ID: &str = "fault-diagnosis";

fn binder_run(work: &std::path::Path, text: &str, resume: bool) -> Value {
    let mut payload = run_payload(SESSION_ID, text, work);
    payload["sessionId"] = SESSION_ID.into();
    if resume {
        payload["resume"] = true.into();
    }
    payload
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn web_before_agent_start_binds_real_files_and_injects_cid() -> TestResult<()> {
    let plugin = external_plugin("frontend-persist-binder")?;
    let node = node_24();
    let openclaw_root = openclaw_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    let cred_root = temp.path().join("credentials");
    let fault_root = temp.path().join("fault-data");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let hash = session_hash(SESSION_ID)?;
    let credential = cred_root.join("sessions").join(format!("{hash}.json"));
    std::fs::create_dir_all(credential.parent().unwrap())?;
    std::fs::write(
        &credential,
        r#"{"username":"dummy-user","credential":"dummy-not-secret"}"#,
    )?;
    let provider = external_web_provider(
        temp.path(),
        &home,
        &work,
        json!({
            "finalText": FINAL_TEXT,
        }),
    )?;
    let mut plugin_spec =
        external_plugin_worker_spec(&node, &worker_script(), &work, &openclaw_root, &plugin);
    plugin_spec
        .env
        .insert("CRED_ROOT".into(), cred_root.display().to_string());
    plugin_spec
        .env
        .insert("FAULT_DATA_ROOT".into(), fault_root.display().to_string());
    let mut host = start(&interop_root, plugin_spec, provider, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "frontend-persist-binder");
    assert_eq!(description["hooks"].as_array().map_or(0, Vec::len), 1);
    assert_eq!(description["hooks"][0]["event"], "before_agent_start");
    let provider_handle = host.provider_handle().await;
    let first = run_agent(
        &provider_handle,
        binder_run(&work, "Create the real correlation binding.", false),
    )
    .await?;
    assert_web_standard(&first);
    assert!(assistant_text(first["events"].as_array().unwrap()).contains(FINAL_TEXT));
    let cid = injected_cid(first["events"].as_array().unwrap())?;
    assert!(cid.starts_with("fault-"), "unexpected original cid: {cid}");
    let binding: Value = serde_json::from_str(&std::fs::read_to_string(
        cred_root.join("bindings").join(format!("{hash}.json")),
    )?)?;
    assert_eq!(binding["sessionKey"], SESSION_ID);
    assert_eq!(binding["correlation_id"], cid.as_str());
    assert_eq!(
        std::fs::read_to_string(fault_root.join(&cid).join("userInfo.json"))?,
        std::fs::read_to_string(&credential)?
    );
    let requests = std::fs::read_to_string(temp.path().join("requests.jsonl"))?;
    assert!(
        requests.contains(&cid),
        "model request did not contain injected cid"
    );
    assert_eq!(host.describe_plugin().await?["hooks"][0]["calls"], 1);
    assert_eq!(host.describe_provider().await?["hooks"]["promptBuild"], 1);
    dispose_agents(&provider_handle).await?;

    std::fs::write(&credential, r#"{"username":"dummy-user","generation":2}"#)?;
    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    let restarted_handle = host.provider_handle().await;
    let second = run_agent(
        &restarted_handle,
        binder_run(&work, "Reuse the binding after B restarts.", true),
    )
    .await?;
    assert_web_standard(&second);
    assert_eq!(injected_cid(second["events"].as_array().unwrap())?, cid);
    assert_eq!(
        std::fs::read_to_string(fault_root.join(&cid).join("userInfo.json"))?,
        std::fs::read_to_string(&credential)?
    );
    assert_eq!(host.describe_plugin().await?["hooks"][0]["calls"], 2);
    assert_eq!(host.describe_provider().await?["hooks"]["promptBuild"], 1);
    dispose_agents(&restarted_handle).await?;

    host.unmount_plugin().await?;
    assert_eq!(host.describe_plugin().await?["hooks"], json!([]));
    assert_eq!(
        host.describe_provider().await?["hooks"]["configured"],
        false
    );
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&restarted.id).exists());
    Ok(())
}

/// Opt-in live API evidence: the real model turn still makes the original
/// binder create files and inject its openclaw-plugin context message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY plus AIOS_OPENCLAW_PLUGIN_ROOT"]
async fn real_deepseek_before_agent_start_binds_real_files_and_injects_cid() -> TestResult<()> {
    assert!(!std::env::var("DEEPSEEK_API_KEY")?.is_empty());
    assert!(!std::env::var("AIOS_OPENCLAW_PLUGIN_ROOT")?.is_empty());
    let plugin = external_plugin("frontend-persist-binder")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    let cred_root = temp.path().join("credentials");
    let fault_root = temp.path().join("fault-data");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let hash = session_hash(SESSION_ID)?;
    let credential = cred_root.join("sessions").join(format!("{hash}.json"));
    std::fs::create_dir_all(credential.parent().unwrap())?;
    std::fs::write(
        &credential,
        r#"{"username":"dummy-user","credential":"dummy-not-secret"}"#,
    )?;
    let provider = external_real_web_provider(temp.path(), &home, &work)?;
    let mut plugin_spec = external_plugin_worker_spec(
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
    let mut host = start(&interop_root, plugin_spec, provider, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);

    let description = host.describe_plugin().await?;
    assert_eq!(description["plugin"], "frontend-persist-binder");
    assert_eq!(description["hooks"][0]["event"], "before_agent_start");
    assert_eq!(description["hooks"][0]["calls"], 0);
    let provider_handle = host.provider_handle().await;
    let turn = run_agent(
        &provider_handle,
        run_real_payload(
            SESSION_ID,
            &format!("Reply exactly {FINAL_TEXT}. Do not call any tool."),
            &work,
        ),
    )
    .await?;
    assert_web_standard(&turn);
    let events = turn["events"].as_array().unwrap();
    assert!(
        assistant_text(events).contains(FINAL_TEXT),
        "real assistant text did not contain {FINAL_TEXT}: {events:?}"
    );
    let cid = injected_cid(events)?;
    assert!(cid.starts_with("fault-"), "unexpected original cid: {cid}");
    let binding: Value = serde_json::from_str(&std::fs::read_to_string(
        cred_root.join("bindings").join(format!("{hash}.json")),
    )?)?;
    assert_eq!(binding["sessionKey"], SESSION_ID);
    assert_eq!(binding["correlation_id"], cid.as_str());
    assert_eq!(
        std::fs::read_to_string(fault_root.join(&cid).join("userInfo.json"))?,
        std::fs::read_to_string(&credential)?
    );
    assert_eq!(host.describe_plugin().await?["hooks"][0]["calls"], 1);
    let provider_description = host.describe_provider().await?;
    assert_eq!(provider_description["hooks"]["promptBuild"], 1);
    assert!(
        provider_description["hooks"]["lastInjectedCharacters"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    dispose_agents(&provider_handle).await?;
    host.unmount_plugin().await?;
    host.shutdown().await?;
    guard.0.clear();
    assert!(!process_alive(plugin_snapshot.pid));
    assert!(!process_alive(first_provider.pid));
    assert!(!interop_root.join(&plugin_snapshot.id).exists());
    assert!(!interop_root.join(&first_provider.id).exists());
    Ok(())
}
