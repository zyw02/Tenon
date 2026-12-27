//! Only the service contract is shared with the provider.
#[path = "../greeting-plugin/src/api.rs"]
mod api;

use api::{GreetingExt, GreetingService};
use plugin_sdk::prelude::*;

#[service("welcome")]
pub trait Welcome {
    async fn render(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String>;
}

struct Page;

impl Welcome for Page {
    async fn render(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String> {
        ctx.greeting().greet(name).await
    }
}

#[plugin(name = "welcome", inject(GreetingService))]
fn apply(ctx: _) {
    ctx.provide(WelcomeService, Page)?;
}
