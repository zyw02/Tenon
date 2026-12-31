//! Kernel-controlled mount of the original todo tool in worker A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, InteropError, WorkerHandle};

use crate::{
    contracts::{TOOL_TODO_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const TOOL_TODO_MOUNT_ID: &str = "tool-todo";
/// Upstream `MIN_REMINDER_CHARS`: prefix, truncation notice and suffix with newlines.
pub const TOOL_TODO_MIN_REMINDER_CHARS: u64 = 702;
pub const DEFAULT_TOOL_TODO_MAX_REMINDER_CHARS: u64 = 16 * 1024;

/// Upstream resolved defaults when no explicit mount config is supplied.
pub fn default_tool_todo_config() -> Value {
    json!({
        "allowParallelInProgress": true,
        "reminder": {
            "enabled": false,
            "intervalSteps": 64,
            "maxReminderChars": DEFAULT_TOOL_TODO_MAX_REMINDER_CHARS,
        },
    })
}

pub fn tool_todo_mount_payload() -> Value {
    json!({
        "instance": TOOL_TODO_MOUNT_ID,
        "descriptors": TOOL_TODO_CONTRACTS,
    })
}

pub fn tool_todo_mount_payload_with_config(config: &Value) -> Value {
    json!({
        "instance": TOOL_TODO_MOUNT_ID,
        "descriptors": TOOL_TODO_CONTRACTS,
        "config": config,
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
            tool_todo_mount_payload(),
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
            tool_todo_mount_payload_with_config(&config),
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
            json!({ "instance": TOOL_TODO_MOUNT_ID }),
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
                .any(|mount| mount["instance"] == TOOL_TODO_MOUNT_ID)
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
    fn todo_mount_authorizes_tools_projections_and_pre_step_only() {
        let payload = tool_todo_mount_payload();
        assert_eq!(payload["instance"], TOOL_TODO_MOUNT_ID);
        assert!(payload.get("config").is_none());
        let services: Vec<_> = payload["descriptors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|descriptor| descriptor["service"].as_str().unwrap())
            .collect();
        assert_eq!(
            services,
            [
                "dsh.tools",
                "dsh.tools.lookup",
                "dsh.sessionProjections",
                "dsh.agent.preStep"
            ]
        );
        assert_eq!(
            payload["descriptors"][0]["methods"],
            json!([{ "name": "register", "sync": true }])
        );
        assert_eq!(
            payload["descriptors"][1]["methods"],
            json!([{ "name": "get", "sync": true }])
        );
        assert_eq!(
            payload["descriptors"][3]["methods"],
            json!([{ "name": "subscribe", "sync": true }])
        );
        assert_eq!(
            default_tool_todo_config(),
            json!({
                "allowParallelInProgress": true,
                "reminder": {
                    "enabled": false,
                    "intervalSteps": 64,
                    "maxReminderChars": 16384,
                }
            })
        );
        assert_eq!(TOOL_TODO_MIN_REMINDER_CHARS, 702);
    }
}
