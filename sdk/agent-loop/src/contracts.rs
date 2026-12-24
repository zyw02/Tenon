//! Shared business contracts. The SDK adds no Agent-specific fields to ctx.
pub use crate::session::{ActiveTurn, Session};
use plugin_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// One independent inventory request, never a global "current session".
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Order {
    pub ticket: u32,
    pub parts: u8,
    pub price: bool,
}

impl Order {
    pub const MAX_PARTS: u8 = 32;
    pub fn validate(self) -> Result<Self> {
        if self.parts > Self::MAX_PARTS || (self.parts == 0 && !self.price) {
            return Err("expected 1..=32 stock reads or a price query".into());
        }
        Ok(self)
    }

    /// Controlled fixture only. User input is data, never program text.
    pub fn code(self) -> Result<String> {
        Ok(include_str!("../program.js")
            .replace("__TASK__", &serde_json::to_string(&self.validate()?)?))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub ticket: u32,
    pub amounts: Vec<u32>,
    pub total: u64,
    pub unit_price: Option<u32>,
    pub value: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: u32,
    pub name: String,
    pub code: String,
}

#[derive(Debug)]
pub enum Action {
    Invoke(ToolCall),
    Finish(Answer),
}

#[derive(Debug)]
pub struct Observation {
    pub id: u32,
    pub text: String,
    pub attempts: usize,
    pub peak: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Turn {
    pub answer: Answer,
    pub steps: usize,
    pub attempts: usize,
    pub peak: usize,
    /// Local timing for the example's host, never a wire timestamp.
    #[serde(skip)]
    pub entered: std::time::Instant,
    pub model_us: u64,
    pub tools_us: u64,
}

#[service(key = "agents", version = "1.0")]
pub trait Agents {
    fn create(&self) -> Result<Session>;
    fn enter(&self, session: Session) -> Result<ActiveTurn>;
}

/// Follow one submitted message through to idle. This local API combines
/// the DSH agent handle's followup() and whenIdle() into one future.
#[service(key = "agentLoop", accessor = "agent_loop", version = "1.0")]
pub trait AgentLoop {
    async fn followup(&self, ctx: &Ctx<'_, Call>, session: Session, order: Order) -> Result<Turn>;
}

#[derive(Debug)]
pub enum Chunk {
    StartTool { id: u32, name: String },
    StartText,
    Delta(String),
    End,
    Finish,
}

#[service(key = "llm", version = "1.0")]
pub trait Llm {
    async fn stream(
        &self,
        order: Order,
        last: Option<Observation>,
        sink: mpsc::Sender<Chunk>,
    ) -> Result<()>;
}

#[service(key = "tools", version = "1.0")]
pub trait Tools {
    async fn execute(
        &self,
        ctx: &Ctx<'_, Call>,
        order: Order,
        call: ToolCall,
    ) -> Result<Observation>;
}

/// One resume of a single, already admitted PTC program. A single reply
/// can settle several promises. Neither endpoint holds a Ctx or service.
pub struct Exchange {
    pub calls: Vec<Binding>,
    pub reply: oneshot::Sender<Vec<Settlement>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub seq: usize,
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Serialize)]
pub struct Settlement {
    pub seq: usize,
    pub result: std::result::Result<Value, String>,
}

#[service(key = "ptcRuntime", version = "1.0", accessor = "ptc_runtime")]
pub trait PtcRuntime {
    async fn run(&self, order: Order, code: String, port: mpsc::Sender<Exchange>)
    -> Result<String>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
    pub file_path: String,
    #[serde(default = "first_line")]
    pub offset: u32,
    #[serde(default = "default_lines")]
    pub limit: u32,
}

fn first_line() -> u32 {
    1
}
fn default_lines() -> u32 {
    2000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub sku: u32,
}

#[service(key = "stock.read", accessor = "stock", version = "1.0")]
pub trait Stock {
    async fn read(&self, ctx: &Ctx<'_, Call>, input: Read) -> Result<Value>;
}

#[service(key = "stock.price", accessor = "prices", version = "1.0")]
pub trait Prices {
    async fn lookup(&self, input: Price) -> Result<Value>;
}

#[derive(Debug)]
pub struct ExecutionInfo {
    pub name: &'static str,
    pub seq: Option<usize>,
    pub timeout_ms: Option<u64>,
}

#[event(topic = "tools/execute", version = "1.0", dispatch = "waterfall",
        asynchronous = true, payload = ExecutionInfo, result = Value)]
pub struct Execute;
