//! Kernel service implementations backed by the current native DSH worker.

use std::sync::Arc;

use plugin_sdk::{ComponentError, Result};
use serde_json::{Value, json};
use unified_adapter_interop::{
    Contract, Interop, Result as InteropResult, RoutedCall, current_request_id,
};

use crate::contracts::{
    AGENT_PRE_STEP_CONTRACT, AGENTS_CONTRACT, ATTACHMENTS_CONTRACT, ContractDescriptor,
    DshAgentPreStep, DshAgents, DshAttachments, DshFs, DshFsBytes, DshFsEvents, DshFsMutations,
    DshFsStream, DshLlm, DshSchedule, DshSessionProjections, DshSkills, DshSkillsProvider,
    DshSystemPrompt, DshTerminals, DshToolRoot, DshTools, DshToolsLookup, DshToolsResult,
    DshUserQuestions, DshWeb, DshWorkingDirectory, FS_BYTES_CONTRACT, FS_CONTRACT,
    FS_EVENTS_CONTRACT, FS_MUTATIONS_CONTRACT, FS_STREAM_CONTRACT, LLM_CONTRACT, SCHEDULE_CONTRACT,
    SESSION_PROJECTIONS_CONTRACT, SKILLS_CONTRACT, SKILLS_PROVIDER_CONTRACT,
    SYSTEM_PROMPT_CONTRACT, TERMINALS_CONTRACT, TOOLS_CONTRACT, TOOLS_LOOKUP_CONTRACT,
    TOOLS_RESULT_CONTRACT, TOOLS_ROOT_CONTRACT, USER_QUESTIONS_CONTRACT, WEB_CONTRACT,
    WORKING_DIRECTORY_CONTRACT,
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
                | ("dsh.skills.provider", "registerProvider")
                | ("dsh.agent.preStep", "subscribe")
                | ("dsh.fs.events", "subscribeObserved")
                | ("dsh.fs.stream", "streamText" | "next" | "close")
                | ("dsh.attachments", "imageLimits")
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

    async fn list_dir(&self, target: Value, signal: Option<Value>) -> Result<Value> {
        self.call(&FS_CONTRACT, "listDir", json!([target, signal]))
            .await
            .map_err(Into::into)
    }

    async fn lstat(&self, path: String, options: Value, signal: Option<Value>) -> Result<Value> {
        self.call(&FS_CONTRACT, "lstat", json!([path, options, signal]))
            .await
            .map_err(Into::into)
    }
}

impl DshFsMutations for Standin {
    async fn write_text(
        &self,
        target: Value,
        content: String,
        expected: Option<Value>,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value> {
        self.call(
            &FS_MUTATIONS_CONTRACT,
            "writeText",
            json!([target, content, expected, signal, sandbox_policy]),
        )
        .await
        .map_err(Into::into)
    }

    async fn edit_text(
        &self,
        target: Value,
        edit: Value,
        expected: Option<Value>,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value> {
        self.call(
            &FS_MUTATIONS_CONTRACT,
            "editText",
            json!([target, edit, expected, signal, sandbox_policy]),
        )
        .await
        .map_err(Into::into)
    }

    async fn patch_text(
        &self,
        target: Value,
        hunks: Value,
        expected: Option<Value>,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value> {
        self.call(
            &FS_MUTATIONS_CONTRACT,
            "patchText",
            json!([target, hunks, expected, signal, sandbox_policy]),
        )
        .await
        .map_err(Into::into)
    }

    async fn delete_file(
        &self,
        target: Value,
        expected: Option<Value>,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value> {
        self.call(
            &FS_MUTATIONS_CONTRACT,
            "deleteFile",
            json!([target, expected, signal, sandbox_policy]),
        )
        .await
        .map_err(Into::into)
    }

    async fn move_file(
        &self,
        source: Value,
        destination: Value,
        options: Value,
        signal: Option<Value>,
        sandbox_policy: Option<Value>,
    ) -> Result<Value> {
        self.call(
            &FS_MUTATIONS_CONTRACT,
            "moveFile",
            json!([source, destination, options, signal, sandbox_policy]),
        )
        .await
        .map_err(Into::into)
    }
}

impl DshFsEvents for Standin {
    async fn observed(
        &self,
        target: Value,
        observation: Value,
        actor: Option<Value>,
    ) -> Result<Value> {
        self.call(
            &FS_EVENTS_CONTRACT,
            "observed",
            json!([target, observation, actor]),
        )
        .await
        .map_err(Into::into)
    }

    async fn subscribe_observed(&self, listener: Value) -> Result<Value> {
        self.call(&FS_EVENTS_CONTRACT, "subscribeObserved", json!([listener]))
            .await
            .map_err(Into::into)
    }

    async fn write_intent(
        &self,
        target: Value,
        actor: Option<Value>,
        next: Value,
    ) -> Result<Value> {
        self.call(
            &FS_EVENTS_CONTRACT,
            "writeIntent",
            json!([target, actor, next]),
        )
        .await
        .map_err(Into::into)
    }

    async fn edit_intent(&self, target: Value, actor: Option<Value>, next: Value) -> Result<Value> {
        self.call(
            &FS_EVENTS_CONTRACT,
            "editIntent",
            json!([target, actor, next]),
        )
        .await
        .map_err(Into::into)
    }

    async fn delete_intent(
        &self,
        target: Value,
        actor: Option<Value>,
        next: Value,
    ) -> Result<Value> {
        self.call(
            &FS_EVENTS_CONTRACT,
            "deleteIntent",
            json!([target, actor, next]),
        )
        .await
        .map_err(Into::into)
    }
}

impl DshFsStream for Standin {
    async fn stream_text(&self, target: Value, signal: Option<Value>) -> Result<Value> {
        self.call(&FS_STREAM_CONTRACT, "streamText", json!([target, signal]))
            .await
            .map_err(Into::into)
    }

    async fn next(&self, id: String) -> Result<Value> {
        self.call(&FS_STREAM_CONTRACT, "next", json!([id]))
            .await
            .map_err(Into::into)
    }

    async fn close(&self, id: String) -> Result<Value> {
        self.call(&FS_STREAM_CONTRACT, "close", json!([id]))
            .await
            .map_err(Into::into)
    }
}

impl DshFsBytes for Standin {
    async fn read_bytes(
        &self,
        target: Value,
        signal: Option<Value>,
        max_bytes: u64,
    ) -> Result<String> {
        self.string(
            &FS_BYTES_CONTRACT,
            "readBytes",
            json!([target, signal, max_bytes]),
        )
        .await
    }
}

impl DshAttachments for Standin {
    async fn image_limits(&self) -> Result<Value> {
        self.call(&ATTACHMENTS_CONTRACT, "imageLimits", json!([]))
            .await
            .map_err(Into::into)
    }

    async fn save_image(&self, input: Value) -> Result<Value> {
        self.call(&ATTACHMENTS_CONTRACT, "saveImage", json!([input]))
            .await
            .map_err(Into::into)
    }
}

impl DshLlm for Standin {
    async fn resolve_model_info(
        &self,
        provider: String,
        model: String,
        signal: Option<Value>,
    ) -> Result<Value> {
        self.call(
            &LLM_CONTRACT,
            "resolveModelInfo",
            json!([provider, model, signal]),
        )
        .await
        .map_err(Into::into)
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

impl DshSkillsProvider for Standin {
    async fn register_provider(&self, factory: Value) -> Result<Value> {
        self.call(
            &SKILLS_PROVIDER_CONTRACT,
            "registerProvider",
            json!([factory]),
        )
        .await
        .map_err(Into::into)
    }
}

impl DshSkills for Standin {
    async fn list(&self, options: Value) -> Result<Value> {
        self.call(&SKILLS_CONTRACT, "list", json!([options]))
            .await
            .map_err(Into::into)
    }

    async fn get(&self, name: String, options: Value) -> Result<Value> {
        self.call(&SKILLS_CONTRACT, "get", json!([name, options]))
            .await
            .map_err(Into::into)
    }

    async fn snapshot(&self, options: Value) -> Result<Value> {
        self.call(&SKILLS_CONTRACT, "snapshot", json!([options]))
            .await
            .map_err(Into::into)
    }
}

impl DshToolsResult for Standin {
    async fn subscribe(&self, listener: Value) -> Result<Value> {
        self.call(&TOOLS_RESULT_CONTRACT, "subscribe", json!([listener]))
            .await
            .map_err(Into::into)
    }
}

impl DshAgents for Standin {
    async fn turn_boundary_of(&self, session: Value) -> Result<Value> {
        self.call(&AGENTS_CONTRACT, "turnBoundaryOf", json!([session]))
            .await
            .map_err(Into::into)
    }
}

impl DshUserQuestions for Standin {
    async fn ask(&self, request: Value) -> Result<Value> {
        self.call(&USER_QUESTIONS_CONTRACT, "ask", json!([request]))
            .await
            .map_err(Into::into)
    }

    async fn ask_timed(&self, request: Value, call_id: Value, timeout_ms: Value) -> Result<Value> {
        self.call(
            &USER_QUESTIONS_CONTRACT,
            "askTimed",
            json!([request, call_id, timeout_ms]),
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

    async fn host(&self, session: Value) -> Result<Value> {
        self.call(&WORKING_DIRECTORY_CONTRACT, "host", json!([session]))
            .await
            .map_err(Into::into)
    }
}
