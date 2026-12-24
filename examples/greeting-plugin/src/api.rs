//! Both plugins depend on this contract. Neither imports the other's implementation.
use plugin_sdk::prelude::*;

#[service(key = "greeting", version = "1.0", accessor = "greeting", wire)]
pub trait Greeting {
    async fn greet(&self, name: String) -> Result<String>;
}
