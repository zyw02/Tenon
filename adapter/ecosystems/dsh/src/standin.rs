//! Kernel service implementations backed by the current native DSH worker.

use std::sync::Arc;

use aios_adapter_interop::{
    Contract, Interop, Result as InteropResult, RoutedCall, current_request_id,
};
use plugin_sdk::{ComponentError, prelude::*};
use serde_json::{Value, json};

use crate::contracts::{
    ContractDescriptor, DshFs, DshFsService, DshSystemPrompt, DshSystemPromptService, DshTerminals,
    DshTerminalsService, DshToolRoot, DshToolRootService, DshTools, DshToolsService,
    DshWorkingDirectory, DshWorkingDirectoryService, FS_CONTRACT, SYSTEM_PROMPT_CONTRACT,
    TERMINALS_CONTRACT, TOOLS_CONTRACT, TOOLS_ROOT_CONTRACT, WORKING_DIRECTORY_CONTRACT,
};

/// Convert one static DSH allowlist to the runtime-neutral interop representation.
pub fn interop_contract(descriptor: &ContractDescriptor) -> Contract {
    Contract::new(
        descriptor.service,
        descriptor.version.to_string(),
        descriptor
            .methods
            .iter()
            .map(|method| aios_adapter_interop::Method::new(method.name, method.sync))
            .collect(),
    )
}

/// The provider identity is stable across restarts; interop selects the live epoch.
#[derive(Clone)]
pub struct Standin {
    interop: Arc<Interop>,
    consumer: String,
    provider: String,
}

impl Standin {
    pub fn new(interop: Arc<Interop>, consumer: String, provider: String) -> Self {
        Self {
            interop,
            consumer,
            provider,
        }
    }

    async fn call(
        &self,
        descriptor: &'static ContractDescriptor,
        method: &'static str,
        args: Value,
    ) -> InteropResult<Value> {
        self.interop
            .call_remote(RoutedCall {
                consumer: self.consumer.clone(),
                provider: self.provider.clone(),
                contract: interop_contract(descriptor),
                method: method.into(),
                payload: json!({ "args": args }),
                parent: current_request_id(),
                deadline: None,
            })
            .await
    }

    async fn string(
        &self,
        descriptor: &'static ContractDescriptor,
        method: &'static str,
        args: Value,
    ) -> Result<String> {
        let value = self.call(descriptor, method, args).await?;
        serde_json::from_value(value).map_err(|error| Box::new(error) as ComponentError)
    }
}

impl DshFs for Standin {
    async fn resolve(&self, path: String, options: Value) -> Result<Value> {
        Ok(self
            .call(&FS_CONTRACT, "resolve", json!([path, options]))
            .await?)
    }

    async fn stat(&self, target: Value, signal: Option<Value>) -> Result<Value> {
        Ok(self
            .call(&FS_CONTRACT, "stat", json!([target, signal]))
            .await?)
    }

    async fn read_text(&self, target: Value, signal: Option<Value>) -> Result<String> {
        self.string(&FS_CONTRACT, "readText", json!([target, signal]))
            .await
    }

    async fn process_path(&self, target: Value) -> Result<String> {
        self.string(&FS_CONTRACT, "processPath", json!([target]))
            .await
    }
}

impl DshTools for Standin {
    async fn register(&self, tool: Value) -> Result<Value> {
        self.call(&TOOLS_CONTRACT, "register", json!([tool]))
            .await
            .map_err(Into::into)
    }
}

impl DshToolRoot for Standin {
    async fn set_root(&self, registry: Value) -> Result<Value> {
        self.call(&TOOLS_ROOT_CONTRACT, "setRoot", json!([registry]))
            .await
            .map_err(Into::into)
    }
}

impl DshSystemPrompt for Standin {
    async fn section(&self, section: Value) -> Result<Value> {
        self.call(&SYSTEM_PROMPT_CONTRACT, "section", json!([section]))
            .await
            .map_err(Into::into)
    }

    async fn get_section_order(&self, name: String) -> Result<f64> {
        let value = self
            .call(&SYSTEM_PROMPT_CONTRACT, "getSectionOrder", json!([name]))
            .await?;
        serde_json::from_value(value).map_err(|error| Box::new(error) as ComponentError)
    }
}

impl DshTerminals for Standin {
    async fn spawn(&self, owner: Value, request: Value, signal: Option<Value>) -> Result<Value> {
        Ok(self
            .call(
                &TERMINALS_CONTRACT,
                "spawn",
                json!([owner, request, signal]),
            )
            .await?)
    }

    async fn start_send(&self, owner: Value, id: String, request: Value) -> Result<Value> {
        Ok(self
            .call(
                &TERMINALS_CONTRACT,
                "startSend",
                json!([owner, id, request]),
            )
            .await?)
    }

    async fn read(&self, owner: Value, id: String, request: Value) -> Result<Value> {
        Ok(self
            .call(&TERMINALS_CONTRACT, "read", json!([owner, id, request]))
            .await?)
    }

    async fn kill(&self, owner: Value, id: String, reason: String) -> Result<bool> {
        let value = self
            .call(&TERMINALS_CONTRACT, "kill", json!([owner, id, reason]))
            .await?;
        serde_json::from_value(value).map_err(|error| Box::new(error) as ComponentError)
    }

    async fn list(&self, owner: Value) -> Result<Value> {
        Ok(self
            .call(&TERMINALS_CONTRACT, "list", json!([owner]))
            .await?)
    }
}

impl DshWorkingDirectory for Standin {
    async fn ensure(&self, agent: Value, signal: Option<Value>) -> Result<String> {
        self.string(
            &WORKING_DIRECTORY_CONTRACT,
            "ensure",
            json!([agent, signal]),
        )
        .await
    }
}

/// Register only the reverse fs provider branch. Keeping the other services
/// out of the Kernel surface prevents unrelated B→A forwarding.
pub fn register_fs(
    builder: &mut impl plugin_sdk::host::PluginRegistry,
    standin: Standin,
) -> std::result::Result<(), kernel::AssemblyError> {
    let manifest = Manifest::new(crate::contracts::STANDIN_COMPONENT).provide::<DshFsService>(0);
    plugin_sdk::host::register(builder, manifest, move |ctx| {
        ctx.provide::<DshFsService>(standin.clone())
    })
}

/// Register the provider branch. Its imports are empty because interop, not a
/// second in-kernel provider, owns the native worker route.
pub fn register(
    builder: &mut impl plugin_sdk::host::PluginRegistry,
    standin: Standin,
) -> std::result::Result<(), kernel::AssemblyError> {
    let manifest = Manifest::new(crate::contracts::STANDIN_COMPONENT)
        .provide::<DshFsService>(0)
        .provide::<DshToolsService>(0)
        .provide::<DshToolRootService>(0)
        .provide::<DshSystemPromptService>(0)
        .provide::<DshTerminalsService>(0)
        .provide::<DshWorkingDirectoryService>(0);
    plugin_sdk::host::register(builder, manifest, move |ctx| {
        ctx.provide::<DshFsService>(standin.clone())?;
        ctx.provide::<DshToolsService>(standin.clone())?;
        ctx.provide::<DshToolRootService>(standin.clone())?;
        ctx.provide::<DshSystemPromptService>(standin.clone())?;
        ctx.provide::<DshTerminalsService>(standin.clone())?;
        ctx.provide::<DshWorkingDirectoryService>(standin.clone())
    })
}
