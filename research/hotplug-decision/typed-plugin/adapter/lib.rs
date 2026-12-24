//! Research adapter. One synchronous text tool with a guard and a post-hook.
use plugin_native_abi::Plugin;
pub use plugin_native_abi::{Cancellation, Tasks, export};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub trait TextTool: Sized + 'static {
    type Config: DeserializeOwned;
    type Denial: Serialize;
    type Output: Serialize + DeserializeOwned;
    const ID: &'static str;
    const NAME: &'static str;
    const DESCRIPTION: &'static str;
    fn start(config: Self::Config, tasks: &mut Tasks) -> Result<Self>;
    fn guard(&self, text: &str) -> Result<Option<Self::Denial>>;
    fn execute(&mut self, text: &str, cancel: Cancellation<'_>) -> Result<Self::Output>;
    fn after(&self, output: &mut Self::Output) -> Result<()>;
}

pub struct Adapter<T>(T);

impl<T: TextTool> Plugin for Adapter<T> {
    const ID: &'static str = T::ID;
    fn start(config: &[u8], tasks: &mut Tasks) -> std::result::Result<Self, String> {
        let config = serde_json::from_slice(config).map_err(|e| e.to_string())?;
        T::start(config, tasks).map(Self).map_err(|e| e.to_string())
    }
    fn call(
        &mut self,
        method: &str,
        input: &[u8],
        cancel: Cancellation<'_>,
    ) -> std::result::Result<Vec<u8>, String> {
        self.invoke(method, input, cancel)
            .map_err(|e| e.to_string())
    }
}

fn argument(call: &Value) -> Result<&str> {
    call["arguments"]["text"]
        .as_str()
        .ok_or_else(|| "missing text".into())
}

impl<T: TextTool> Adapter<T> {
    fn invoke(&mut self, method: &str, input: &[u8], cancel: Cancellation<'_>) -> Result<Vec<u8>> {
        let mut body: Value = serde_json::from_slice(input)?;
        let reply = match method {
            "describe" => json!(["tool", "guard_tool", "after_tool"]),
            "tool.list" => json!([{"name":T::NAME,"description":T::DESCRIPTION,
                "input_schema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]),
            "hook.guard_tool" | "hook.after_tool" if body["call"]["name"] != T::NAME => Value::Null,
            "hook.guard_tool" => match self.0.guard(argument(&body["call"])?)? {
                Some(reason) => json!({"failed":true,"data":serde_json::to_value(reason)?}),
                None => Value::Null,
            },
            "tool.execute" if body["name"] == T::NAME => {
                let out = self.0.execute(argument(&body)?, cancel)?;
                json!({"failed":false,"data":serde_json::to_value(out)?})
            }
            "hook.after_tool" if body["outcome"]["failed"] == true => Value::Null,
            "hook.after_tool" => {
                let mut out: T::Output = serde_json::from_value(body["outcome"]["data"].take())?;
                self.0.after(&mut out)?;
                json!({"failed":false,"data":serde_json::to_value(out)?})
            }
            _ => return Err("unsupported".into()),
        };
        Ok(serde_json::to_vec(&reply)?)
    }
}
