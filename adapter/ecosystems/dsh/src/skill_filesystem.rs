//! Kernel-controlled mount of original `@deepseek-ai/dsh-skill-filesystem` in A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, InteropError, WorkerHandle};

use crate::{
    contracts::{SKILL_FILESYSTEM_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const SKILL_FILESYSTEM_MOUNT_ID: &str = "skill-filesystem";

/// Upstream `Config` defaults as an explicit, known-key configuration object.
pub fn default_skill_filesystem_config() -> Value {
    json!({
        "providerName": "filesystem",
        "includeDefaultRoots": true,
        "customSkillDirs": [],
        "watch": true,
        "watchUsePolling": false,
        "watchStabilityThresholdMs": 200,
        "watchPollIntervalMs": 100,
        "watchMaxProjects": 128,
        "watchFollowSymlinks": true,
    })
}

pub fn skill_filesystem_mount_payload(config: &Value) -> Value {
    json!({
        "instance": SKILL_FILESYSTEM_MOUNT_ID,
        "descriptors": SKILL_FILESYSTEM_CONTRACTS,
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
            skill_filesystem_mount_payload(&config),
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
            json!({ "instance": SKILL_FILESYSTEM_MOUNT_ID }),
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
                .any(|mount| mount["instance"] == SKILL_FILESYSTEM_MOUNT_ID)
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
    fn mount_authorizes_only_skills_registration_and_fs_with_explicit_config() {
        let config = default_skill_filesystem_config();
        let payload = skill_filesystem_mount_payload(&config);
        assert_eq!(payload["instance"], "skill-filesystem");
        assert_eq!(payload["config"], config);
        let services = payload["descriptors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|descriptor| descriptor["service"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(services, ["dsh.fs", "dsh.skills.provider", "dsh.fs.events"]);
        let events = &payload["descriptors"][2];
        assert_eq!(
            events["methods"],
            json!([
                { "name": "observed", "sync": true },
                { "name": "subscribeObserved", "sync": true },
                { "name": "writeIntent", "sync": false },
                { "name": "editIntent", "sync": false },
                { "name": "deleteIntent", "sync": false }
            ])
        );
        let skills = &payload["descriptors"][1];
        assert_eq!(
            skills["methods"],
            json!([{ "name": "registerProvider", "sync": true }])
        );
    }
}
