use plugin_sdk::prelude::*;

#[service(key = "labels.lookup", version = "1.0", accessor = "labels", wire)]
pub trait LabelStore {
    async fn lookup(&self, id: u64) -> Result<String>;
}

#[event(topic = "labels/wrap", version = "1.0", dispatch = "waterfall", asynchronous = true, payload = u64, result = String, wire)]
pub struct WrapReport;
