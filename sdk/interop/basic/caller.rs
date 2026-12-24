mod api;
mod events;
use plugin_contracts::{Flow, FlowService};
use plugin_sdk::prelude::*;
use api::{EchoExt, EchoService};
use events::{Ping, Wrap};

#[plugin(
    name = "caller",
    inject(EchoService),
    provide(FlowService),
    emits(Ping, Wrap)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<FlowService>(Caller)
}

struct Caller;

impl Flow for Caller {
    async fn stats(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        ctx.echo().send("hello".into()).await
    }

    async fn run(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        ctx.emit::<Ping>(&id)?;
        ctx.waterfall_async::<Wrap>(&id, || {
            Box::pin(async move { ctx.echo().send(id.to_string()).await })
        })
        .await
    }
}
