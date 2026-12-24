use plugin_sdk::prelude::*;

#[service(key = "slots", version = "1.0", wire)]
pub trait Slots {
    async fn run(&self, ctx: &Ctx<'_, Call>, task: u64) -> Result<String>;
}

#[service(key = "slots/status", accessor = "status", version = "1.0", wire)]
pub trait Status {
    async fn instance(&self) -> Result<String>;
}

#[service(key = "slot-gate", accessor = "gate", version = "1.0", wire)]
pub trait Gate {
    async fn listeners(&self, ctx: &Ctx<'_, Call>) -> Result<usize>;
    async fn wait(&self, task: u64) -> Result<()>;
}

#[event(topic = "slot-pulse", version = "1.0", dispatch = "emit", payload = u64)]
pub struct Pulse;
