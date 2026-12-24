//! Each test cdylib owns four stateless functions.
mod catalog;
use plugin_native_abi::{Cancellation, Plugin, Tasks};
use catalog::{tool_name, tools};
use serde_json::{Value, json};

struct Functions;
impl Plugin for Functions {
    const ID: &'static str = env!("TEST_PLUGIN_ID");
    fn start(_: &[u8], _: &mut Tasks) -> Result<Self, String> {
        Ok(Self)
    }
    fn call(&mut self, method: &str, input: &[u8], _: Cancellation<'_>) -> Result<Vec<u8>, String> {
        let first = env!("TEST_FIRST").parse::<usize>().unwrap();
        let result = match method {
            "describe" => json!(["tool"]),
            "tool.list" => json!(tools(first)),
            "tool.execute" => {
                let call: Value = serde_json::from_slice(input).map_err(|e| e.to_string())?;
                let text = call["arguments"]["text"].as_str().ok_or("text")?;
                let slot = (0..4)
                    .find(|i| call["name"] == tool_name(first + i))
                    .ok_or("tool")?;
                let output = match slot {
                    0 => text.to_uppercase(),
                    1 => text.chars().rev().collect(),
                    2 => text.chars().count().to_string(),
                    _ => text.to_lowercase(),
                };
                json!({"failed":false,"data":{"plugin":Self::ID,"version":env!("AIOS_TOOL_VERSION"),"tool":call["name"],"output":output}})
            }
            _ => return Err("unsupported".into()),
        };
        serde_json::to_vec(&result).map_err(|e| e.to_string())
    }
}
plugin_native_abi::export!(Functions);
