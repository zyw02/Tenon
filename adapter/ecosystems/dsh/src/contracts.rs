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
pub const WEB_FETCH_HTTP_COMPONENT: &str = "adapter.dsh.web-fetch-http";
pub const TOOL_TODO_COMPONENT: &str = "adapter.dsh.tool-todo";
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
    MethodDescriptor {
        name: "listDir",
        sync: false,
    },
    MethodDescriptor {
        name: "lstat",
        sync: false,
    },
];

pub const FS_MUTATIONS_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "writeText",
        sync: false,
    },
    MethodDescriptor {
        name: "editText",
        sync: false,
    },
    MethodDescriptor {
        name: "patchText",
        sync: false,
    },
    MethodDescriptor {
        name: "deleteFile",
        sync: false,
    },
    MethodDescriptor {
        name: "moveFile",
        sync: false,
    },
];

pub const TOOLS_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "register",
    sync: true,
}];

pub const TOOLS_LOOKUP_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "get",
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

pub const WORKING_DIRECTORY_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "ensure",
        sync: false,
    },
    MethodDescriptor {
        name: "host",
        sync: true,
    },
];

pub const FS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.fs",
    version: CONTRACT_VERSION,
    methods: FS_METHODS,
};

pub const FS_EVENTS_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "observed",
        sync: true,
    },
    MethodDescriptor {
        name: "subscribeObserved",
        sync: true,
    },
    MethodDescriptor {
        name: "writeIntent",
        sync: false,
    },
    MethodDescriptor {
        name: "editIntent",
        sync: false,
    },
    MethodDescriptor {
        name: "deleteIntent",
        sync: false,
    },
];

/// ToolFs-only text mutation methods; other fs consumers remain read-only.
pub const FS_MUTATIONS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.fs.mutations",
    version: CONTRACT_VERSION,
    methods: FS_MUTATIONS_METHODS,
};

/// Synthetic active-dispatch surface for tool-fs's fs/* Cordis events.
pub const FS_EVENTS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.fs.events",
    version: CONTRACT_VERSION,
    methods: FS_EVENTS_METHODS,
};

pub const FS_STREAM_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "streamText",
        sync: false,
    },
    MethodDescriptor {
        name: "next",
        sync: false,
    },
    MethodDescriptor {
        name: "close",
        sync: false,
    },
];

/// ToolFs-only pull-based text stream seam; native iterators stay on B.
pub const FS_STREAM_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.fs.stream",
    version: CONTRACT_VERSION,
    methods: FS_STREAM_METHODS,
};

pub const TOOLS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.tools",
    version: CONTRACT_VERSION,
    methods: TOOLS_METHODS,
};

/// Read-only, non-callable tool lookup used only by the todo component.
pub const TOOLS_LOOKUP_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.tools.lookup",
    version: CONTRACT_VERSION,
    methods: TOOLS_LOOKUP_METHODS,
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

/// ToolFs-only bounded binary read; A decodes B's base64 text to Uint8Array.
pub const FS_BYTES_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "readBytes",
    sync: false,
}];

pub const FS_BYTES_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.fs.bytes",
    version: CONTRACT_VERSION,
    methods: FS_BYTES_METHODS,
};

/// Narrow attachment-store seam for read_image: static limits snapshot and image save.
pub const ATTACHMENTS_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "imageLimits",
        sync: true,
    },
    MethodDescriptor {
        name: "saveImage",
        sync: false,
    },
];

pub const ATTACHMENTS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.attachments",
    version: CONTRACT_VERSION,
    methods: ATTACHMENTS_METHODS,
};

/// Narrow model metadata lookup for the image route capability check.
pub const LLM_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "resolveModelInfo",
    sync: false,
}];

pub const LLM_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.llm",
    version: CONTRACT_VERSION,
    methods: LLM_METHODS,
};

pub const TOOL_FS_CONTRACTS: &[ContractDescriptor] = &[
    FS_CONTRACT,
    FS_MUTATIONS_CONTRACT,
    TOOLS_CONTRACT,
    SYSTEM_PROMPT_CONTRACT,
    WORKING_DIRECTORY_CONTRACT,
    FS_EVENTS_CONTRACT,
    FS_STREAM_CONTRACT,
    FS_BYTES_CONTRACT,
    ATTACHMENTS_CONTRACT,
    LLM_CONTRACT,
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

pub const WEB_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "registerFetchProvider",
    sync: true,
}];

pub const WEB_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.web",
    version: CONTRACT_VERSION,
    methods: WEB_METHODS,
};

/// A fetch provider registers into B's native WebRuntime; tool-web and all
/// readiness events remain native in B.
pub const WEB_FETCH_HTTP_CONTRACTS: &[ContractDescriptor] = &[WEB_CONTRACT];

pub const SKILLS_PROVIDER_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "registerProvider",
    sync: true,
}];

/// Synthetic alias for B's native SkillRegistry registration surface only.
/// Its Cordis property is `skills`; B's real SkillRegistry remains native.
pub const SKILLS_PROVIDER_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.skills.provider",
    version: CONTRACT_VERSION,
    methods: SKILLS_PROVIDER_METHODS,
};

pub const SKILLS_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "list",
        sync: false,
    },
    MethodDescriptor {
        name: "get",
        sync: false,
    },
    MethodDescriptor {
        name: "snapshot",
        sync: false,
    },
];

/// Read-only lookup surface on B's native SkillRegistry. Registration remains
/// on the separate `dsh.skills.provider` contract and is never exposed here.
pub const SKILLS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.skills",
    version: CONTRACT_VERSION,
    methods: SKILLS_METHODS,
};

/// Original filesystem skill provider in A uses B's skill provider registry,
/// B's filesystem and B's native fs observations, never native fs-local or
/// dsh-skill in A.
pub const SKILL_FILESYSTEM_CONTRACTS: &[ContractDescriptor] =
    &[FS_CONTRACT, SKILLS_PROVIDER_CONTRACT, FS_EVENTS_CONTRACT];

pub const SESSION_PROJECTION_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "register",
        sync: true,
    },
    MethodDescriptor {
        name: "ready",
        sync: false,
    },
    MethodDescriptor {
        name: "dispose",
        sync: false,
    },
];

pub const SESSION_PROJECTIONS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.sessionProjections",
    version: CONTRACT_VERSION,
    methods: SESSION_PROJECTION_METHODS,
};

pub const AGENT_PRE_STEP_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "subscribe",
    sync: true,
}];

/// Synthetic subscription seam over B's native `agent/pre-step` waterfall.
pub const AGENT_PRE_STEP_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.agent.preStep",
    version: CONTRACT_VERSION,
    methods: AGENT_PRE_STEP_METHODS,
};

pub const TOOL_TODO_CONTRACTS: &[ContractDescriptor] = &[
    TOOLS_CONTRACT,
    TOOLS_LOOKUP_CONTRACT,
    SESSION_PROJECTIONS_CONTRACT,
    AGENT_PRE_STEP_CONTRACT,
];

pub const AGENTS_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "turnBoundaryOf",
    sync: true,
}];

pub const AGENTS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.agents",
    version: CONTRACT_VERSION,
    methods: AGENTS_METHODS,
};

pub const TOOLS_RESULT_METHODS: &[MethodDescriptor] = &[MethodDescriptor {
    name: "subscribe",
    sync: true,
}];

/// Synthetic registration surface over B's native `tools/result` event.
pub const TOOLS_RESULT_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.tools.result",
    version: CONTRACT_VERSION,
    methods: TOOLS_RESULT_METHODS,
};

pub const TOOL_PRESENT_CONTRACTS: &[ContractDescriptor] = &[
    TOOLS_CONTRACT,
    TOOLS_RESULT_CONTRACT,
    FS_CONTRACT,
    AGENTS_CONTRACT,
    WORKING_DIRECTORY_CONTRACT,
];

pub const USER_QUESTIONS_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "ask",
        sync: false,
    },
    MethodDescriptor {
        name: "askTimed",
        sync: false,
    },
];

/// B's native user-questions seam, exposing `ask` and native `askTimed` to A.
pub const USER_QUESTIONS_CONTRACT: ContractDescriptor = ContractDescriptor {
    service: "dsh.userQuestions",
    version: CONTRACT_VERSION,
    methods: USER_QUESTIONS_METHODS,
};

pub const TOOL_ASK_USER_CONTRACTS: &[ContractDescriptor] =
    &[TOOLS_CONTRACT, USER_QUESTIONS_CONTRACT];

/// Skill tools keep B's native SkillRegistry as the source of truth; the split
/// surface is a read-only lookup plus ordinary tool registration.
pub const TOOL_SKILL_CONTRACTS: &[ContractDescriptor] = &[
    AGENTS_CONTRACT,
    TOOLS_CONTRACT,
    SKILLS_CONTRACT,
    WORKING_DIRECTORY_CONTRACT,
    AGENT_PRE_STEP_CONTRACT,
];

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
    async fn list_dir(&self, target: Value, signal: Option<Value>) -> Result<Value>;
    async fn lstat(&self, path: String, options: Value, signal: Option<Value>) -> Result<Value>;
}

/// Text mutation methods isolated to ToolFs's dedicated provider contract.
#[service(
    key = "dsh.fs.mutations",
    version = "1.0",
    accessor = "dsh_fs_mutations",
    rename_all = "camelCase"
)]
pub trait DshFsMutations {
    async fn write_text(
        &self,
        target: Value,
        content: String,
        expected: Option<Value>,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value>;
    async fn edit_text(
        &self,
        target: Value,
        edit: Value,
        expected: Option<Value>,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value>;
    async fn patch_text(
        &self,
        target: Value,
        hunks: Value,
        expected: Option<Value>,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value>;
    async fn delete_file(
        &self,
        target: Value,
        expected: Option<Value>,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value>;
    async fn move_file(
        &self,
        source: Value,
        destination: Value,
        options: Value,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value>;
}

/// Active `fs/observed` and `fs/*-intent` dispatch owned by native B Cordis.
#[service(
    key = "dsh.fs.events",
    version = "1.0",
    accessor = "dsh_fs_events",
    rename_all = "camelCase"
)]
pub trait DshFsEvents {
    async fn observed(
        &self,
        target: Value,
        observation: Value,
        actor: Option<Value>,
    ) -> Result<Value>;
    async fn subscribe_observed(&self, listener: Value) -> Result<Value>;
    async fn write_intent(&self, target: Value, actor: Option<Value>, next: Value)
    -> Result<Value>;
    async fn edit_intent(&self, target: Value, actor: Option<Value>, next: Value) -> Result<Value>;
    async fn delete_intent(
        &self,
        target: Value,
        actor: Option<Value>,
        next: Value,
    ) -> Result<Value>;
}

/// ToolFs-only stream handle/pull/close protocol over B's native streamText.
#[service(
    key = "dsh.fs.stream",
    version = "1.0",
    accessor = "dsh_fs_stream",
    rename_all = "camelCase"
)]
pub trait DshFsStream {
    async fn stream_text(&self, target: Value, signal: Option<Value>) -> Result<Value>;
    async fn next(&self, id: String) -> Result<Value>;
    async fn close(&self, id: String) -> Result<Value>;
}

/// ToolFs-only bounded byte read returning base64 text from B's native fs.
#[service(
    key = "dsh.fs.bytes",
    version = "1.0",
    accessor = "dsh_fs_bytes",
    rename_all = "camelCase"
)]
pub trait DshFsBytes {
    async fn read_bytes(
        &self,
        target: Value,
        signal: Option<Value>,
        max_bytes: u64,
    ) -> Result<String>;
}

/// Attachment limits projection and durable image save on B's native store.
#[service(
    key = "dsh.attachments",
    version = "1.0",
    accessor = "dsh_attachments",
    rename_all = "camelCase"
)]
pub trait DshAttachments {
    async fn image_limits(&self) -> Result<Value>;
    async fn save_image(&self, input: Value) -> Result<Value>;
}

/// Exact model metadata lookup on B's native LlmRuntime.
#[service(
    key = "dsh.llm",
    version = "1.0",
    accessor = "dsh_llm",
    rename_all = "camelCase"
)]
pub trait DshLlm {
    async fn resolve_model_info(
        &self,
        provider: String,
        model: String,
        signal: Option<Value>,
    ) -> Result<Value>;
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

/// Restricted tool-presence lookup; returns only non-callable metadata.
#[service(
    key = "dsh.tools.lookup",
    version = "1.0",
    accessor = "dsh_tools_lookup",
    rename_all = "camelCase"
)]
pub trait DshToolsLookup {
    async fn get(&self, name: String, scope: Option<Value>) -> Result<Value>;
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
    async fn host(&self, session: Value) -> Result<Value>;
}

/// Synchronous provider registration on B's native SkillRegistry.
#[service(
    key = "dsh.skills.provider",
    version = "1.0",
    accessor = "dsh_skills_provider",
    rename_all = "camelCase"
)]
pub trait DshSkillsProvider {
    async fn register_provider(&self, factory: Value) -> Result<Value>;
}

/// Async skill discovery/lookup against B's native SkillRegistry.
#[service(
    key = "dsh.skills",
    version = "1.0",
    accessor = "dsh_skills",
    rename_all = "camelCase"
)]
pub trait DshSkills {
    async fn list(&self, options: Value) -> Result<Value>;
    async fn get(&self, name: String, options: Value) -> Result<Value>;
    async fn snapshot(&self, options: Value) -> Result<Value>;
}

/// Synchronous Agent identity resolution on B's native session registry.
#[service(
    key = "dsh.agents",
    version = "1.0",
    accessor = "dsh_agents",
    rename_all = "camelCase"
)]
pub trait DshAgents {
    async fn turn_boundary_of(&self, session: Value) -> Result<Value>;
}

/// Synchronous subscription to B's native `tools/result` event.
#[service(
    key = "dsh.tools.result",
    version = "1.0",
    accessor = "dsh_tools_result",
    rename_all = "camelCase"
)]
pub trait DshToolsResult {
    async fn subscribe(&self, listener: Value) -> Result<Value>;
}

/// Legacy human question seam over B's native UserQuestionService and scoped waterfall.
#[service(
    key = "dsh.userQuestions",
    version = "1.0",
    accessor = "dsh_user_questions",
    rename_all = "camelCase"
)]
pub trait DshUserQuestions {
    async fn ask(&self, request: Value) -> Result<Value>;
    async fn ask_timed(&self, request: Value, call_id: Value, timeout_ms: Value) -> Result<Value>;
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

/// Registration of an anonymous or credentialed fetch provider in B's WebRuntime.
#[service(
    key = "dsh.web",
    version = "1.0",
    accessor = "dsh_web",
    rename_all = "camelCase"
)]
pub trait DshWeb {
    async fn register_fetch_provider(&self, provider: Value) -> Result<Value>;
}

/// Registration lifecycle for a native Session Projection unit.
#[service(
    key = "dsh.sessionProjections",
    version = "1.0",
    accessor = "dsh_session_projections",
    rename_all = "camelCase"
)]
pub trait DshSessionProjections {
    async fn register(&self, definition: Value) -> Result<String>;
    async fn ready(&self, token: String) -> Result<Value>;
    async fn dispose(&self, token: String, is_final: bool) -> Result<Value>;
}

/// Synchronous subscription to B's native `agent/pre-step` async waterfall.
#[service(
    key = "dsh.agent.preStep",
    version = "1.0",
    accessor = "dsh_agent_pre_step",
    rename_all = "camelCase"
)]
pub trait DshAgentPreStep {
    async fn subscribe(&self, listener: Value, options: Option<Value>) -> Result<Value>;
}

/// Kernel-internal registration of one external direct tool in B's native registry.
#[service(
    key = "adapter.dsh.directTool",
    version = "1.2",
    accessor = "direct_tool_registration",
    rename_all = "camelCase"
)]
pub trait DirectToolRegistration {
    async fn configure(&self, description: Value) -> Result<Value>;
    async fn unconfigure(&self) -> Result<Value>;
    async fn register(&self, description: Value) -> Result<Value>;
    async fn restore(&self, description: Value) -> Result<Value>;
    async fn unregister(&self, name: String) -> Result<Value>;
    async fn continue_hook(&self, token: String, event: Value) -> Result<Value>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_descriptors_are_specific_and_mark_only_native_sync_methods() {
        assert_eq!(TOOL_FS_CONTRACTS.len(), 10);
        assert_eq!(FS_CONTRACT.methods.len(), 6);
        assert_eq!(FS_MUTATIONS_CONTRACT.methods.len(), 5);
        assert_eq!(FS_STREAM_CONTRACT.methods.len(), 3);
        assert_eq!(FS_BYTES_CONTRACT.methods.len(), 1);
        assert!(!FS_BYTES_CONTRACT.methods[0].sync);
        assert_eq!(ATTACHMENTS_CONTRACT.methods.len(), 2);
        assert!(ATTACHMENTS_CONTRACT.methods[0].sync);
        assert!(!ATTACHMENTS_CONTRACT.methods[1].sync);
        assert_eq!(LLM_CONTRACT.methods.len(), 1);
        assert!(!LLM_CONTRACT.methods[0].sync);
        assert!(FS_STREAM_CONTRACT.methods.iter().all(|method| !method.sync));
        assert!(
            FS_MUTATIONS_CONTRACT
                .methods
                .iter()
                .all(|method| !method.sync)
        );
        assert_eq!(FS_CONTRACT.methods[3].name, "processPath");
        assert!(FS_CONTRACT.methods[3].sync);
        assert_eq!(FS_CONTRACT.methods[5].name, "lstat");
        assert!(!FS_CONTRACT.methods[4].sync);
        assert!(FS_CONTRACT.methods[..3].iter().all(|method| !method.sync));
        assert!(TOOLS_CONTRACT.methods.iter().all(|method| method.sync));
        assert!(
            SYSTEM_PROMPT_CONTRACT
                .methods
                .iter()
                .all(|method| method.sync)
        );
        assert!(!WORKING_DIRECTORY_CONTRACT.methods[0].sync);
        assert!(WORKING_DIRECTORY_CONTRACT.methods[1].sync);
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
            &[
                "resolve",
                "stat",
                "readText",
                "processPath",
                "listDir",
                "lstat"
            ]
        );
        assert_eq!(
            DshFsMutationsService::METHODS,
            &[
                "writeText",
                "editText",
                "patchText",
                "deleteFile",
                "moveFile"
            ]
        );
        assert_eq!(
            DshFsEventsService::METHODS,
            &[
                "observed",
                "subscribeObserved",
                "writeIntent",
                "editIntent",
                "deleteIntent"
            ]
        );
        assert_eq!(
            DshFsStreamService::METHODS,
            &["streamText", "next", "close"]
        );
        assert_eq!(DshFsBytesService::METHODS, &["readBytes"]);
        assert_eq!(
            DshAttachmentsService::METHODS,
            &["imageLimits", "saveImage"]
        );
        assert_eq!(DshLlmService::METHODS, &["resolveModelInfo"]);
        assert!(FS_EVENTS_CONTRACT.methods[0].sync);
        assert!(FS_EVENTS_CONTRACT.methods[1].sync);
        assert!(
            FS_EVENTS_CONTRACT.methods[2..]
                .iter()
                .all(|method| !method.sync)
        );
        assert_eq!(DshSkillsProviderService::METHODS, &["registerProvider"]);
        assert!(SKILLS_PROVIDER_CONTRACT.methods[0].sync);
        assert_eq!(SKILL_FILESYSTEM_CONTRACTS.len(), 3);
        assert_eq!(SKILL_FILESYSTEM_CONTRACTS[2].service, "dsh.fs.events");
        assert_eq!(DshSkillsService::METHODS, &["list", "get", "snapshot"]);
        assert_eq!(SKILLS_CONTRACT.service, "dsh.skills");
        assert!(
            !SKILLS_CONTRACT
                .methods
                .iter()
                .any(|method| method.name == "registerProvider" || method.sync)
        );
        assert_eq!(DshAgentsService::METHODS, &["turnBoundaryOf"]);
        assert!(AGENTS_CONTRACT.methods.iter().all(|method| method.sync));
        assert_eq!(DshToolsService::METHODS, &["register"]);
        assert_eq!(DshToolsLookupService::METHODS, &["get"]);
        assert!(TOOLS_LOOKUP_CONTRACT.methods[0].sync);
        assert_eq!(TOOLS_LOOKUP_CONTRACT.service, "dsh.tools.lookup");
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
        assert_eq!(DshWorkingDirectoryService::METHODS, &["ensure", "host"]);
        assert!(!WORKING_DIRECTORY_CONTRACT.methods[0].sync);
        assert!(WORKING_DIRECTORY_CONTRACT.methods[1].sync);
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
        assert_eq!(DshWebService::METHODS, &["registerFetchProvider"]);
        assert!(WEB_CONTRACT.methods[0].sync);
        assert_eq!(WEB_FETCH_HTTP_CONTRACTS.len(), 1);
        assert_eq!(
            DshSessionProjectionsService::METHODS,
            &["register", "ready", "dispose"]
        );
        assert!(SESSION_PROJECTIONS_CONTRACT.methods[0].sync);
        assert!(
            SESSION_PROJECTIONS_CONTRACT.methods[1..]
                .iter()
                .all(|method| !method.sync)
        );
        assert_eq!(TOOL_TODO_CONTRACTS.len(), 4);
        for contracts in [
            TOOL_FS_CONTRACTS,
            TOOL_BASH_CONTRACTS,
            TOOL_SCHEDULE_CONTRACTS,
        ] {
            assert!(
                contracts
                    .iter()
                    .all(|contract| contract.service != "dsh.tools.lookup")
            );
        }
        assert_eq!(DshAgentPreStepService::METHODS, &["subscribe"]);
        assert_eq!(AGENT_PRE_STEP_CONTRACT.service, "dsh.agent.preStep");
        assert!(AGENT_PRE_STEP_CONTRACT.methods[0].sync);
        assert_eq!(TOOL_SKILL_CONTRACTS.len(), 5);
        assert!(
            !SKILLS_CONTRACT
                .methods
                .iter()
                .any(|method| method.name == "registerProvider")
        );
        assert!(!TERMINALS_CONTRACT.methods[0].sync);
        assert!(TERMINALS_CONTRACT.methods[1].sync);
        assert!(TERMINALS_CONTRACT.methods[2].sync);
        assert!(!TERMINALS_CONTRACT.methods[3].sync);
        assert!(TERMINALS_CONTRACT.methods[4].sync);
    }
}
