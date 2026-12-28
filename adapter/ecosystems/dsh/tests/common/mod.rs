//! Minimal newline-delimited JSON-RPC client for the official DSH SDK stdio server.

use std::{error::Error, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    time::timeout,
};

pub type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

pub struct SdkClient {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    notifications: Vec<Value>,
}

impl SdkClient {
    pub fn new(stdin: ChildStdin, stdout: ChildStdout) -> Self {
        Self {
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            notifications: Vec::new(),
        }
    }

    pub async fn initialize(&mut self, cwd: &std::path::Path) -> TestResult<Value> {
        self.request(
            "initialize",
            json!({
                "cwd": cwd,
                "provider": "mock",
                "model": "scripted-read",
                "approvalRequests": false,
            }),
        )
        .await
    }

    pub async fn initialize_deepseek(
        &mut self,
        cwd: &std::path::Path,
        model: &str,
        max_tokens: u64,
    ) -> TestResult<Value> {
        self.request(
            "initialize",
            json!({
                "cwd": cwd,
                "provider": "deepseek-official",
                "model": model,
                "reasoningEffort": "off",
                "maxTokens": max_tokens,
                "approvalRequests": false,
            }),
        )
        .await
    }

    /// Prompt and wait for the official server's idle boundary. The returned
    /// notifications include the complete model/tool turn recorded by the SDK.
    pub async fn run_turn(&mut self, session_id: &str, text: &str) -> TestResult<Vec<Value>> {
        self.notifications.clear();
        let receipt = self
            .request(
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "contentBlocks": [{ "type": "text", "text": text }],
                }),
            )
            .await?;
        assert_eq!(receipt["kind"], Value::Null);
        assert!(receipt["messageId"].is_string());
        self.request("session/wait", json!({ "sessionId": session_id }))
            .await?;
        Ok(std::mem::take(&mut self.notifications))
    }

    pub async fn request(&mut self, method: &str, params: Value) -> TestResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await?;
        self.stdin.flush().await?;

        timeout(Duration::from_secs(45), async {
            loop {
                let mut line = String::new();
                let read = self.stdout.read_line(&mut line).await?;
                if read == 0 {
                    return Err(format!("SDK stdout closed while waiting for {method}").into());
                }
                if line.trim().is_empty() {
                    continue;
                }
                let value: Value = serde_json::from_str(&line)?;
                if value.get("id").and_then(Value::as_u64) == Some(id)
                    && value.get("method").is_none()
                {
                    if let Some(error) = value.get("error") {
                        return Err(format!("SDK {method} failed: {error}").into());
                    }
                    return Ok(value.get("result").cloned().unwrap_or(Value::Null));
                }
                if value.get("method").is_some() {
                    if value.get("id").is_some() {
                        return Err(format!("unexpected SDK host request: {value}").into());
                    }
                    self.notifications.push(value);
                }
            }
        })
        .await
        .map_err(|_| -> Box<dyn Error + Send + Sync> { format!("SDK {method} timed out").into() })?
    }
}

pub fn tool_events<'a>(notifications: &'a [Value], kind: &str) -> Vec<&'a Value> {
    notifications
        .iter()
        .filter_map(|notification| {
            let event = &notification["params"]["event"];
            (notification["method"] == "session.event" && event["type"] == kind).then_some(event)
        })
        .collect()
}

pub fn assistant_text(notifications: &[Value]) -> String {
    let mut text = String::new();
    for notification in notifications {
        if notification["method"] != "session.event"
            || notification["params"]["event"]["type"] != "assistant/message"
        {
            continue;
        }
        if let Some(blocks) =
            notification["params"]["event"]["data"]["message"]["content"].as_array()
        {
            for block in blocks {
                if block["type"] == "text" {
                    text.push_str(block["text"].as_str().unwrap_or_default());
                }
            }
        }
    }
    text
}
