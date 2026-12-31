//! The kernel-controlled mount of the unmodified DSH tool-fs plugin in worker A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, Contract, InteropError, Method, WorkerHandle};

use crate::contracts::{TOOL_FS_CONTRACTS, WORKER_MOUNT_CONTRACT};

pub const WORKER_MOUNT_METHOD: &str = "mount";
pub const WORKER_UNMOUNT_METHOD: &str = "unmount";
pub const WORKER_DESCRIBE_METHOD: &str = "describe";
pub const TOOL_FS_MOUNT_ID: &str = "tool-fs";

/// Host lifecycle operations are explicit methods, not arbitrary worker calls.
pub fn worker_lifecycle_contract() -> Contract {
    Contract::new(
        WORKER_MOUNT_CONTRACT,
        "1",
        vec![
            Method::new(WORKER_MOUNT_METHOD, false),
            Method::new(WORKER_UNMOUNT_METHOD, false),
            Method::new(WORKER_DESCRIBE_METHOD, false),
            Method::new("shutdown", false),
        ],
    )
}

/// Default tool-fs mount keeps text tools enabled and `readImage` opt-in via config.
pub fn default_tool_fs_config() -> Value {
    json!({
        "read": true,
        "readImage": false,
        "write": true,
        "edit": true,
        "applyPatch": true,
    })
}

/// Read-only Web comparison configuration retained by [`crate::DshHost::start_in_scope`].
pub(crate) fn read_only_tool_fs_config() -> Value {
    json!({
        "read": true,
        "readImage": false,
        "write": false,
        "edit": false,
        "applyPatch": false,
    })
}

pub fn tool_fs_mount_payload() -> Value {
    tool_fs_mount_payload_with_config(&default_tool_fs_config())
}

pub fn tool_fs_mount_payload_with_config(config: &Value) -> Value {
    json!({
        "instance": TOOL_FS_MOUNT_ID,
        "descriptors": TOOL_FS_CONTRACTS,
        "config": config,
    })
}

fn call_options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

/// Mount through the worker's native Cordis registry. Synchronized services
/// decide whether this fiber becomes ACTIVE or remains PENDING.
pub async fn mount(
    worker: &WorkerHandle,
    timeout: Duration,
) -> std::result::Result<Value, InteropError> {
    mount_with_config(worker, timeout, default_tool_fs_config()).await
}

pub async fn mount_with_config(
    worker: &WorkerHandle,
    timeout: Duration,
    config: Value,
) -> std::result::Result<Value, InteropError> {
    worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_MOUNT_METHOD,
            tool_fs_mount_payload_with_config(&config),
            call_options(timeout),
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
            json!({ "instance": TOOL_FS_MOUNT_ID }),
            call_options(timeout),
        )
        .await;
    if let Err(error) = result {
        // A dead provider has already revoked its registrations. Confirm A's
        // local branch is gone instead of hiding a genuine cleanup failure.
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
                .any(|mount| mount["instance"] == TOOL_FS_MOUNT_ID)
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
    fn mount_has_text_mutation_config_and_explicit_contracts() {
        let payload = tool_fs_mount_payload();
        assert_eq!(payload["instance"], TOOL_FS_MOUNT_ID);
        assert_eq!(payload["config"], default_tool_fs_config());
        let descriptors = payload["descriptors"].as_array().unwrap();
        assert_eq!(descriptors.len(), 10);
        assert_eq!(descriptors[0]["methods"][3]["name"], "processPath");
        assert_eq!(descriptors[0]["methods"][3]["sync"], true);
        assert_eq!(descriptors[1]["service"], "dsh.fs.mutations");
        assert_eq!(descriptors[5]["service"], "dsh.fs.events");
        assert_eq!(descriptors[6]["service"], "dsh.fs.stream");
        assert_eq!(descriptors[7]["service"], "dsh.fs.bytes");
        assert_eq!(descriptors[8]["service"], "dsh.attachments");
        assert_eq!(descriptors[9]["service"], "dsh.llm");
        assert_eq!(descriptors[5]["methods"][0]["sync"], true);
        assert!(
            descriptors
                .iter()
                .all(|contract| contract["service"] != "remote")
        );
    }

    #[test]
    fn lifecycle_contract_has_no_generic_call_method() {
        let contract = worker_lifecycle_contract();
        assert!(contract.method("mount").is_some());
        assert!(contract.method("unmount").is_some());
        assert!(contract.method("describe").is_some());
        assert!(contract.method("shutdown").is_some());
        assert!(contract.method("call").is_none());
        assert!(contract.methods.iter().all(|method| !method.sync));
    }
}
