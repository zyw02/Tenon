//! An independently compiled replacement for greeting, with the same public API.
#[path = "../greeting-plugin/src/api.rs"]
mod api;

use api::{Greeting, GreetingService};
use plugin_sdk::prelude::*;

struct Chinese;

impl Greeting for Chinese {
    async fn greet(&self, name: String) -> Result<String> {
        Ok(format!("你好，{name}！"))
    }
}

#[plugin(name = "greeting", provide(GreetingService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<GreetingService>(Chinese)
}
