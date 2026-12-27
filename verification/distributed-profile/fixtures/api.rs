use plugin_sdk::{
    affinity::{Binding, BindingState},
    prelude::*,
    routing::{InstanceId, Snapshot},
    serde::{Deserialize, Serialize},
};

#[service(key = "fixture.document", accessor = "document", version = "1.0", wire)]
pub trait Document {
    #[method(affinity)]
    async fn edit(&self, ctx: &Ctx<'_, Call>, create: bool) -> Result<(String, Binding, String)>;
    // Fixture instrumentation: count executions at the target even when
    // the caller did not receive the result.
    async fn edits(&self, ctx: &Ctx<'_, Call>) -> Result<u64>;
    async fn location(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

#[derive(Serialize, Deserialize)]
#[serde(crate = "plugin_sdk::serde")]
pub enum Probe {
    Claim(InstanceId),
    Lookup,
    Prepare(Binding),
    Commit(Binding, InstanceId),
    Direct(InstanceId),
    Replay(Binding),
    Deadline(InstanceId),
    Watch(Snapshot),
}

#[derive(Serialize, Deserialize)]
#[serde(crate = "plugin_sdk::serde")]
pub enum Op {
    Probe(Probe),
    Mimic,
    View,
    UndeclaredPool,
    Forge,
    Scope,
    Watch(Snapshot),
    Claim(InstanceId),
    State,
    Prepare(Binding),
    Checkpoint(Binding),
    Commit(Binding, InstanceId),
    RecoveryCheckpoint(Binding, Vec<InstanceId>),
    Recover(Binding, InstanceId, String),
    Delayed(Binding),
    TimedEdit(u64),
    CallFacts(InstanceId, u64),
    TimedPrepare(Binding, u64),
    Lookup,
    Edits(InstanceId),
    Edit(bool),
    Direct(InstanceId),
    Location(InstanceId),
    Replay(Binding),
    Release(Binding),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(crate = "plugin_sdk::serde")]
pub enum Reply {
    Failure(String, String),
    View(Snapshot),
    Binding(Binding),
    State(BindingState),
    Prepared,
    Evidence(String),
    CallFacts {
        execution: String,
        termination: String,
    },
    Owner(Option<Binding>),
    Visible(Vec<String>),
    Count(u64),
    Edit(String, Binding, String),
    Location(String),
    Released(bool),
}

#[service(
    key = "fixture.controller",
    accessor = "controller",
    version = "1.0",
    wire
)]
pub trait Controller {
    async fn dispatch(&self, ctx: &Ctx<'_, Call>, key: String, op: Op) -> Result<Reply>;
}
