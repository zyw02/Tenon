use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Cancelled, ContextModelRoute, ModelTransportGate, Result, slot};

slot!(ModelCompletion, "model.complete", dyn CompleteText);
slot!(ModelHistory, "model.history", dyn CompletePrevious);
pub const MODEL_HISTORY_COMPONENT: &str = "agent-model-history";

/// One provider request with no tools, separate from the Agent's inference loop.
pub trait CompleteText: Send + Sync {
    fn complete(
        &self,
        request: TextCompletionRequest,
        timeout: Duration,
        cancelled: &Cancelled<'_>,
    ) -> Result<TextCompletion>;

    fn complete_with_transport_gate(
        &self,
        _request: TextCompletionRequest,
        _timeout: Duration,
        _cancelled: &Cancelled<'_>,
        _gate: &ModelTransportGate<'_>,
    ) -> Result<TextCompletion> {
        Err("provider request hooks are unsupported by the selected completion model".into())
    }
}

/// Resolves an exact route from the session's accepted history.
pub trait CompletePrevious: Send + Sync {
    fn complete_previous(
        &self,
        route: &ContextModelRoute,
        request: TextCompletionRequest,
        timeout: Duration,
        cancelled: &Cancelled<'_>,
        gate: Option<&ModelTransportGate<'_>>,
    ) -> Result<TextCompletion>;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextCompletionRequest {
    pub model: Option<String>,
    pub messages: Vec<CompletionMessage>,
    pub system_prompt: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub reasoning: Option<String>,
    pub response_format: Option<Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionRole {
    System,
    User,
    Assistant,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionMessage {
    pub role: CompletionRole,
    pub content: String,
}

#[derive(Serialize)]
pub struct TextCompletion {
    pub text: String,
    pub provider: String,
    pub model: String,
    pub response_model: Option<String>,
    pub reason: CompletionReason,
    pub usage: CompletionUsage,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionReason {
    Stop,
    Length,
}

#[derive(Default, Serialize)]
pub struct CompletionUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}
