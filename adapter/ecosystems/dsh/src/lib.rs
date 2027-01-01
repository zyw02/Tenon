#![forbid(unsafe_code)]
//! DSH ecosystem adapters built on the runtime-neutral interop module.

pub mod contracts;
mod direct_tool;
mod fs_local;
mod host;
mod invoker;
pub mod mirror;
mod skill_filesystem;
mod specs;
mod standin;
mod tool_ask_user;
mod tool_bash;
mod tool_fs;
mod tool_present;
mod tool_registry;
mod tool_schedule;
mod tool_skill;
mod tool_todo;
mod tool_web_fetch;

pub use contracts::{
    DirectToolRegistration, DirectToolRegistrationService, DshAgentPreStep, DshAgentPreStepService,
    DshAgents, DshAgentsService, DshAttachments, DshAttachmentsService, DshFs, DshFsBytes,
    DshFsBytesService, DshFsEvents, DshFsEventsService, DshFsMutations, DshFsMutationsService,
    DshFsService, DshFsStream, DshFsStreamService, DshLlm, DshLlmService, DshSchedule,
    DshScheduleService, DshSessionProjections, DshSessionProjectionsService, DshSkills,
    DshSkillsProvider, DshSkillsProviderService, DshSkillsService, DshSystemPrompt,
    DshSystemPromptService, DshTerminals, DshTerminalsService, DshToolRoot, DshToolRootService,
    DshTools, DshToolsLookup, DshToolsLookupService, DshToolsService, DshWeb, DshWebService,
    DshWorkingDirectory, DshWorkingDirectoryService,
};
pub use direct_tool::DirectToolHost;
pub use fs_local::{FS_LOCAL_MOUNT_ID, fs_local_mount_payload};
pub use host::{
    DEFAULT_SCOPE, DshHost, DshResult, SplitComponent, WEB_AGENT_TEST_CONTRACT, WorkerSnapshot,
    web_agent_test_contract,
};
pub use skill_filesystem::{
    SKILL_FILESYSTEM_MOUNT_ID, default_skill_filesystem_config, skill_filesystem_mount_payload,
};
pub use specs::{
    DEFAULT_STARTUP_TIMEOUT, ProviderWorkerOptions, WebProviderWorkerOptions, default_dsh_root,
    plugin_worker_spec, provider_worker_spec, web_provider_worker_spec,
};
pub use standin::{Standin, interop_contract};
pub use tool_ask_user::{
    TOOL_ASK_USER_MOUNT_ID, default_tool_ask_user_config, tool_ask_user_mount_payload,
    tool_ask_user_mount_payload_with_config,
};
pub use tool_bash::{
    DEFAULT_TOOL_BASH_DESCRIPTION, TOOL_BASH_MOUNT_ID, default_tool_bash_config,
    tool_bash_mount_payload, tool_bash_mount_payload_with_config,
};
pub use tool_fs::{
    TOOL_FS_MOUNT_ID, default_tool_fs_config, tool_fs_mount_payload,
    tool_fs_mount_payload_with_config, worker_lifecycle_contract,
};
pub use tool_present::{
    TOOL_PRESENT_MOUNT_ID, default_tool_present_config, tool_present_mount_payload,
};
pub use tool_registry::{
    TOOL_REGISTRY_MOUNT_ID, tool_registry_mount_payload, tool_registry_web_mount_payload,
};
pub use tool_schedule::{TOOL_SCHEDULE_MOUNT_ID, tool_schedule_mount_payload};
pub use tool_skill::{TOOL_SKILL_MOUNT_ID, default_tool_skill_config, tool_skill_mount_payload};
pub use tool_todo::{
    DEFAULT_TOOL_TODO_MAX_REMINDER_CHARS, TOOL_TODO_MIN_REMINDER_CHARS, TOOL_TODO_MOUNT_ID,
    default_tool_todo_config, tool_todo_mount_payload, tool_todo_mount_payload_with_config,
};
pub use tool_web_fetch::{
    DEFAULT_WEB_FETCH_HTTP_USER_AGENT, MAX_WEB_FETCH_HTTP_TIMEOUT_MS, WEB_FETCH_HTTP_MOUNT_ID,
    default_web_fetch_http_config, web_fetch_http_mount_payload,
    web_fetch_http_mount_payload_with_config,
};
