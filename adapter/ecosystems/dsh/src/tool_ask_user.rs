//! Kernel-controlled mount of original `@deepseek-ai/dsh-tool-ask-user` in A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, InteropError, WorkerHandle};

use crate::{
    contracts::{TOOL_ASK_USER_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const TOOL_ASK_USER_MOUNT_ID: &str = "tool-ask-user";

pub fn default_tool_ask_user_config() -> Value {
    json!({ "mode": "legacy", "timeout": 120 })
}

pub fn tool_ask_user_mount_payload() -> Value {
    tool_ask_user_mount_payload_with_config(&default_tool_ask_user_config())
}

pub fn tool_ask_user_mount_payload_with_config(config: &Value) -> Value {
    json!({
        "instance": TOOL_ASK_USER_MOUNT_ID,
        "descriptors": TOOL_ASK_USER_CONTRACTS,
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
) -> std::result::Result<Value, InteropError> {
    worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_MOUNT_METHOD,
            tool_ask_user_mount_payload(),
            options(timeout),
        )
        .await
}

pub(crate) async fn mount_with_config(
    worker: &WorkerHandle,
    timeout: Duration,
    config: Value,
) -> std::result::Result<Value, InteropError> {
    worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_MOUNT_METHOD,
            tool_ask_user_mount_payload_with_config(&config),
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
            json!({ "instance": TOOL_ASK_USER_MOUNT_ID }),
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
                .any(|mount| mount["instance"] == TOOL_ASK_USER_MOUNT_ID)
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
    fn ask_user_mount_has_exact_legacy_config_and_two_services() {
        let payload = tool_ask_user_mount_payload();
        assert_eq!(payload["instance"], "tool-ask-user");
        assert_eq!(
            payload["config"],
            json!({ "mode": "legacy", "timeout": 120 })
        );
        let services = payload["descriptors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|descriptor| descriptor["service"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(services, ["dsh.tools", "dsh.userQuestions"]);
        assert_eq!(
            payload["descriptors"][1]["methods"],
            json!([{ "name": "ask", "sync": false }, { "name": "askTimed", "sync": false }])
        );
        assert_eq!(
            tool_ask_user_mount_payload_with_config(&json!({ "mode": "timed", "timeout": 9 }))["config"],
            json!({ "mode": "timed", "timeout": 9 })
        );
    }
}
