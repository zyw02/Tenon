#![forbid(unsafe_code)]
//! DSH ecosystem adapters built on the runtime-neutral interop module.

pub mod contracts;
mod host;
mod invoker;
mod specs;
mod standin;
mod tool_fs;

pub use contracts::{
    DshFs, DshFsService, DshSystemPrompt, DshSystemPromptService, DshTools, DshToolsService,
    DshWorkingDirectory, DshWorkingDirectoryService,
};
pub use host::{DEFAULT_SCOPE, DshHost, DshResult, WorkerSnapshot};
pub use specs::{
    ProviderWorkerOptions, default_dsh_root, plugin_worker_spec, provider_worker_spec,
};
pub use standin::{Standin, interop_contract};
pub use tool_fs::{TOOL_FS_MOUNT_ID, tool_fs_mount_payload, worker_lifecycle_contract};
