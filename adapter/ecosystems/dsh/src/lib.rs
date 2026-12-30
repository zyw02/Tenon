#![forbid(unsafe_code)]
//! DSH ecosystem adapters built on the runtime-neutral interop module.

pub mod contracts;
mod direct_tool;
mod fs_local;
mod host;
mod invoker;
pub mod mirror;
mod specs;
mod standin;
mod tool_bash;
mod tool_fs;
mod tool_registry;
mod tool_schedule;

pub use contracts::{
    DirectToolRegistration, DirectToolRegistrationService, DshFs, DshFsService, DshSchedule,
    DshScheduleService, DshSystemPrompt, DshSystemPromptService, DshTerminals, DshTerminalsService,
    DshToolRoot, DshToolRootService, DshTools, DshToolsService, DshWorkingDirectory,
    DshWorkingDirectoryService,
};
pub use direct_tool::DirectToolHost;
pub use fs_local::{FS_LOCAL_MOUNT_ID, fs_local_mount_payload};
pub use host::{
    DEFAULT_SCOPE, DshHost, DshResult, SplitComponent, WEB_AGENT_TEST_CONTRACT, WorkerSnapshot,
    web_agent_test_contract,
};
pub use specs::{
    DEFAULT_STARTUP_TIMEOUT, ProviderWorkerOptions, WebProviderWorkerOptions, default_dsh_root,
    plugin_worker_spec, provider_worker_spec, web_provider_worker_spec,
};
pub use standin::{Standin, interop_contract};
pub use tool_bash::{
    DEFAULT_TOOL_BASH_DESCRIPTION, TOOL_BASH_MOUNT_ID, default_tool_bash_config,
    tool_bash_mount_payload, tool_bash_mount_payload_with_config,
};
pub use tool_fs::{TOOL_FS_MOUNT_ID, tool_fs_mount_payload, worker_lifecycle_contract};
pub use tool_registry::{
    TOOL_REGISTRY_MOUNT_ID, tool_registry_mount_payload, tool_registry_web_mount_payload,
};
pub use tool_schedule::{TOOL_SCHEDULE_MOUNT_ID, tool_schedule_mount_payload};
