//! A trusted, dynamically loaded tool. The same plugin also guards tool calls.
//! Build with AIOS_TOOL_VERSION=v2 to publish a different implementation.
use plugin_native_abi::{Cancellation, Plugin, Tasks};
use serde_json::{Value, json};

struct Counter(u64);

impl Plugin for Counter {
    const ID: &'static str = "counter";

    fn start(_config: &[u8], _tasks: &mut Tasks) -> Result<Self, String> {
        Ok(Self(0))
    }

    fn call(
        &mut self,
        method: &str,
        input: &[u8],
        cancel: Cancellation<'_>,
    ) -> Result<Vec<u8>, String> {
        let value: Value = serde_json::from_slice(input).map_err(|e| e.to_string())?;
        let reply = match method {
            "describe" => json!(["tool", "guard_tool"]),
            "tool.list" => json!([{
                "name":"echo", "description":"Return the plugin version and call count",
                "input_schema":{"type":"object","properties":{"text":{"type":"string"}}},
                "cooperative_cancel":true
            }]),
            "hook.guard_tool" if value["call"]["arguments"]["text"] == "blocked" => {
                json!({"failed":true,"data":"blocked by counter"})
            }
            "hook.guard_tool" => Value::Null,
            "tool.execute" if value["name"] == "echo" => {
                if cancel.cancelled() {
                    return Err("cancelled".into());
                }
                self.0 += 1;
                let version = option_env!("AIOS_TOOL_VERSION").unwrap_or("local");
                json!({"failed":false,"data":{"version":version,"calls":self.0}})
            }
            _ => return Err("unsupported".into()),
        };
        serde_json::to_vec(&reply).map_err(|e| e.to_string())
    }
}
plugin_native_abi::export!(Counter);
