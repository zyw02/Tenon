//! External context-env-exporter admission boundary.

#[path = "common/mod.rs"]
mod common;

use common::{TestResult, external_plugin, external_web_provider, node_24, openclaw_root};
use serde_json::json;
use unified_adapter_openclaw::{external_plugin_worker_spec, mount_payload, start, worker_script};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn resolve_exec_env_fails_explicitly_without_an_environment_contract() -> TestResult<()> {
    let plugin = external_plugin("context-env-exporter")?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop_root = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let provider = external_web_provider(
        temp.path(),
        &home,
        &work,
        json!({
            "finalText": "unused-context-env-exporter",
        }),
    )?;
    let started = start(
        &interop_root,
        external_plugin_worker_spec(
            &node_24(),
            &worker_script(),
            &work,
            &openclaw_root(),
            &plugin,
        ),
        provider,
        mount_payload(),
    )
    .await;
    let error = match started {
        Ok(host) => {
            host.shutdown().await?;
            return Err(
                "context-env-exporter unexpectedly mounted without resolve_exec_env".into(),
            );
        }
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(message.contains("resolve_exec_env"), "{message}");
    assert!(message.contains("no versioned DSH mapping"), "{message}");
    let remaining = std::fs::read_dir(&interop_root).map_or(0, |entries| entries.count());
    assert_eq!(remaining, 0, "failed startup left interop sockets behind");
    Ok(())
}
