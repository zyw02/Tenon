//! Fixture-only native implementations for the public execution paths under comparison.
use plugin_abi::{Context, Plugin, Reply, Request, Result};
use serde_json::{Value, json};
use std::time::Instant;

#[cfg(do_read)]
#[path = "read.rs"]
mod operation;
#[cfg(do_grep)]
#[path = "grep.rs"]
mod operation;
#[cfg(do_skill)]
#[path = "skill.rs"]
mod operation;

fn message(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Plugin for operation::Tool {
    fn start(_: &mut Context<'_>, raw: String) -> Result<Self> {
        Self::open(serde_json::from_str(&raw).map_err(message)?)
    }

    async fn call(&mut self, request: Request) -> Result<Reply> {
        let input: Value = serde_json::from_str(&request.text).map_err(message)?;
        self.check(&input)?;
        let begin = Instant::now();
        let result = self.execute(&input)?;
        let ns = begin.elapsed().as_nanos() as u64;
        Ok(Reply {
            call_id: request.call_id,
            text: json!([ns, result]).to_string(),
        })
    }
}
plugin_abi::export!(operation::Tool);
