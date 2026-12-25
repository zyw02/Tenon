//! The kernel-controlled mount of the unmodified DSH tool-fs plugin in worker A.

use std::time::Duration;

use aios_adapter_interop::{CallOptions, Contract, InteropError, Method, WorkerHandle};
use plugin_sdk::prelude::*;
use serde_json::{Value, json};

use crate::contracts::{
    DshFsService, DshSystemPromptService, DshToolsService, DshWorkingDirectoryService,
    TOOL_FS_CONTRACTS, WORKER_MOUNT_CONTRACT,
};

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
        ],
    )
}

/// Mount configuration for the read-only M0. Mutation tools and the optional
/// attachment-dependent image tool are not silently enabled by missing services.
pub fn tool_fs_mount_payload() -> Value {
    json!({
        "instance": TOOL_FS_MOUNT_ID,
        "descriptors": TOOL_FS_CONTRACTS,
    })
}

fn call_options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

/// Mount only after the kernel has committed the provider branch. This avoids
/// borrowing activation-local clients or looking up a revision-zero registry.
pub async fn mount(
    worker: &WorkerHandle,
    timeout: Duration,
) -> std::result::Result<Value, InteropError> {
    worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_MOUNT_METHOD,
            tool_fs_mount_payload(),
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

/// Register the consumer branch. Required Rust imports make B withdrawal
/// revoke this component, whose cleanup unmounts only tool-fs in A. The A
/// process itself remains independently supervised by interop.
pub fn register(
    builder: &mut impl plugin_sdk::host::PluginRegistry,
    worker: WorkerHandle,
    timeout: Duration,
) -> std::result::Result<(), kernel::AssemblyError> {
    let manifest = Manifest::new(crate::contracts::TOOL_FS_COMPONENT)
        .inject::<DshFsService>(0)
        .inject::<DshToolsService>(0)
        .inject::<DshSystemPromptService>(0)
        .inject::<DshWorkingDirectoryService>(0);
    plugin_sdk::host::register_async(builder, manifest, move |mut ctx| {
        let worker = worker.clone();
        Box::pin(async move {
            let _ = ctx.get(DshFsService)?;
            let _ = ctx.get(DshToolsService)?;
            let _ = ctx.get(DshSystemPromptService)?;
            let _ = ctx.get(DshWorkingDirectoryService)?;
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
    fn mount_is_read_only_and_contains_the_complete_explicit_contracts() {
        let payload = tool_fs_mount_payload();
        assert_eq!(payload["instance"], TOOL_FS_MOUNT_ID);
        let descriptors = payload["descriptors"].as_array().unwrap();
        assert_eq!(descriptors.len(), 4);
        assert_eq!(descriptors[0]["methods"][3]["name"], "processPath");
        assert_eq!(descriptors[0]["methods"][3]["sync"], true);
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
        assert!(contract.method("call").is_none());
        assert!(contract.methods.iter().all(|method| !method.sync));
    }
}
