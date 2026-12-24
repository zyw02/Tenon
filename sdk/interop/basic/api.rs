use plugin_sdk::prelude::*;

#[service(key = "example.echo", version = "1.0", accessor = "echo", wire)]
pub trait Echo {
    async fn send(&self, text: String) -> Result<String>;
}
