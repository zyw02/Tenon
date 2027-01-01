//! Kernel-controlled mount of original `@deepseek-ai/dsh-tool-present` in A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, InteropError, WorkerHandle};

use crate::{
    contracts::{TOOL_PRESENT_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const TOOL_PRESENT_MOUNT_ID: &str = "present";

pub fn default_tool_present_config() -> Value {
    json!({ "maxFiles": 8 })
}

pub fn tool_present_mount_payload(config: &Value) -> Value {
    json!({
        "instance": TOOL_PRESENT_MOUNT_ID,
        "descriptors": TOOL_PRESENT_CONTRACTS,
        "config": config,
    })
}

fn options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

pub(crate) async fn mount(
    worker: &WorkerHandle,
    timeout: Duration,
    config: Value,
) -> std::result::Result<Value, InteropError> {
    worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_MOUNT_METHOD,
            tool_present_mount_payload(&config),
            options(timeout),
        )
        .await
}

pub(crate) async fn unmount(
    worker: &WorkerHandle,
    timeout: Duration,
) -> std::result::Result<(), InteropError> {
    let result = worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_UNMOUNT_METHOD,
            json!({ "instance": TOOL_PRESENT_MOUNT_ID }),
            options(timeout),
        )
        .await;
    if let Err(error) = result {
        let description = worker
            .call(
                WORKER_MOUNT_CONTRACT,
                "1",
                WORKER_DESCRIBE_METHOD,
                json!({}),
                options(timeout),
            )
            .await?;
        let still_mounted = description["mounts"].as_array().is_some_and(|mounts| {
            mounts
                .iter()
                .any(|mount| mount["instance"] == TOOL_PRESENT_MOUNT_ID)
        });
        if still_mounted {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn present_mount_has_exact_module_config_and_five_services() {
        let config = default_tool_present_config();
        let payload = tool_present_mount_payload(&config);
        assert_eq!(payload["instance"], "present");
        assert_eq!(payload["config"], json!({ "maxFiles": 8 }));
        assert_eq!(
            tool_present_mount_payload(&json!({ "maxFiles": 1 }))["config"],
            json!({ "maxFiles": 1 })
        );
        let services = payload["descriptors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|descriptor| descriptor["service"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            services,
            [
                "dsh.tools",
                "dsh.tools.result",
                "dsh.fs",
                "dsh.agents",
                "dsh.workingDirectory"
            ]
        );
    }
}
