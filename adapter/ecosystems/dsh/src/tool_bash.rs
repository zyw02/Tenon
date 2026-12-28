//! Kernel-controlled mount of the unmodified persistent Bash tool in worker A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, InteropError, WorkerHandle};

use crate::{
    contracts::{TOOL_BASH_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const TOOL_BASH_MOUNT_ID: &str = "persistent-bash";

pub fn tool_bash_mount_payload() -> Value {
    json!({
        "instance": TOOL_BASH_MOUNT_ID,
        "descriptors": TOOL_BASH_CONTRACTS,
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
            tool_bash_mount_payload(),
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
            json!({ "instance": TOOL_BASH_MOUNT_ID }),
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
                .any(|mount| mount["instance"] == TOOL_BASH_MOUNT_ID)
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
    fn mount_has_only_the_three_native_dependencies() {
        let payload = tool_bash_mount_payload();
        assert_eq!(payload["instance"], TOOL_BASH_MOUNT_ID);
        let descriptors = payload["descriptors"].as_array().unwrap();
        assert_eq!(descriptors.len(), 3);
        let services: Vec<_> = descriptors
            .iter()
            .map(|descriptor| descriptor["service"].as_str().unwrap())
            .collect();
        assert_eq!(
            services,
            ["dsh.tools", "dsh.terminals", "dsh.workingDirectory"]
        );
        let terminals = descriptors
            .iter()
            .find(|descriptor| descriptor["service"] == "dsh.terminals")
            .unwrap();
        assert_eq!(terminals["methods"].as_array().unwrap().len(), 5);
        assert!(descriptors.iter().all(|descriptor| {
            descriptor["methods"]
                .as_array()
                .unwrap()
                .iter()
                .all(|method| method["name"] != "call")
        }));
    }
}
