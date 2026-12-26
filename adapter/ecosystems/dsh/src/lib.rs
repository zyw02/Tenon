#![forbid(unsafe_code)]
//! DSH ecosystem adapters built on the runtime-neutral interop module.

pub mod contracts;
mod direct_tool;
mod host;
mod invoker;
mod specs;
mod standin;
mod tool_bash;
mod tool_fs;

pub use contracts::{
    DirectToolRegistration, DirectToolRegistrationService, DshFs, DshFsService, DshSystemPrompt,
    DshSystemPromptService, DshTerminals, DshTerminalsService, DshTools, DshToolsService,
    DshWorkingDirectory, DshWorkingDirectoryService,
};
pub use direct_tool::DirectToolHost;
pub use host::{DEFAULT_SCOPE, DshHost, DshResult, SplitComponent, WorkerSnapshot};
pub use specs::{
    DEFAULT_STARTUP_TIMEOUT, ProviderWorkerOptions, default_dsh_root, plugin_worker_spec,
    provider_worker_spec,
};
pub use standin::{Standin, interop_contract};
pub use tool_bash::{TOOL_BASH_MOUNT_ID, tool_bash_mount_payload};
pub use tool_fs::{TOOL_FS_MOUNT_ID, tool_fs_mount_payload, worker_lifecycle_contract};
