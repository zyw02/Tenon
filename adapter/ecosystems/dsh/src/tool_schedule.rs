//! Kernel-controlled mount of the unmodified Schedule tools in worker A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, InteropError, WorkerHandle};

use crate::{
    contracts::{TOOL_SCHEDULE_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const TOOL_SCHEDULE_MOUNT_ID: &str = "tool-schedule";

pub fn tool_schedule_mount_payload() -> Value {
    json!({
        "instance": TOOL_SCHEDULE_MOUNT_ID,
        "descriptors": TOOL_SCHEDULE_CONTRACTS,
    })
}

fn options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

pub async fn mount(
    worker: &WorkerHandle,
    timeout: Duration,
) -> std::result::Result<Value, InteropError> {
    worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_MOUNT_METHOD,
            tool_schedule_mount_payload(),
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
            json!({ "instance": TOOL_SCHEDULE_MOUNT_ID }),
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
                .any(|mount| mount["instance"] == TOOL_SCHEDULE_MOUNT_ID)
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
    fn mount_authorizes_only_schedule_tool_dependencies() {
        let payload = tool_schedule_mount_payload();
        assert_eq!(payload["instance"], TOOL_SCHEDULE_MOUNT_ID);
        let services: Vec<_> = payload["descriptors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|descriptor| descriptor["service"].as_str().unwrap())
            .collect();
        assert_eq!(services, ["dsh.tools", "dsh.systemPrompt", "dsh.schedule"]);
        assert!(
            payload["descriptors"]
                .as_array()
                .unwrap()
                .iter()
                .all(|descriptor| {
                    descriptor["methods"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|method| method["name"] != "call")
                })
        );
    }
}
