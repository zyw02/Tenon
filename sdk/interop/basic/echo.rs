pub mod api;
use api::{Echo, EchoService};
use plugin_sdk::prelude::*;

struct EchoImpl;

impl Echo for EchoImpl {
    async fn send(&self, text: String) -> Result<String> {
        Ok(text)
    }
}

#[plugin(name = "echo", provide(EchoService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<EchoService>(EchoImpl)
}
