//! Kernel-controlled mount of the original native tool root registry in A.

use std::time::Duration;

use aios_adapter_interop::{CallOptions, InteropError, WorkerHandle};
use plugin_sdk::prelude::*;
use serde_json::{Value, json};

use crate::{
    contracts::{DshToolRootService, TOOL_REGISTRY_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const TOOL_REGISTRY_MOUNT_ID: &str = "tool-registry-native";

fn call_options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

pub fn tool_registry_mount_payload() -> Value {
    json!({
        "instance": TOOL_REGISTRY_MOUNT_ID,
        "descriptors": TOOL_REGISTRY_CONTRACTS,
    })
}

/// Install A's original root only after B's dedicated root service is committed.
pub async fn mount(
    worker: &WorkerHandle,
    timeout: Duration,
) -> std::result::Result<Value, InteropError> {
    worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_MOUNT_METHOD,
            tool_registry_mount_payload(),
            call_options(timeout),
        )
        .await
}

async fn unmount(
    worker: &WorkerHandle,
    timeout: Duration,
) -> std::result::Result<(), InteropError> {
    let result = worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_UNMOUNT_METHOD,
            json!({ "instance": TOOL_REGISTRY_MOUNT_ID }),
            call_options(timeout),
        )
        .await;
    if let Err(error) = result {
        let description = worker
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                WORKER_DESCRIBE_METHOD,
                json!({}),
                call_options(timeout),
            )
            .await?;
        let still_mounted = description["mounts"].as_array().is_some_and(|mounts| {
            mounts
                .iter()
                .any(|mount| mount["instance"] == TOOL_REGISTRY_MOUNT_ID)
        });
        if still_mounted {
            return Err(error);
        }
    }
    Ok(())
}

/// B withdrawal suspends this branch and explicitly removes A's root from B.
pub fn register(
    builder: &mut impl plugin_sdk::host::PluginRegistry,
    worker: WorkerHandle,
    timeout: Duration,
) -> std::result::Result<(), kernel::AssemblyError> {
    let manifest =
        Manifest::new(crate::contracts::TOOL_REGISTRY_COMPONENT).inject::<DshToolRootService>(0);
    plugin_sdk::host::register_async(builder, manifest, move |mut ctx| {
        let worker = worker.clone();
        Box::pin(async move {
            let _ = ctx.get(DshToolRootService)?;
            ctx.defer_async(move |_| {
                let worker = worker.clone();
                Box::pin(async move {
                    unmount(&worker, timeout)
                        .await
                        .map_err(|error| Box::new(error) as plugin_sdk::ComponentError)?;
                    Ok(())
                })
            });
            Ok(())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_mount_does_not_widen_ordinary_tool_registration() {
        let payload = tool_registry_mount_payload();
        assert_eq!(payload["instance"], TOOL_REGISTRY_MOUNT_ID);
        assert_eq!(payload["descriptors"].as_array().unwrap().len(), 1);
        assert_eq!(payload["descriptors"][0]["service"], "dsh.tools.root");
        assert_eq!(payload["descriptors"][0]["methods"][0]["name"], "setRoot");
        assert_eq!(payload["descriptors"][0]["methods"][0]["sync"], true);
    }
}
