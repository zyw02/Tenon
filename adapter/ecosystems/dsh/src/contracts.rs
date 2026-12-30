//! Rust kernel contracts for the DSH services used by the read-only tool-fs M0.
//!
//! These contracts deliberately expose named methods instead of a generic
//! service-and-method forwarding operation. JSON values carry DSH's tagged
//! object references without making those references part of the Rust API.

use plugin_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The interop major version shared by the DSH M0 contracts.
pub const CONTRACT_VERSION: u16 = 1;

/// The component ids selected by [`crate::DshHost`].
pub const STANDIN_COMPONENT: &str = "adapter.dsh.standin";
pub const TOOL_FS_COMPONENT: &str = "adapter.dsh.tool-fs";
pub const TOOL_BASH_COMPONENT: &str = "adapter.dsh.tool-bash-persistent";
pub const FS_LOCAL_COMPONENT: &str = "adapter.dsh.fs-local";
pub const TOOL_REGISTRY_COMPONENT: &str = "adapter.dsh.tool-registry-native";
pub const TOOL_SCHEDULE_COMPONENT: &str = "adapter.dsh.tool-schedule";
pub const WORKER_MOUNT_CONTRACT: &str = "adapter.dsh.worker";

/// A method in an explicitly authorized DSH contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct MethodDescriptor {
    pub name: &'static str,
    pub sync: bool,
}

/// A versioned allowlist sent to the plugin worker during mount.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ContractDescriptor {
    pub service: &'static str,
    pub version: u16,
    pub methods: &'static [MethodDescriptor],
}

/// Owned wire form of one service snapshot entry. Static descriptors remain the
/// authorization source; this form is only used to validate untrusted reports.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireMethodDescriptor {
    pub name: String,
    pub sync: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireContractDescriptor {
    pub service: String,
    pub version: u16,
    pub methods: Vec<WireMethodDescriptor>,
}

impl WireContractDescriptor {
    pub fn exactly_matches(&self, expected: &ContractDescriptor) -> bool {
        self.service == expected.service
            && self.version == expected.version
            && self.methods.len() == expected.methods.len()
            && self
                .methods
                .iter()
                .zip(expected.methods)
                .all(|(actual, expected)| {
                    actual.name == expected.name && actual.sync == expected.sync
                })
    }
}

pub const FS_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "resolve",
        sync: false,
    },
    MethodDescriptor {
        name: "stat",
        sync: false,
    },
    MethodDescriptor {
        name: "readText",
        sync: false,
    },
    MethodDescriptor {
        name: "processPath",
        sync: true,
    },
];

pub const TOOLS_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "register",
    sync: true,
}];

pub const SYSTEM_PROMPT_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "section",
        sync: true,
    },
    MethodDescriptor {
        name: "getSectionOrder",
        sync: true,
    },
];

pub const WORKING_DIRECTORY_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "ensure",
    sync: false,
}];

pub const FS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.fs",
    version: CONTRACT_VERSION,
    methods: FS_METHODS,
};

pub const TOOLS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.tools",
    version: CONTRACT_VERSION,
    methods: TOOLS_METHODS,
};

pub const TOOLS_ROOT_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "setRoot",
    sync: true,
}];

pub const TOOLS_ROOT_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.tools.root",
    version: CONTRACT_VERSION,
    methods: TOOLS_ROOT_METHODS,
};

pub const SYSTEM_PROMPT_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.systemPrompt",
    version: CONTRACT_VERSION,
    methods: SYSTEM_PROMPT_METHODS,
};

pub const WORKING_DIRECTORY_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.workingDirectory",
    version: CONTRACT_VERSION,
    methods: WORKING_DIRECTORY_METHODS,
};

pub const TERMINALS_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "spawn",
        sync: false,
    },
    MethodDescriptor {
        name: "startSend",
        sync: true,
    },
    MethodDescriptor {
        name: "read",
        sync: true,
    },
    MethodDescriptor {
        name: "kill",
        sync: false,
    },
    MethodDescriptor {
        name: "list",
        sync: true,
    },
];

pub const TERMINALS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.terminals",
    version: CONTRACT_VERSION,
    methods: TERMINALS_METHODS,
};

pub const TOOL_FS_CONTRACTS: &[ContractDescriptor] = &[
    FS_CONTRACT,
    TOOLS_CONTRACT,
    SYSTEM_PROMPT_CONTRACT,
    WORKING_DIRECTORY_CONTRACT,
];

pub const TOOL_BASH_CONTRACTS: &[ContractDescriptor] = &[
    TOOLS_CONTRACT,
    TERMINALS_CONTRACT,
    WORKING_DIRECTORY_CONTRACT,
];

pub const SCHEDULE_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "deliveryLimits",
        sync: true,
    },
    MethodDescriptor {
        name: "create",
        sync: false,
    },
    MethodDescriptor {
        name: "list",
        sync: false,
    },
    MethodDescriptor {
        name: "view",
        sync: false,
    },
    MethodDescriptor {
        name: "edit",
        sync: false,
    },
];

pub const SCHEDULE_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.schedule",
    version: CONTRACT_VERSION,
    methods: SCHEDULE_METHODS,
};

/// Schedule tools keep the Host schedule in B; only their registration and
/// prompt contributions use the existing shared contracts in A.
pub const TOOL_SCHEDULE_CONTRACTS: &[ContractDescriptor] =
    &[TOOLS_CONTRACT, SYSTEM_PROMPT_CONTRACT, SCHEDULE_CONTRACT];

/// Reverse provider split: B calls only these methods on A's original fs-local.
pub const FS_LOCAL_CONTRACTS: &[ContractDescriptor] = &[FS_CONTRACT];

/// Native root selection is a separate privilege from ordinary tool registration.
pub const TOOL_REGISTRY_CONTRACTS: &[ContractDescriptor] = &[TOOLS_ROOT_CONTRACT];

/// Filesystem operations required by the read-only tool-fs configuration.
#[service(
    key = "dsh.fs",
    version = "1.0",
    accessor = "dsh_fs",
    rename_all = "camelCase"
)]
pub trait DshFs {
    async fn resolve(&self, path: String, options: Value) -> Result<Value>;
    async fn stat(&self, target: Value, signal: Option<Value>) -> Result<Value>;
    async fn read_text(&self, target: Value, signal: Option<Value>) -> Result<String>;
    async fn process_path(&self, target: Value) -> Result<String>;
}

/// Tool registration, including tagged callback and disposer references.
#[service(
    key = "dsh.tools",
    version = "1.0",
    accessor = "dsh_tools",
    rename_all = "camelCase"
)]
pub trait DshTools {
    async fn register(&self, tool: Value) -> Result<Value>;
}

/// Replacement of the native root registry, including its synchronous object graph.
#[service(
    key = "dsh.tools.root",
    version = "1.0",
    accessor = "dsh_tool_root",
    rename_all = "camelCase"
)]
pub trait DshToolRoot {
    async fn set_root(&self, registry: Value) -> Result<Value>;
}

/// System-prompt contributions and their centrally owned ordering.
#[service(
    key = "dsh.systemPrompt",
    version = "1.0",
    accessor = "dsh_system_prompt",
    rename_all = "camelCase"
)]
pub trait DshSystemPrompt {
    async fn section(&self, section: Value) -> Result<Value>;
    async fn get_section_order(&self, name: String) -> Result<f64>;
}

/// Owner-scoped PTY operations used by the native persistent Bash tool.
#[service(
    key = "dsh.terminals",
    version = "1.0",
    accessor = "dsh_terminals",
    rename_all = "camelCase"
)]
pub trait DshTerminals {
    async fn spawn(&self, owner: Value, request: Value, signal: Option<Value>) -> Result<Value>;
    async fn start_send(&self, owner: Value, id: String, request: Value) -> Result<Value>;
    async fn read(&self, owner: Value, id: String, request: Value) -> Result<Value>;
    async fn kill(&self, owner: Value, id: String, reason: String) -> Result<bool>;
    async fn list(&self, owner: Value) -> Result<Value>;
}

/// Working-directory recovery used before a tool execution.
#[service(
    key = "dsh.workingDirectory",
    version = "1.0",
    accessor = "dsh_working_directory",
    rename_all = "camelCase"
)]
pub trait DshWorkingDirectory {
    async fn ensure(&self, agent: Value, signal: Option<Value>) -> Result<String>;
}

/// Host-owned schedule operations used by the original schedule tools.
#[service(
    key = "dsh.schedule",
    version = "1.0",
    accessor = "dsh_schedule",
    rename_all = "camelCase"
)]
pub trait DshSchedule {
    async fn delivery_limits(&self) -> Result<Value>;
    async fn create(
        &self,
        request: Value,
        session_id: String,
        signal: Option<Value>,
    ) -> Result<Value>;
    async fn list(&self, request: Value) -> Result<Value>;
    async fn view(&self, request: Value) -> Result<Value>;
    async fn edit(
        &self,
        request: Value,
        session_id: String,
        signal: Option<Value>,
    ) -> Result<Value>;
}

/// Kernel-internal registration of one external direct tool in B's native registry.
#[service(
    key = "adapter.dsh.directTool",
    version = "1.0",
    accessor = "direct_tool_registration",
    rename_all = "camelCase"
)]
pub trait DirectToolRegistration {
    async fn configure(&self, description: Value) -> Result<Value>;
    async fn register(&self, description: Value) -> Result<Value>;
    async fn unregister(&self, name: String) -> Result<Value>;
    async fn continue_hook(&self, token: String, event: Value) -> Result<Value>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_descriptors_are_specific_and_mark_only_native_sync_methods() {
        assert_eq!(TOOL_FS_CONTRACTS.len(), 4);
        assert_eq!(FS_CONTRACT.methods[3].name, "processPath");
        assert!(FS_CONTRACT.methods[3].sync);
        assert!(FS_CONTRACT.methods[..3].iter().all(|method| !method.sync));
        assert!(TOOLS_CONTRACT.methods.iter().all(|method| method.sync));
        assert!(
            SYSTEM_PROMPT_CONTRACT
                .methods
                .iter()
                .all(|method| method.sync)
        );
        assert!(
            WORKING_DIRECTORY_CONTRACT
                .methods
                .iter()
                .all(|method| !method.sync)
        );
        assert!(TOOL_FS_CONTRACTS.iter().all(|contract| {
            !contract.methods.is_empty()
                && contract.methods.iter().all(|method| method.name != "call")
                && contract.service != "remote"
        }));
    }

    #[test]
    fn rust_contract_method_names_match_the_worker_descriptors() {
        assert_eq!(
            DshFsService::METHODS,
            &["resolve", "stat", "readText", "processPath"]
        );
        assert_eq!(DshToolsService::METHODS, &["register"]);
        assert_eq!(DshToolRootService::METHODS, &["setRoot"]);
        assert!(TOOLS_ROOT_CONTRACT.methods[0].sync);
        assert_eq!(TOOL_REGISTRY_CONTRACTS.len(), 1);
        assert!(
            TOOLS_CONTRACT
                .methods
                .iter()
                .all(|method| method.name != "setRoot")
        );
        assert_eq!(
            DshSystemPromptService::METHODS,
            &["section", "getSectionOrder"]
        );
        assert_eq!(DshWorkingDirectoryService::METHODS, &["ensure"]);
        assert_eq!(
            DshTerminalsService::METHODS,
            &["spawn", "startSend", "read", "kill", "list"]
        );
        assert_eq!(
            DshScheduleService::METHODS,
            &["deliveryLimits", "create", "list", "view", "edit"]
        );
        assert!(SCHEDULE_CONTRACT.methods[0].sync);
        assert!(
            SCHEDULE_CONTRACT.methods[1..]
                .iter()
                .all(|method| !method.sync)
        );
        assert_eq!(TOOL_SCHEDULE_CONTRACTS.len(), 3);
        assert!(!TERMINALS_CONTRACT.methods[0].sync);
        assert!(TERMINALS_CONTRACT.methods[1].sync);
        assert!(TERMINALS_CONTRACT.methods[2].sync);
        assert!(!TERMINALS_CONTRACT.methods[3].sync);
        assert!(TERMINALS_CONTRACT.methods[4].sync);
    }
}
