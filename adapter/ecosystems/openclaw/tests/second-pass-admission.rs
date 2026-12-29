//! Second-pass probes after explicitly supplying dependencies or deployment aliases.

#[path = "common/mod.rs"]
mod common;

use common::{TestResult, assert_external_start_error_with_options, external_plugin};
use serde_json::json;
use unified_adapter_openclaw::mount_payload;

const ABSOLUTE_WEBSOCKET_IMPORT: &str =
    "/home/cosightprodata/extensions/noe-websocket-channel/index.js";

fn websocket_alias() -> TestResult<String> {
    let target = external_plugin("noe-websocket-channel")?;
    Ok(serde_json::to_string(&json!({
        ABSOLUTE_WEBSOCKET_IMPORT: target.entry.display().to_string(),
    }))?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the external tree and AIOS_OPENCLAW_DEPENDENCY_ROOT"]
async fn a2a_reaches_its_custom_gateway_sdk_boundary() -> TestResult<()> {
    assert_external_start_error_with_options(
        "a2a-gateway",
        "withOperatorApprovalsGatewayClient",
        mount_payload(),
        |_| {},
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the external tree and AIOS_OPENCLAW_DEPENDENCY_ROOT"]
async fn uac_reaches_runtime_state_after_axios_is_supplied() -> TestResult<()> {
    assert_external_start_error_with_options("uac-auto", "reading 'state'", mount_payload(), |_| {})
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the external tree and AIOS_OPENCLAW_DEPENDENCY_ROOT"]
async fn observability_with_dummy_endpoint_reaches_gateway_hook_boundary() -> TestResult<()> {
    assert_external_start_error_with_options(
        "observability-trace-plugin",
        "gateway_start",
        json!({"pluginConfig":{"endpoint":"http://127.0.0.1:4318"}}),
        |_| {},
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the external tree and explicit layout alias"]
async fn http_adapter_with_explicit_alias_reaches_http_route_boundary() -> TestResult<()> {
    let aliases = websocket_alias()?;
    assert_external_start_error_with_options(
        "http-adapter-plugin",
        "registerHttpRoute",
        mount_payload(),
        move |spec| {
            spec.env
                .insert("AIOS_OPENCLAW_MODULE_ALIASES".into(), aliases);
            spec.env
                .insert("AIOS_OPENCLAW_ALLOW_UNDECLARED".into(), "ws".into());
        },
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the external tree and explicit layout alias"]
async fn noe_intervene_with_explicit_alias_reaches_message_write_boundary() -> TestResult<()> {
    let aliases = websocket_alias()?;
    assert_external_start_error_with_options(
        "noe-intervene-plugin",
        "before_message_write",
        mount_payload(),
        move |spec| {
            spec.env
                .insert("AIOS_OPENCLAW_MODULE_ALIASES".into(), aliases);
            spec.env
                .insert("AIOS_OPENCLAW_ALLOW_UNDECLARED".into(), "ws".into());
        },
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the external tree and explicit undeclared ws admission"]
async fn noe_websocket_with_explicit_ws_reaches_http_route_boundary() -> TestResult<()> {
    assert_external_start_error_with_options(
        "noe-websocket-channel",
        "registerHttpRoute",
        mount_payload(),
        |spec| {
            spec.env
                .insert("AIOS_OPENCLAW_ALLOW_UNDECLARED".into(), "ws".into());
        },
    )
    .await
}
