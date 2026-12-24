//! Bounded, single-block streaming subset. A real provider can replace
//! Replay and emit the same chunks. Model state is private to a single call.
use crate::{contracts::*, reentrant};
use plugin_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    code: String,
}

/// Do not dispatch a tool from a partial, reordered, or unbounded argument stream.
pub(crate) async fn assemble(mut rx: mpsc::Receiver<Chunk>) -> Result<Action> {
    let tool = match rx.recv().await {
        Some(Chunk::StartTool { id, name }) if !name.is_empty() && name.len() <= 64 => {
            Some((id, name))
        }
        Some(Chunk::StartText) => None,
        _ => return Err("expected a model block".into()),
    };
    let mut block = String::new();
    loop {
        match rx.recv().await {
            Some(Chunk::Delta(part)) if part.len() <= 65536 - block.len() => block.push_str(&part),
            Some(Chunk::End) => break,
            _ => return Err("invalid or oversized model block".into()),
        }
    }
    if !matches!(rx.recv().await, Some(Chunk::Finish)) || rx.recv().await.is_some() {
        return Err("incomplete or trailing model stream".into());
    }
    match tool {
        Some((id, name)) => {
            let Arguments { code } = serde_json::from_str(&block)?;
            Ok(Action::Invoke(ToolCall { id, name, code }))
        }
        None => Ok(Action::Finish(serde_json::from_str(&block)?)),
    }
}

pub fn manifest() -> Manifest {
    reentrant("replay-model").provide::<LlmService>(0)
}

/// Deterministic model replay. No inventory, price list, answer key or network.
pub struct Replay(pub Duration);
impl Llm for Replay {
    async fn stream(
        &self,
        order: Order,
        last: Option<Observation>,
        sink: mpsc::Sender<Chunk>,
    ) -> Result<()> {
        if !self.0.is_zero() {
            tokio::time::sleep(self.0).await;
        }
        let (start, block) = match last {
            None => (
                Chunk::StartTool {
                    id: order.ticket,
                    name: "run_code".into(),
                },
                serde_json::to_string(&Arguments {
                    code: order.code()?,
                })?,
            ),
            Some(o) if o.id == order.ticket => (Chunk::StartText, o.text),
            Some(_) => return Err("mismatched tool result".into()),
        };
        let mid = block.floor_char_boundary(block.len() / 2);
        for chunk in [
            start,
            Chunk::Delta(block[..mid].into()),
            Chunk::Delta(block[mid..].into()),
            Chunk::End,
            Chunk::Finish,
        ] {
            sink.send(chunk).await.map_err(|_| "model stream closed")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn invalid_model_streams_never_reach_a_tool() {
        for chunks in [
            vec![],
            vec![
                Chunk::StartTool {
                    id: 1,
                    name: "run_code".into(),
                },
                Chunk::Delta(r#"{"code":"test"}"#.into()),
                Chunk::End,
            ],
            vec![
                Chunk::StartText,
                Chunk::Delta("0".repeat(65537)),
                Chunk::End,
                Chunk::Finish,
            ],
            vec![
                Chunk::StartTool {
                    id: 1,
                    name: "run_code".into(),
                },
                Chunk::Delta(r#"{"code":"test"}"#.into()),
                Chunk::End,
                Chunk::Finish,
                Chunk::End,
            ],
            vec![
                Chunk::StartTool {
                    id: 1,
                    name: "run_code".into(),
                },
                Chunk::Delta(r#"{"bad":1}"#.into()),
                Chunk::End,
                Chunk::Finish,
            ],
        ] {
            let (tx, rx) = mpsc::channel(8);
            for chunk in chunks {
                tx.try_send(chunk).unwrap();
            }
            drop(tx);
            assert!(assemble(rx).await.is_err());
        }
    }
}
