//! Kernel-controlled mount of the original HTTP fetch provider in worker A.

use std::time::Duration;

use serde_json::{Value, json};
use unified_adapter_interop::{CallOptions, InteropError, WorkerHandle};

use crate::{
    contracts::{WEB_FETCH_HTTP_CONTRACTS, WORKER_MOUNT_CONTRACT},
    tool_fs::{WORKER_DESCRIBE_METHOD, WORKER_MOUNT_METHOD, WORKER_UNMOUNT_METHOD},
};

pub const WEB_FETCH_HTTP_MOUNT_ID: &str = "web-fetch-http";
/// Largest provider timeout kept inside service-mirror's 65s callback budget.
pub const MAX_WEB_FETCH_HTTP_TIMEOUT_MS: u64 = 60_000;
pub const DEFAULT_WEB_FETCH_HTTP_USER_AGENT: &str =
    "deepseek-harness/0.0.1 (+https://github.com/deepseek-ai)";

/// Upstream `@deepseek-ai/dsh-web-fetch-http` resolved `Config` defaults.
pub fn default_web_fetch_http_config() -> Value {
    json!({
        "maxResponseBytes": 5_000_000,
        "maxBodyChars": 100_000,
        "timeoutMs": 30_000,
        "maxRedirects": 5,
        "userAgent": DEFAULT_WEB_FETCH_HTTP_USER_AGENT,
    })
}

pub fn web_fetch_http_mount_payload() -> Value {
    json!({
        "instance": WEB_FETCH_HTTP_MOUNT_ID,
        "descriptors": WEB_FETCH_HTTP_CONTRACTS,
    })
}

pub fn web_fetch_http_mount_payload_with_config(config: &Value) -> Value {
    json!({
        "instance": WEB_FETCH_HTTP_MOUNT_ID,
        "descriptors": WEB_FETCH_HTTP_CONTRACTS,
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
            web_fetch_http_mount_payload(),
            options(timeout),
        )
        .await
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
            web_fetch_http_mount_payload_with_config(&config),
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
            json!({ "instance": WEB_FETCH_HTTP_MOUNT_ID }),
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
                .any(|mount| mount["instance"] == WEB_FETCH_HTTP_MOUNT_ID)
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
    fn provider_mount_cannot_register_tools_or_arbitrary_web_methods() {
        let payload = web_fetch_http_mount_payload();
        assert_eq!(payload["instance"], WEB_FETCH_HTTP_MOUNT_ID);
        let descriptors = payload["descriptors"].as_array().unwrap();
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0]["service"], "dsh.web");
        assert_eq!(
            descriptors[0]["methods"],
            serde_json::json!([{ "name": "registerFetchProvider", "sync": true }])
        );
    }

    #[test]
    fn configured_mount_payload_keeps_descriptors_and_only_supplied_config() {
        let config = json!({
            "maxResponseBytes": 128,
            "maxBodyChars": 64,
            "timeoutMs": MAX_WEB_FETCH_HTTP_TIMEOUT_MS,
            "maxRedirects": 0,
            "userAgent": "custom-agent",
        });
        let payload = web_fetch_http_mount_payload_with_config(&config);
        assert_eq!(payload["config"], config);
        assert_eq!(
            payload["descriptors"],
            web_fetch_http_mount_payload()["descriptors"]
        );
        assert_eq!(default_web_fetch_http_config()["timeoutMs"], 30_000);
        assert_eq!(MAX_WEB_FETCH_HTTP_TIMEOUT_MS, 60_000);
    }
}
