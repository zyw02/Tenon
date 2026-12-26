//! Kernel-controlled mount of the original fs-local service provider in A.

use std::time::Duration;

use aios_adapter_interop::{CallOptions, InteropError, WorkerHandle};
use plugin_sdk::prelude::*;
use serde_json::{Value, json};

use crate::{
    contracts::{DshFsService, FS_LOCAL_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const FS_LOCAL_MOUNT_ID: &str = "filesystem";

fn call_options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

pub fn fs_local_mount_payload() -> Value {
    json!({
        "instance": FS_LOCAL_MOUNT_ID,
        "descriptors": [],
        "exports": FS_LOCAL_CONTRACTS,
    })
}

/// Export only after the reverse Kernel route has been committed.
pub async fn mount(
    worker: &WorkerHandle,
    timeout: Duration,
) -> std::result::Result<Value, InteropError> {
    let payload = fs_local_mount_payload();
    worker
        .call(
            WORKER_MOUNT_CONTRACT,
            "1",
            WORKER_MOUNT_METHOD,
            payload,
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
            json!({ "instance": FS_LOCAL_MOUNT_ID }),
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
                .any(|mount| mount["instance"] == FS_LOCAL_MOUNT_ID)
        });
        if still_mounted {
            return Err(error);
        }
    }
    Ok(())
}

/// A's lifecycle is suspended whenever the reverse B→Kernel→A fs route leaves
/// the committed target. No native support plugin is registered in A.
pub fn register(
    builder: &mut impl plugin_sdk::host::PluginRegistry,
    worker: WorkerHandle,
    timeout: Duration,
) -> std::result::Result<(), kernel::AssemblyError> {
    let manifest = Manifest::new(crate::contracts::FS_LOCAL_COMPONENT).inject::<DshFsService>(0);
    plugin_sdk::host::register_async(builder, manifest, move |mut ctx| {
        let worker = worker.clone();
        Box::pin(async move {
            let _ = ctx.get(DshFsService)?;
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
    use crate::contracts::FS_CONTRACT;

    #[test]
    fn reverse_mount_exports_only_the_dedicated_fs_contract() {
        let payload = fs_local_mount_payload();
        assert_eq!(payload["instance"], FS_LOCAL_MOUNT_ID);
        assert_eq!(payload["descriptors"], json!([]));
        assert_eq!(payload["exports"], json!([FS_CONTRACT]));
        assert!(
            payload["exports"][0]["methods"][3]["sync"]
                .as_bool()
                .unwrap()
        );
    }
}
