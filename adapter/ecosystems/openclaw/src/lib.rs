#![forbid(unsafe_code)]
//! Direct OpenClaw tool registration without an OpenClaw agent loop or gateway.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    DirectToolHost,
    contracts::{ContractDescriptor, MethodDescriptor},
};
use unified_adapter_interop::WorkerSpec;

pub const CORRELATION_TOOL: &str = "generate_correlation_id";

pub const OPENCLAW_REGISTRATION_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "register",
        sync: true,
    },
    MethodDescriptor {
        name: "unregister",
        sync: false,
    },
];

pub const OPENCLAW_REGISTRATION: ContractDescriptor = ContractDescriptor {
    service: "openclaw.directTool",
    version: 1,
    methods: OPENCLAW_REGISTRATION_METHODS,
};

pub fn default_openclaw_root() -> PathBuf {
    std::env::var_os("AIOS_OPENCLAW_ROOT").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../openclaw-releases"),
        PathBuf::from,
    )
}

pub fn worker_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("node/worker.mjs")
}

pub fn plugin_worker_spec(
    node: &Path,
    worker: &Path,
    cwd: &Path,
    openclaw_root: &Path,
    plugin: &Path,
) -> WorkerSpec {
    WorkerSpec {
        program: node.to_path_buf(),
        args: vec![worker.display().to_string()],
        cwd: Some(cwd.to_path_buf()),
        env: HashMap::from([
            (
                "AIOS_OPENCLAW_ROOT".into(),
                openclaw_root.display().to_string(),
            ),
            ("AIOS_OPENCLAW_PLUGIN".into(), plugin.display().to_string()),
            (
                "DEEPSEEK_API_KEY".into(),
                "unified-adapter-m0-not-a-credential".into(),
            ),
        ]),
        startup_timeout: unified_adapter_dsh::DEFAULT_STARTUP_TIMEOUT,
        pipe_stdio: false,
    }
}

pub async fn start(
    root: impl AsRef<Path>,
    plugin_spec: WorkerSpec,
    provider_spec: WorkerSpec,
    plugin_payload: Value,
) -> unified_adapter_dsh::DshResult<DirectToolHost> {
    DirectToolHost::start(
        root,
        plugin_spec,
        provider_spec,
        &OPENCLAW_REGISTRATION,
        plugin_payload,
    )
    .await
}

pub fn mount_payload() -> Value {
    json!({})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_worker_never_inherits_the_live_model_credential() {
        let spec = plugin_worker_spec(
            Path::new("/node"),
            Path::new("/worker.mjs"),
            Path::new("/work"),
            Path::new("/openclaw"),
            Path::new("/plugin.ts"),
        );
        assert_eq!(
            spec.env["DEEPSEEK_API_KEY"],
            "unified-adapter-m0-not-a-credential"
        );
    }

    #[test]
    fn registration_is_a_dedicated_two_method_contract() {
        assert_eq!(OPENCLAW_REGISTRATION.service, "openclaw.directTool");
        assert_eq!(OPENCLAW_REGISTRATION.methods.len(), 2);
        assert!(OPENCLAW_REGISTRATION.methods[0].sync);
        assert!(!OPENCLAW_REGISTRATION.methods[1].sync);
        assert!(
            OPENCLAW_REGISTRATION
                .methods
                .iter()
                .all(|method| { method.name != "call" && method.name != "execute" })
        );
    }
}
