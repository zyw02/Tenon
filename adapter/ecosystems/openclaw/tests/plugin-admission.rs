//! First-pass admission evidence for external plugins with undeclared host seams.
//! Run sequentially: each case boots an independent official Web process.

#[path = "common/mod.rs"]
mod common;

use common::{TestResult, assert_external_start_error};

macro_rules! admission_case {
    ($name:ident, $id:literal, $expected:literal) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "requires AIOS_OPENCLAW_PLUGIN_ROOT and the external plugin tree"]
        async fn $name() -> TestResult<()> {
            assert_external_start_error($id, $expected).await
        }
    };
}

admission_case!(
    a2a_gateway_dependencies_are_explicit,
    "a2a-gateway",
    "@a2a-js/sdk"
);
admission_case!(
    agentloop_sdk_dependency_is_explicit,
    "agentloop",
    "@zte/agentloop-sdk"
);
admission_case!(
    hai_canvas_channel_is_not_faked,
    "hai-canvas-protocol",
    "registerChannel"
);
admission_case!(
    hai_protocol_channel_is_not_faked,
    "hai-protocol",
    "registerChannel"
);
admission_case!(
    observability_dependencies_are_explicit,
    "observability-trace-plugin",
    "@opentelemetry/sdk-trace-base"
);
admission_case!(
    otaf_channel_registration_is_not_faked,
    "otaf_channel",
    "registerChannel"
);
admission_case!(
    plan_act_host_config_boundary_is_explicit,
    "plan-act",
    "reading 'plugins'"
);
admission_case!(
    task_management_gateway_methods_are_not_faked,
    "task-management",
    "registerGatewayMethod"
);
admission_case!(uac_auto_axios_dependency_is_explicit, "uac-auto", "axios");
admission_case!(
    http_adapter_absolute_import_is_not_rewritten,
    "http-adapter-plugin",
    "/home/cosightprodata/extensions/noe-websocket-channel/index.js"
);
admission_case!(
    noe_http_routes_are_not_faked,
    "noe-http-plugin",
    "registerHttpRoute"
);
admission_case!(
    noe_intervene_absolute_import_is_not_rewritten,
    "noe-intervene-plugin",
    "/home/cosightprodata/extensions/noe-websocket-channel/index.js"
);
admission_case!(
    noe_websocket_undeclared_ws_is_not_silently_substituted,
    "noe-websocket-channel",
    "ws"
);
