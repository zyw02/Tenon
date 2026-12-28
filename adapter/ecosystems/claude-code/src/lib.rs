#![forbid(unsafe_code)]
//! Direct Claude Code Mod tools without an MCP server or Claude agent loop.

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

pub const DICE_TOOL: &str = "mcp__dice-tool__roll";

pub const CLAUDE_REGISTRATION_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "configure",
        sync: false,
    },
    MethodDescriptor {
        name: "register",
        sync: false,
    },
    MethodDescriptor {
        name: "unregister",
        sync: false,
    },
    MethodDescriptor {
        name: "continue",
        sync: false,
    },
];

pub const CLAUDE_REGISTRATION: ContractDescriptor = ContractDescriptor {
    service: "claudeCode.mod.directTool",
    version: 1,
    methods: CLAUDE_REGISTRATION_METHODS,
};

pub fn worker_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("node/worker.mjs")
}

pub fn plugin_worker_spec(node: &Path, worker: &Path, cwd: &Path, plugin: &Path) -> WorkerSpec {
    WorkerSpec {
        program: node.to_path_buf(),
        args: vec![worker.display().to_string()],
        cwd: Some(cwd.to_path_buf()),
        env: HashMap::from([
            ("AIOS_CLAUDE_PLUGIN".into(), plugin.display().to_string()),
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
        &CLAUDE_REGISTRATION,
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
            Path::new("/plugin.ts"),
        );
        assert_eq!(
            spec.env["DEEPSEEK_API_KEY"],
            "unified-adapter-m0-not-a-credential"
        );
    }

    #[test]
    fn registration_is_not_an_mcp_or_generic_call_contract() {
        assert_eq!(CLAUDE_REGISTRATION.service, "claudeCode.mod.directTool");
        assert_eq!(CLAUDE_REGISTRATION.methods.len(), 4);
        assert!(
            CLAUDE_REGISTRATION.methods.iter().all(|method| {
                method.name != "call" && method.name != "execute" && !method.sync
            })
        );
    }
}
