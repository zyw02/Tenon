//! Read the latest measurements on each call. Return count, slow-call count and P95.
use plugin_abi::{Context, Plugin, Reply, Request, Result};
use std::fs;

struct Log(String);

impl Plugin for Log {
    fn start(_: &mut Context<'_>, config: String) -> Result<Self> {
        Ok(Self(config))
    }

    async fn call(&mut self, request: Request) -> Result<Reply> {
        let limit = request.text.parse::<u32>().map_err(|e| e.to_string())?;
        let input = fs::read(&self.0).map_err(|e| e.to_string())?;
        let mut values: Vec<u32> = serde_json::from_slice(&input).map_err(|e| e.to_string())?;
        let n = values.len();
        if n == 0 {
            return Err("empty log".into());
        }
        values.sort_unstable();
        let slow = n - values.partition_point(|&v| v <= limit);
        let p95 = values[(95 * n).div_ceil(100) - 1];
        Ok(Reply {
            call_id: request.call_id,
            text: format!("{n},{slow},{p95}"),
        })
    }
}
plugin_abi::export!(Log);
