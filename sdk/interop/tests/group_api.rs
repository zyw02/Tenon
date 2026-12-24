use plugin_sdk::prelude::*;

#[service(key = "format", version = "1.0", wire)]
pub trait Format {
    async fn suffix(&self) -> Result<String>;
}
