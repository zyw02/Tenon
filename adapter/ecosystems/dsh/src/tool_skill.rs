//! Kernel-controlled mount of original `@deepseek-ai/dsh-tool-skill` in A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, InteropError, WorkerHandle};

use crate::{
    contracts::{TOOL_SKILL_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const TOOL_SKILL_MOUNT_ID: &str = "tool-skill";

/// Upstream `Config` defaults as an explicit, known-key configuration object.
pub fn default_tool_skill_config() -> Value {
    json!({
        "catalogDescriptionMaxLength": 500,
        "excludedSkills": [],
    })
}

pub fn tool_skill_mount_payload(config: &Value) -> Value {
    json!({
        "instance": TOOL_SKILL_MOUNT_ID,
        "descriptors": TOOL_SKILL_CONTRACTS,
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
            tool_skill_mount_payload(&config),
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
            json!({ "instance": TOOL_SKILL_MOUNT_ID }),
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
                .any(|mount| mount["instance"] == TOOL_SKILL_MOUNT_ID)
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
    fn tool_skill_mount_has_default_config_and_exact_five_services() {
        let payload = tool_skill_mount_payload(&default_tool_skill_config());
        assert_eq!(payload["instance"], "tool-skill");
        assert_eq!(
            payload["config"],
            json!({ "catalogDescriptionMaxLength": 500, "excludedSkills": [] })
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
                "dsh.agents",
                "dsh.tools",
                "dsh.skills",
                "dsh.workingDirectory",
                "dsh.agent.preStep"
            ]
        );
        assert_eq!(
            payload["descriptors"][2]["methods"],
            json!([
                { "name": "list", "sync": false },
                { "name": "get", "sync": false },
                { "name": "snapshot", "sync": false }
            ])
        );
        assert_eq!(
            payload["descriptors"][4]["methods"],
            json!([{ "name": "subscribe", "sync": true }])
        );
    }

    #[test]
    fn tool_skill_mount_payload_preserves_custom_config() {
        let config = json!({
            "catalogDescriptionMaxLength": 24,
            "excludedSkills": ["excluded-skill"],
        });
        let payload = tool_skill_mount_payload(&config);
        assert_eq!(payload["instance"], "tool-skill");
        assert_eq!(payload["config"], config);
    }
}
