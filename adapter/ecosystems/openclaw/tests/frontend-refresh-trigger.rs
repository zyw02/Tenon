//! External frontend-refresh-trigger with its real detached script.

#[path = "common/mod.rs"]
mod common;

use std::{path::Path, time::Duration};

use common::{
    KillOnDrop, TestResult, assert_web_standard, assistant_text, dispose_agents, external_plugin,
    external_real_web_provider, external_web_provider, node_24, openclaw_root, process_alive,
    run_agent, run_payload, run_real_payload,
};
use serde_json::json;
use unified_adapter_openclaw::{external_plugin_worker_spec, mount_payload, start, worker_script};

const FINAL_TEXT: &str = "AIOS_OPENCLAW_FRONTEND_REFRESH_DONE";
const SESSION_ID: &str = "fault-execute-auto";
const CID: &str = "fault-20261228-040506-cafe";

fn refresh_run(work: &Path, text: &str, resume: bool) -> serde_json::Value {
    let mut payload = run_payload(SESSION_ID, text, work);
    if resume {
        payload["resume"] = true.into();
    }
    payload
}

async fn wait_for_original_hook(
    host: &unified_adapter_dsh::DirectToolHost,
    expected: u64,
) -> TestResult<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if host.describe_plugin().await?["hooks"][0]["calls"] == expected {
                return TestResult::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "original agent_end hook did not settle")??;
    Ok(())
}

fn refresh_log(home: &Path) -> TestResult<String> {
    let directory = home.join("logs/frontend-refresh-trigger");
    let mut logs = std::fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    logs.sort_by_key(|entry| entry.file_name());
    let mut text = String::new();
    for entry in logs {
        if entry.file_name().to_string_lossy().starts_with("trigger-") {
            text.push_str(&std::fs::read_to_string(entry.path())?);
        }
    }
    Ok(text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn web_agent_end_runs_original_detached_refresh_script() -> TestResult<()> {
    let plugin = external_plugin("frontend-refresh-trigger")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let dsh_home = temp.path().join("dsh-home");
    let plugin_home = temp.path().join("plugin-home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&dsh_home)?;
    std::fs::create_dir(&plugin_home)?;
    let provider = external_web_provider(
        temp.path(),
        &dsh_home,
        &work,
        json!({
            "finalText": FINAL_TEXT,
        }),
    )?;
    let mut plugin_spec = external_plugin_worker_spec(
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
    // The script must run, find no cosight CLI, and record that fact locally.
    plugin_spec
        .env
        .insert("PATH".into(), "/usr/bin:/bin".into());
    let mut host = start(&interop_root, plugin_spec, provider, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);
    assert_eq!(
        host.describe_plugin().await?["hooks"][0]["event"],
        "agent_end"
    );

    let provider_handle = host.provider_handle().await;
    let first = run_agent(
        &provider_handle,
        refresh_run(
            &work,
            &format!("Original task header correlation_id={CID}"),
            false,
        ),
    )
    .await?;
    assert_web_standard(&first);
    assert!(assistant_text(first["events"].as_array().unwrap()).contains(FINAL_TEXT));
    wait_for_original_hook(&host, 1).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if refresh_log(&plugin_home).is_ok_and(|log| log.contains("找不到 cosight CLI")) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| "original refresh script did not write its missing-CLI log")?;
    assert_eq!(host.describe_provider().await?["hooks"]["agentEnd"], 1);
    dispose_agents(&provider_handle).await?;

    host.stop_provider().await?;
    assert!(!process_alive(first_provider.pid));
    let restarted = host.restart_provider().await?;
    guard.0.push(restarted.pid);
    let restarted_handle = host.provider_handle().await;
    let second = run_agent(
        &restarted_handle,
        refresh_run(&work, &format!("After restart correlation_id={CID}"), true),
    )
    .await?;
    assert_web_standard(&second);
    wait_for_original_hook(&host, 2).await?;
    assert_eq!(host.describe_provider().await?["hooks"]["agentEnd"], 1);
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

/// Opt-in live API evidence: one real-model turn still settles the original
/// agent_end hook and runs the detached missing-CLI refresh script.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY plus AIOS_OPENCLAW_PLUGIN_ROOT"]
async fn real_deepseek_agent_end_runs_original_detached_refresh_script() -> TestResult<()> {
    assert!(!std::env::var("DEEPSEEK_API_KEY")?.is_empty());
    assert!(!std::env::var("AIOS_OPENCLAW_PLUGIN_ROOT")?.is_empty());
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
    let mut plugin_spec = external_plugin_worker_spec(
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
    let mut host = start(&interop_root, plugin_spec, provider, mount_payload()).await?;
    let plugin_snapshot = host.plugin_worker();
    let first_provider = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin_snapshot.pid, first_provider.pid]);
    assert_eq!(
        host.describe_plugin().await?["hooks"][0]["event"],
        "agent_end"
    );

    let provider_handle = host.provider_handle().await;
    let prompt = format!(
        "Original task header correlation_id={CID}\nReply exactly {FINAL_TEXT}. Do not call any tool."
    );
    let turn = run_agent(
        &provider_handle,
        run_real_payload(SESSION_ID, &prompt, &work),
    )
    .await?;
    assert_web_standard(&turn);
    let events = turn["events"].as_array().unwrap();
    assert!(
        events.iter().any(|event| event.to_string().contains(CID)),
        "session events did not contain fixed cid {CID}: {events:?}"
    );
    assert!(
        assistant_text(events).contains(FINAL_TEXT),
        "real assistant text did not contain {FINAL_TEXT}: {events:?}"
    );
    wait_for_original_hook(&host, 1).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if refresh_log(&plugin_home)
                .is_ok_and(|log| log.contains(CID) && log.contains("找不到 cosight CLI"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| "original refresh script did not write its missing-CLI log")?;
    assert_eq!(host.describe_provider().await?["hooks"]["agentEnd"], 1);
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
