//! Shared service and event contracts for the catalog and report plugins.
use plugin_sdk::prelude::*;

#[service(key = "catalog", version = "1.0", wire, rename_all = "camelCase")]
pub trait Catalog {
    async fn get_label(&self, id: u64) -> Result<String>;
    async fn get_source(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

#[service(key = "report", version = "1.0", wire)]
pub trait Report {
    async fn render(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String>;
    async fn title(&self) -> Result<String>;
}

// These contracts belong to the sample product. The kernel never interprets
// an approval decision or an application-specific request ID.
#[service(key = "flow", version = "1.0", wire)]
pub trait Flow {
    async fn run(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String>;
    async fn stats(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

#[event(topic = "flow/requested", version = "1.0", dispatch = "emit", payload = u64, wire)]
pub struct Requested;

// Both compilation modes use this same type. The plugin crates need no
// independent serde build or private copy of this struct.
#[derive(plugin_sdk::serde::Serialize, plugin_sdk::serde::Deserialize)]
#[serde(crate = "plugin_sdk::serde")]
pub struct ReviewRequest {
    pub id: u64,
    pub action: String,
}

#[event(topic = "flow/review", version = "1.0", dispatch = "parallel", payload = ReviewRequest, wire)]
pub struct Review;

#[event(topic = "flow/deny", version = "1.0", dispatch = "bail", payload = u64, result = String, wire)]
pub struct Deny;

#[event(topic = "flow/approve", version = "1.0", dispatch = "serial", payload = u64, result = bool, wire)]
pub struct Approve;

#[event(topic = "flow/label", version = "1.0", dispatch = "waterfall", payload = u64, result = String, wire)]
pub struct Label;

#[event(topic = "flow/execute", version = "1.0", dispatch = "waterfall", asynchronous = true, payload = u64, result = String, wire)]
pub struct Execute;

#[event(topic = "flow/counts", version = "1.0", dispatch = "serial", payload = (), result = String, wire)]
pub struct Counts;
