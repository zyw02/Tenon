//! OpenAI-compatible Chat Completions transports for the native Agent.
#[cfg(feature = "async-http")]
mod cooperative;
use std::io::ErrorKind;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use ureq::http::Uri;

use crate::{
    Cancelled, CompleteText, CompletionReason, CompletionUsage, ContextModelRoute, ContextOverflow,
    ContextOverflowSource, Inference, InferenceResult, Message, ModelCall, ModelCallEvent,
    ModelCallOutcome, ModelRequest, ModelRequestKind, ModelTransportGate, ModelTransportRequest,
    Result, TextCompletion, TextCompletionRequest, ToolCall,
};

struct PreparedRequest {
    body: Vec<u8>,
    kind: ModelRequestKind,
    timeout: Duration,
    overflow: Option<ContextOverflow>,
}

fn model_call_id() -> String {
    static PROCESS: OnceLock<String> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let process = PROCESS.get_or_init(|| {
        let start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        format!("{}-{}", std::process::id(), start.as_nanos())
    });
    format!("aios-{process}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn transport_failure_kind(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    match error.downcast_ref::<ureq::Error>() {
        Some(ureq::Error::Timeout(_)) => Some("timeout"),
        Some(ureq::Error::Io(error)) => match error.kind() {
            ErrorKind::ConnectionAborted => Some("aborted"),
            ErrorKind::ConnectionReset => Some("connection_reset"),
            ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof => Some("connection_closed"),
            ErrorKind::TimedOut => Some("timeout"),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Clone)]
pub struct ChatModel {
    client: ureq::Agent,
    #[cfg(feature = "async-http")]
    async_client: std::sync::Arc<OnceLock<cooperative::HttpClient>>,
    endpoint: Uri,
    model: String,
    binding: Option<String>,
    authorization: Option<String>,
    completion_provider: Option<String>,
    sends_reasoning_effort: bool,
    prompt_token_budget: Option<u64>,
}

impl ChatModel {
    pub fn new(endpoint: &str, model: String, token: Option<String>) -> Result<Self> {
        let endpoint: Uri = endpoint.parse()?;
        let host = endpoint.host().ok_or("model endpoint requires a host")?;
        let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        if endpoint.scheme_str() != Some("https")
            && !(endpoint.scheme_str() == Some("http") && loopback)
        {
            return Err("model endpoint requires HTTPS, or HTTP on loopback".into());
        }
        if endpoint
            .authority()
            .is_some_and(|authority| authority.as_str().contains('@'))
        {
            return Err("model endpoint must not carry credentials".into());
        }
        if model.trim().is_empty() {
            return Err("model name is required".into());
        }
        let client = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .max_redirects(0)
            .proxy(None)
            .build()
            .into();
        Ok(Self {
            client,
            #[cfg(feature = "async-http")]
            async_client: Default::default(),
            endpoint,
            model,
            binding: None,
            authorization: token.map(|token| format!("Bearer {token}")),
            completion_provider: None,
            sends_reasoning_effort: false,
            prompt_token_budget: None,
        })
    }

    pub fn with_binding(mut self, binding: &str) -> Self {
        self.binding = Some(binding.to_owned());
        self
    }

    pub fn with_text_completion(
        mut self,
        provider: String,
        reasoning_effort: bool,
    ) -> Result<Self> {
        if provider.is_empty()
            || !provider
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            || self.model.contains('@')
        {
            return Err("invalid text completion provider or model identifier".into());
        }
        self.completion_provider = Some(provider);
        self.sends_reasoning_effort = reasoning_effort;
        Ok(self)
    }

    pub fn with_prompt_token_budget(mut self, budget: u64) -> Result<Self> {
        if budget == 0 {
            return Err("model input token budget must be positive".into());
        }
        self.prompt_token_budget = Some(budget);
        Ok(self)
    }

    fn send<T: DeserializeOwned>(
        &self,
        body: &[u8],
        timeout: Duration,
        overflow: Option<ContextOverflow>,
    ) -> Result<T> {
        let mut request = self
            .client
            .post(self.endpoint.clone())
            .config()
            .timeout_global(Some(timeout))
            .http_status_as_error(overflow.is_none())
            .build();
        if let Some(auth) = &self.authorization {
            request = request.header("Authorization", auth);
        }
        let mut response = request
            .header("Content-Type", "application/json; charset=utf-8")
            .send(body)?;
        let status = response.status();
        if !status.is_success() {
            if let Some(overflow) = overflow
                && matches!(status.as_u16(), 400 | 413)
                && let Ok(error) = response
                    .body_mut()
                    .with_config()
                    .limit(64 * 1024)
                    .read_json::<Value>()
                && matches!(
                    error["error"]["code"].as_str(),
                    Some("context_length_exceeded" | "context_window_exceeded")
                )
            {
                return Err(ContextOverflow {
                    source: ContextOverflowSource::Provider,
                    ..overflow
                }
                .into());
            }
            return Err(format!("model endpoint returned HTTP {status}").into());
        }
        Ok(response
            .body_mut()
            .with_config()
            .limit(2 * 1024 * 1024)
            .read_json()?)
    }

    fn execute<P: DeserializeOwned, T>(
        &self,
        request: PreparedRequest,
        gate: Option<&ModelTransportGate<'_>>,
        cancelled: &Cancelled<'_>,
        decode: impl FnOnce(P) -> Result<T>,
    ) -> Result<T> {
        let compaction = matches!(request.kind, ModelRequestKind::Compaction);
        let cancel_error = if compaction {
            "text completion cancelled"
        } else {
            "model request cancelled"
        };
        if cancelled() {
            return Err(cancel_error.into());
        }
        let observe = gate.filter(|gate| gate.watches_calls());
        let call = observe.map(|_| {
            (
                model_call_id(),
                self.context_model_route().expect("HTTP model has a route"),
            )
        });
        let call = call.as_ref().map(|(id, route)| ModelCall {
            id,
            route,
            kind: request.kind,
            api: "openai-completions",
            transport: "http",
            token_budget: self.prompt_token_budget,
        });
        if let (Some(gate), Some(call)) = (observe, call.as_ref()) {
            gate.observe(&ModelCallEvent::Started { call });
        }
        let started = Instant::now();
        let response = self.send::<P>(&request.body, request.timeout, request.overflow);
        let aborted = cancelled();
        let result = if aborted && (compaction || response.is_ok()) {
            Err(cancel_error.into())
        } else {
            response.and_then(decode)
        };
        if let (Some(gate), Some(call)) = (observe, call.as_ref()) {
            let outcome = match &result {
                Ok(_) => ModelCallOutcome::Completed,
                Err(error) => ModelCallOutcome::Error {
                    error_category: "Error",
                    failure_kind: if aborted {
                        Some("aborted")
                    } else {
                        transport_failure_kind(error.as_ref())
                    },
                },
            };
            gate.observe(&ModelCallEvent::Ended {
                call,
                duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                request_payload_bytes: request.body.len(),
                outcome,
            });
        }
        result
    }
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct TextProviderResponse {
    #[serde(flatten)]
    completion: Completion,
    model: Option<String>,
    usage: Option<ProviderUsage>,
}

#[derive(Deserialize)]
struct ProviderUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    total_tokens: Option<u64>,
    prompt_tokens_details: Option<PromptTokens>,
}

#[derive(Deserialize)]
struct PromptTokens {
    cached_tokens: Option<u64>,
}

impl Completion {
    fn one_choice(self) -> Result<Choice> {
        let [choice]: [Choice; 1] = self
            .choices
            .try_into()
            .map_err(|_| "model response must contain exactly one choice")?;
        Ok(choice)
    }
}

#[derive(Deserialize)]
struct Choice {
    finish_reason: String,
    message: Reply,
}

#[derive(Deserialize)]
struct Reply {
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<FunctionCall>,
}

#[derive(Deserialize)]
struct FunctionCall {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    function: Function,
}

#[derive(Deserialize)]
struct Function {
    name: String,
    arguments: String,
}

impl Inference for ChatModel {
    #[cfg(feature = "async-http")]
    fn async_inference(&self) -> Option<&dyn crate::AsyncInference> {
        Some(self)
    }

    fn prompt_token_budget(&self) -> Option<u64> {
        self.prompt_token_budget
    }

    fn context_model_route(&self) -> Option<ContextModelRoute> {
        Some(ContextModelRoute {
            provider: self
                .completion_provider
                .as_deref()
                .unwrap_or("aios-http")
                .to_owned(),
            model: self.model.clone(),
            binding: self.binding.clone(),
        })
    }

    fn infer(&self, request: ModelRequest, cancelled: &AtomicBool) -> Result<InferenceResult> {
        self.infer_request(request, None, Duration::from_secs(30), None, &|| {
            cancelled.load(Ordering::Acquire)
        })
    }

    fn supports_transport_gate(&self) -> bool {
        true
    }

    fn infer_with_transport_gate(
        &self,
        request: ModelRequest,
        cancelled: &AtomicBool,
        gate: &ModelTransportGate<'_>,
    ) -> Result<InferenceResult> {
        self.infer_request(request, None, Duration::from_secs(30), Some(gate), &|| {
            cancelled.load(Ordering::Acquire)
        })
    }

    fn delegated_model(&self) -> Option<(&str, &str)> {
        self.completion_provider
            .as_deref()
            .map(|provider| (provider, self.model.as_str()))
    }

    fn infer_delegated(
        &self,
        request: ModelRequest,
        system_prompt: Option<&str>,
        timeout: Duration,
        cancelled: &Cancelled<'_>,
    ) -> Result<InferenceResult> {
        self.infer_request(request, system_prompt, timeout, None, cancelled)
    }

    fn infer_delegated_with_transport_gate(
        &self,
        request: ModelRequest,
        system_prompt: Option<&str>,
        timeout: Duration,
        cancelled: &Cancelled<'_>,
        gate: &ModelTransportGate<'_>,
    ) -> Result<InferenceResult> {
        self.infer_request(request, system_prompt, timeout, Some(gate), cancelled)
    }
}

impl ChatModel {
    fn infer_request(
        &self,
        request: ModelRequest,
        system_prompt: Option<&str>,
        timeout: Duration,
        gate: Option<&ModelTransportGate<'_>>,
        cancelled: &Cancelled<'_>,
    ) -> Result<InferenceResult> {
        let prepared = self.prepare_inference(request, system_prompt, timeout, gate, cancelled)?;
        self.execute(prepared, gate, cancelled, Self::decode_inference)
    }

    fn prepare_inference(
        &self,
        request: ModelRequest,
        system_prompt: Option<&str>,
        timeout: Duration,
        gate: Option<&ModelTransportGate<'_>>,
        cancelled: &Cancelled<'_>,
    ) -> Result<PreparedRequest> {
        let started = Instant::now();
        if cancelled() {
            return Err("model request cancelled".into());
        }
        let mut messages: Vec<_> = request
            .messages
            .iter()
            .map(|message| match message {
                Message::User(content) => json!({ "role":"user", "content":content }),
                Message::Assistant(content) => json!({ "role":"assistant", "content":content }),
                Message::Steering(feedback) => json!({
                    "role":"user",
                    "content":format!("Turn continuation requested by Agent hooks (JSON records):\n{}",
                        serde_json::to_string(&feedback).expect("hook feedback is JSON")),
                }),
                Message::Calls(calls) => {
                    json!({ "role":"assistant", "tool_calls":calls.iter().map(|call| {
                json!({ "id":call.id, "type":"function", "function": {
                    "name":call.name, "arguments":call.arguments.to_string()
                } })
            }).collect::<Vec<_>>() })
                }
                Message::ToolResult { id, outcome } => json!({
                    "role":"tool", "tool_call_id":id,
                    "content": serde_json::to_string(&outcome).expect("tool outcome is JSON"),
                }),
            })
            .collect();
        if !request.context.is_empty() {
            messages.push(json!({
                "role":"user",
                "content":format!("Context supplied by Agent hooks (JSON records):\n{}",
                    serde_json::to_string(&request.context)?),
            }));
        }
        if let Some(prompt) = system_prompt {
            messages.insert(0, json!({"role":"system", "content":prompt}));
        }
        let mut body = json!({ "model":self.model, "messages":messages, "stream":false });
        if !request.tools.is_empty() {
            body["tools"] = json!(request.tools.into_iter().map(|spec| {
                json!({ "type":"function", "function": {
                    "name":spec.name, "description":spec.description, "parameters":spec.input_schema,
                } })
            }).collect::<Vec<_>>());
        }
        let body = self.transform_payload(
            body,
            ModelRequestKind::Turn,
            Some(&request.messages),
            gate,
            cancelled,
        )?;
        let body = serde_json::to_vec(&body)?;
        let overflow = self.check_payload_budget(body.len())?;
        let timeout = timeout.saturating_sub(started.elapsed());
        if timeout.is_zero() {
            return Err("model request timed out before sending".into());
        }
        Ok(PreparedRequest {
            body,
            kind: ModelRequestKind::Turn,
            timeout,
            overflow,
        })
    }

    fn decode_inference(completion: Completion) -> Result<InferenceResult> {
        let choice = completion.one_choice()?;
        match choice.finish_reason.as_str() {
            "stop" if choice.message.tool_calls.is_empty() => Ok(InferenceResult::Answer(
                choice.message.content.ok_or("missing model text")?,
            )),
            "tool_calls"
                if choice.message.content.as_deref().unwrap_or("").is_empty()
                    && !choice.message.tool_calls.is_empty() =>
            {
                let calls = choice
                    .message
                    .tool_calls
                    .into_iter()
                    .map(|call| -> Result<_> {
                        let arguments: Value = serde_json::from_str(&call.function.arguments)?;
                        if call.kind != "function" || !arguments.is_object() {
                            return Err("model emitted an unsupported tool call".into());
                        }
                        Ok(ToolCall {
                            id: call.id,
                            name: call.function.name,
                            arguments,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(InferenceResult::Calls(calls))
            }
            _ => Err(format!(
                "unsupported model response with finish reason {}",
                choice.finish_reason
            )
            .into()),
        }
    }

    fn transform_payload(
        &self,
        body: Value,
        kind: ModelRequestKind,
        messages: Option<&[Message]>,
        gate: Option<&ModelTransportGate<'_>>,
        cancelled: &Cancelled<'_>,
    ) -> Result<Value> {
        let Some(gate) = gate.filter(|gate| gate.modifies_requests()) else {
            return Ok(body);
        };
        let route = self.context_model_route().expect("HTTP model has a route");
        let replacement = gate.transform(
            &ModelTransportRequest {
                route: &route,
                kind,
                payload: &body,
                messages,
                token_budget: self.prompt_token_budget,
            },
            cancelled,
        )?;
        if cancelled() {
            return Err("model request cancelled".into());
        }
        if let Some(replacement) = replacement {
            validate_payload_replacement(&body, &replacement)?;
            return Ok(replacement);
        }
        Ok(body)
    }

    fn check_payload_budget(&self, bytes: usize) -> Result<Option<ContextOverflow>> {
        let Some(token_budget) = self.prompt_token_budget() else {
            return Ok(None);
        };
        // Compatible endpoints can use different tokenizers.
        let estimated_tokens = (bytes as u64).div_ceil(3);
        let overflow = ContextOverflow {
            token_budget,
            estimated_tokens,
            source: ContextOverflowSource::InputBudget,
        };
        if estimated_tokens > token_budget {
            return Err(overflow.into());
        }
        Ok(Some(overflow))
    }
}

fn validate_payload_replacement(original: &Value, replacement: &Value) -> Result<()> {
    const PROTECTED: [&str; 3] = ["model", "stream", "tools"];
    const EDITABLE: [&str; 13] = [
        "messages",
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "frequency_penalty",
        "presence_penalty",
        "stop",
        "seed",
        "response_format",
        "reasoning_effort",
        "logprobs",
        "top_logprobs",
    ];
    let candidate = replacement
        .as_object()
        .ok_or("provider request hook must return a Chat Completions object")?;
    if PROTECTED
        .iter()
        .any(|&key| original.get(key) != candidate.get(key))
    {
        return Err(
            "provider request hook cannot change the model, stream mode or tool surface".into(),
        );
    }
    if candidate
        .keys()
        .any(|key| !PROTECTED.contains(&key.as_str()) && !EDITABLE.contains(&key.as_str()))
    {
        return Err("provider request hook returned an unsupported Chat Completions field".into());
    }
    if !candidate
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| !messages.is_empty())
    {
        return Err("provider request hook must preserve a nonempty message array".into());
    }
    Ok(())
}

impl CompleteText for ChatModel {
    fn complete(
        &self,
        request: TextCompletionRequest,
        timeout: Duration,
        cancelled: &Cancelled<'_>,
    ) -> Result<TextCompletion> {
        self.complete_request(request, timeout, cancelled, None)
    }

    fn complete_with_transport_gate(
        &self,
        request: TextCompletionRequest,
        timeout: Duration,
        cancelled: &Cancelled<'_>,
        gate: &ModelTransportGate<'_>,
    ) -> Result<TextCompletion> {
        self.complete_request(request, timeout, cancelled, Some(gate))
    }
}

impl ChatModel {
    fn complete_request(
        &self,
        request: TextCompletionRequest,
        timeout: Duration,
        cancelled: &Cancelled<'_>,
        gate: Option<&ModelTransportGate<'_>>,
    ) -> Result<TextCompletion> {
        let started = Instant::now();
        let provider = self
            .completion_provider
            .as_ref()
            .ok_or("text completion is not configured")?;
        let reference = format!("{provider}/{}", self.model);
        if request
            .model
            .as_deref()
            .is_some_and(|value| value != self.model && value != reference)
        {
            return Err("completion model is outside the Agent's configured binding".into());
        }
        if request.messages.is_empty()
            || request.max_tokens == Some(0)
            || request
                .temperature
                .is_some_and(|value| !(0.0..=2.0).contains(&value))
        {
            return Err("invalid text completion request".into());
        }
        let mut messages = serde_json::to_value(&request.messages)?;
        if let Some(prompt) = request.system_prompt {
            messages
                .as_array_mut()
                .expect("serialized messages")
                .insert(0, json!({"role": "system", "content": prompt}));
        }
        let mut body = json!({"model": self.model, "messages": messages, "stream": false});
        if let Some(tokens) = request.max_tokens {
            body["max_tokens"] = tokens.into();
        }
        if let Some(temperature) = request.temperature {
            body["temperature"] = temperature.into();
        }
        if let Some(format) = request.response_format {
            if !format.is_object() {
                return Err("invalid completion response format".into());
            }
            body["response_format"] = format;
        }
        if let Some(reasoning) = request.reasoning {
            if !self.sends_reasoning_effort {
                return Err("reasoning effort is unsupported by the configured transport".into());
            }
            let effort = match reasoning.as_str() {
                "off" => "none",
                "adaptive" => "medium",
                "ultra" => "max",
                "minimal" | "low" | "medium" | "high" | "xhigh" | "max" => &reasoning,
                _ => return Err("unsupported reasoning effort".into()),
            };
            body["reasoning_effort"] = effort.into();
        }
        if cancelled() || timeout.is_zero() {
            return Err("text completion cancelled or timed out".into());
        }
        let body =
            self.transform_payload(body, ModelRequestKind::Compaction, None, gate, cancelled)?;
        let body = serde_json::to_vec(&body)?;
        let overflow = if gate.is_some_and(|gate| gate.modifies_requests()) {
            self.check_payload_budget(body.len())?
        } else {
            None
        };
        let timeout = timeout.saturating_sub(started.elapsed());
        if timeout.is_zero() {
            return Err("text completion timed out before sending".into());
        }
        self.execute(
            PreparedRequest {
                body,
                kind: ModelRequestKind::Compaction,
                timeout,
                overflow,
            },
            gate,
            cancelled,
            |response| self.decode_text_completion(response, provider),
        )
    }

    fn decode_text_completion(
        &self,
        response: TextProviderResponse,
        provider: &str,
    ) -> Result<TextCompletion> {
        let TextProviderResponse {
            completion,
            model: response_model,
            usage,
        } = response;
        let usage = usage.map_or_else(CompletionUsage::default, |usage| CompletionUsage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cache_read_tokens: usage
                .prompt_tokens_details
                .and_then(|details| details.cached_tokens),
            total_tokens: usage.total_tokens,
        });
        let choice = completion.one_choice()?;
        if !choice.message.tool_calls.is_empty() {
            return Err("text completion returned a tool call".into());
        }
        let reason = match choice.finish_reason.as_str() {
            "stop" => CompletionReason::Stop,
            "length" => CompletionReason::Length,
            _ => {
                return Err(format!(
                    "unsupported text completion finish reason {}",
                    choice.finish_reason
                )
                .into());
            }
        };
        Ok(TextCompletion {
            text: choice.message.content.ok_or("missing model text")?,
            provider: provider.to_owned(),
            model: self.model.clone(),
            response_model,
            reason,
            usage,
        })
    }
}
