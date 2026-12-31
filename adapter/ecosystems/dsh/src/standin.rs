//! Kernel service implementations backed by the current native DSH worker.

use std::sync::Arc;

use plugin_sdk::{ComponentError, Result};
use serde_json::{Value, json};
use unified_adapter_interop::{
    Contract, Interop, Result as InteropResult, RoutedCall, current_request_id,
};

use crate::contracts::{
    AGENT_PRE_STEP_CONTRACT, ContractDescriptor, DshAgentPreStep, DshFs, DshSchedule,
    DshSessionProjections, DshSystemPrompt, DshTerminals, DshToolRoot, DshTools, DshToolsLookup,
    DshWeb, DshWorkingDirectory, FS_CONTRACT, SCHEDULE_CONTRACT, SESSION_PROJECTIONS_CONTRACT,
    SYSTEM_PROMPT_CONTRACT, TERMINALS_CONTRACT, TOOLS_CONTRACT, TOOLS_LOOKUP_CONTRACT,
    TOOLS_ROOT_CONTRACT, WEB_CONTRACT, WORKING_DIRECTORY_CONTRACT,
};

/// Convert one static DSH allowlist to the runtime-neutral interop representation.
pub fn interop_contract(descriptor: &ContractDescriptor) -> Contract {
    Contract::new(
        descriptor.service,
        descriptor.version.to_string(),
        descriptor
            .methods
            .iter()
            .map(|method| unified_adapter_interop::Method::new(method.name, method.sync))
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
        // Cordis registration can be reactivated after the mirror request that
        // supplied its dependency has already completed. That lifecycle edge
        // has no business parent; schedule/tool execution keeps the real one.
        let independent = matches!(
            (descriptor.service, method),
            ("dsh.tools", "register")
                | ("dsh.tools.lookup", "get")
                | ("dsh.tools.root", "setRoot")
                | ("dsh.systemPrompt", "section")
                | ("dsh.schedule", "deliveryLimits")
                | ("dsh.web", "registerFetchProvider")
                | ("dsh.sessionProjections", "register" | "ready" | "dispose")
                | ("dsh.agent.preStep", "subscribe")
        );
        self.interop
            .call_remote(RoutedCall {
                consumer: self.consumer.clone(),
                provider: self.provider.clone(),
                contract: interop_contract(descriptor),
                method: method.into(),
                payload: json!({ "args": args }),
                parent: if independent {
                    None
                } else {
                    current_request_id()
                },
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

impl DshToolsLookup for Standin {
    async fn get(&self, name: String, scope: Option<Value>) -> Result<Value> {
        self.call(&TOOLS_LOOKUP_CONTRACT, "get", json!([name, scope]))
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

impl DshSchedule for Standin {
    async fn delivery_limits(&self) -> Result<Value> {
        Ok(self
            .call(&SCHEDULE_CONTRACT, "deliveryLimits", json!([]))
            .await?)
    }

    async fn create(
        &self,
        request: Value,
        session_id: String,
        signal: Option<Value>,
    ) -> Result<Value> {
        Ok(self
            .call(
                &SCHEDULE_CONTRACT,
                "create",
                json!([request, session_id, signal]),
            )
            .await?)
    }

    async fn list(&self, request: Value) -> Result<Value> {
        Ok(self
            .call(&SCHEDULE_CONTRACT, "list", json!([request]))
            .await?)
    }

    async fn view(&self, request: Value) -> Result<Value> {
        Ok(self
            .call(&SCHEDULE_CONTRACT, "view", json!([request]))
            .await?)
    }

    async fn edit(
        &self,
        request: Value,
        session_id: String,
        signal: Option<Value>,
    ) -> Result<Value> {
        Ok(self
            .call(
                &SCHEDULE_CONTRACT,
                "edit",
                json!([request, session_id, signal]),
            )
            .await?)
    }
}

impl DshWeb for Standin {
    async fn register_fetch_provider(&self, provider: Value) -> Result<Value> {
        Ok(self
            .call(&WEB_CONTRACT, "registerFetchProvider", json!([provider]))
            .await?)
    }
}

impl DshSessionProjections for Standin {
    async fn register(&self, definition: Value) -> Result<String> {
        self.string(
            &SESSION_PROJECTIONS_CONTRACT,
            "register",
            json!([definition]),
        )
        .await
    }

    async fn ready(&self, token: String) -> Result<Value> {
        Ok(self
            .call(&SESSION_PROJECTIONS_CONTRACT, "ready", json!([token]))
            .await?)
    }

    async fn dispose(&self, token: String, is_final: bool) -> Result<Value> {
        Ok(self
            .call(
                &SESSION_PROJECTIONS_CONTRACT,
                "dispose",
                json!([token, { "final": is_final }]),
            )
            .await?)
    }
}

impl DshAgentPreStep for Standin {
    async fn subscribe(&self, listener: Value, options: Option<Value>) -> Result<Value> {
        self.call(
            &AGENT_PRE_STEP_CONTRACT,
            "subscribe",
            json!([listener, options]),
        )
        .await
        .map_err(Into::into)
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
