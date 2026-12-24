use plugin_sdk::prelude::*;

#[service(key = "text", version = "1.0", wire, rename_all = "camelCase")]
pub trait Text {
    async fn read_value(&self, n: u64) -> Result<String>;
}
