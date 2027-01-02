//! External otaf-skills-auth: dependency loading and missing skill-filter seam.

#[path = "common/mod.rs"]
mod common;

use common::{TestResult, external_plugin, external_web_provider, node_24, openclaw_root};
use serde_json::json;
use unified_adapter_openclaw::{external_plugin_worker_spec, mount_payload, start, worker_script};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
async fn skill_auth_fails_at_the_missing_filter_contract_after_real_dependency_loading()
-> TestResult<()> {
    let plugin = external_plugin("otaf-skills-auth")?;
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
            "finalText": "unused-otaf-skills-auth",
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
                "otaf-skills-auth unexpectedly mounted without before_skills_resolve".into(),
            );
        }
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(message.contains("before_skills_resolve"), "{message}");
    assert!(
        !message.contains("Cannot find package"),
        "declared lru-cache was not resolved: {message}"
    );
    let remaining = std::fs::read_dir(&interop_root).map_or(0, |entries| entries.count());
    assert_eq!(remaining, 0);
    Ok(())
}
