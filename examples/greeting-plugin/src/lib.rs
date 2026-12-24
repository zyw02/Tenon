//! The same source can be tested locally or compiled as an independent dylib.
pub mod api;

use api::{Greeting, GreetingService};
use plugin_sdk::prelude::*;

struct English;

impl Greeting for English {
    async fn greet(&self, name: String) -> Result<String> {
        Ok(format!("Hello, {name}!"))
    }
}

#[plugin(name = "greeting", provide(GreetingService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<GreetingService>(English)
}
