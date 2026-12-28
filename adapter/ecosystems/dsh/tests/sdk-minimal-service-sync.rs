//! Native Cordis dependency gating driven by synchronized real services.

#[allow(dead_code)]
#[path = "common/mod.rs"]
mod common;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use common::TestResult;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use unified_adapter_dsh::{
    DshHost, ProviderWorkerOptions, SplitComponent, default_dsh_root, plugin_worker_spec,
    provider_worker_spec,
};
use unified_adapter_interop::CallOptions;

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn node_24() -> PathBuf {
    std::env::var_os("AIOS_NODE").map_or_else(
        || PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node"),
        Into::into,
    )
}

fn generate_overlay(directory: &Path) -> TestResult<PathBuf> {
    let mirror = manifest_path("node/standin-plugin.mjs");
    let overlay = directory.join("sdk-minimal.service-sync.patch.yml");
    std::fs::write(
        &overlay,
        format!(
            "- id: filesystem\n  disabled: true\n- id: tool-fs\n  disabled: true\n- id: tool-registry-native\n  config:\n    allow: [read]\n- insert:\n    - id: dsh-service-mirror\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        testNativeProvider: fs-local\n",
            mirror.display(),
        ),
    )?;
    Ok(overlay)
}

fn service_names(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["service"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

async fn wait_fiber_state(host: &DshHost, expected: u64) -> TestResult<()> {
    let outcome = timeout(Duration::from_secs(15), async {
        loop {
            let description = host.describe_plugin().await?;
            let state = description["mounts"][0]["fiberState"].as_u64();
            if state == Some(expected) {
                return Ok::<(), Box<dyn std::error::Error + Send + Sync>>(());
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    if outcome.is_err() {
        let plugin = host.describe_plugin().await?;
        let provider = host.describe_provider().await?;
        let interesting = provider["plugins"]
            .as_array()
            .map(|plugins| {
                plugins
                    .iter()
                    .filter(|plugin| {
                        plugin["state"] == 3
                            || plugin["name"].as_str().is_some_and(|name| {
                                name.contains("tool") || name.contains("working")
                            })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        return Err(format!(
            "fiber did not reach state {expected}; A error={}; A mirrored={:?}; B native={:?}; B tools={}; B calls={}; B plugins={:?}; controller={}; A report={}; B report={}",
            plugin["mounts"][0]["startupError"],
            service_names(&plugin["mirror"]["mirroredServices"]),
            service_names(&provider["nativeServices"]),
            provider["visibleTools"],
            provider["calls"],
            interesting,
            provider["controller"],
            plugin["mirror"]["lastReportError"],
            provider["lastReportError"],
        )
        .into());
    }
    outcome??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_service_sync_gates_tool_fs_without_fake_providers() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    let interop = temp.path().join("interop");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;
    let overlay = generate_overlay(temp.path())?;
    let provider = provider_worker_spec(ProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &work,
        requests_file: &temp.path().join("unused-requests.jsonl"),
        final_text: "unused",
    });
    let host = DshHost::start_component_unmounted(
        &interop,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::ToolFs,
    )
    .await?;
    let provider_handle = host.provider_handle().await;
    let plugin_snapshot = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    // B has no fs provider. A's original plugin is inserted and await settles
    // into the genuine native PENDING state, not an adapter-created success.
    let description = host.mount_plugin().await?;
    assert_eq!(description["fiberState"], 0);
    let worker_description = host.describe_plugin().await?;
    assert!(
        worker_description["mirror"]["mirroredServices"]
            .as_array()
            .is_none_or(|services| {
                services
                    .iter()
                    .all(|service| service["service"] != "dsh.fs")
            })
    );

    // The test controller mounts the unmodified native provider in B. Cordis
    // service notifications, not an adapter start hook, must release A's fiber.
    provider_handle
        .call(
            "adapter.dsh.test.nativeProvider",
            "1",
            "mount",
            json!({"cwd": &work}),
            CallOptions::default(),
        )
        .await?;
    wait_fiber_state(&host, 2).await?;

    // B stays alive while only the real provider is removed. A's own Cordis
    // unloads the dependent fiber and returns it to PENDING (0), not DISPOSED.
    provider_handle
        .call(
            "adapter.dsh.test.nativeProvider",
            "1",
            "unmount",
            json!({}),
            CallOptions::default(),
        )
        .await?;
    wait_fiber_state(&host, 0).await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin_snapshot.pid);

    // A later real provider releases the same pending fiber through native
    // Cordis dependency evaluation; the adapter does not recreate the plugin.
    provider_handle
        .call(
            "adapter.dsh.test.nativeProvider",
            "1",
            "mount",
            json!({"cwd": &work}),
            CallOptions::default(),
        )
        .await?;
    wait_fiber_state(&host, 2).await?;

    host.unmount_plugin().await?;
    let description = host.describe_plugin().await?;
    assert!(description["mounts"].as_array().unwrap().is_empty());
    host.shutdown().await?;
    assert!(!interop.join(&plugin_snapshot.id).exists());
    assert!(!interop.join(&provider_snapshot.id).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_tracks_manual_mount_and_skips_never_mounted_component() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    let home = temp.path().join("home");
    std::fs::create_dir(&work)?;
    std::fs::create_dir(&home)?;

    // Never-mounted host: shutdown must not issue an unknown unmount call.
    let unmounted_interop = temp.path().join("interop-unmounted");
    let unmounted = DshHost::start_component_unmounted(
        &unmounted_interop,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider_worker_spec(ProviderWorkerOptions {
            node: &node,
            dsh_root: &dsh_root,
            overlay: &generate_overlay(temp.path())?,
            dsh_home: &home,
            cwd: &work,
            read_path: &work,
            requests_file: &temp.path().join("unused-unmounted.jsonl"),
            final_text: "unused",
        }),
        SplitComponent::ToolFs,
    )
    .await?;
    let unmounted_a = unmounted.plugin_worker();
    let unmounted_b = unmounted.provider_worker().await;
    unmounted.shutdown().await?;
    assert!(!unmounted_interop.join(&unmounted_a.id).exists());
    assert!(!unmounted_interop.join(&unmounted_b.id).exists());

    // A manual mount_plugin() outside start_component is tracked too.
    let mounted_interop = temp.path().join("interop-manual");
    let home_manual = temp.path().join("home-manual");
    std::fs::create_dir(&home_manual)?;
    let mounted = DshHost::start_component_unmounted(
        &mounted_interop,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider_worker_spec(ProviderWorkerOptions {
            node: &node,
            dsh_root: &dsh_root,
            overlay: &generate_overlay(temp.path())?,
            dsh_home: &home_manual,
            cwd: &work,
            read_path: &work,
            requests_file: &temp.path().join("unused-manual.jsonl"),
            final_text: "unused",
        }),
        SplitComponent::ToolFs,
    )
    .await?;
    let mounted_a = mounted.plugin_worker();
    let mounted_b = mounted.provider_worker().await;
    mounted.mount_plugin().await?;
    assert_eq!(host_mount_count(&mounted).await?, 1);
    mounted.shutdown().await?;
    assert!(!mounted_interop.join(&mounted_a.id).exists());
    assert!(!mounted_interop.join(&mounted_b.id).exists());
    Ok(())
}

async fn host_mount_count(host: &DshHost) -> TestResult<usize> {
    let description = host.describe_plugin().await?;
    Ok(description["mounts"].as_array().map_or(0, Vec::len))
}
