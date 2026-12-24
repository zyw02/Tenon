use plugin_sdk::prelude::*;

#[service(key = "memory", version = "1.0", accessor = "memory")]
pub trait Memory {
    async fn search(&self, query: String) -> Result<String>;
}
