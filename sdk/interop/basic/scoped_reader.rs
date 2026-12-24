//! Keep the reader live. Install its recall Hook only while memory is available.
pub(crate) mod memory_api;
use memory_api::{MemoryExt, MemoryService};
use plugin_sdk::prelude::*;

#[event(topic = "reader/recall", version = "1.0", dispatch = "serial",
        payload = String, result = String, wire)]
pub struct Recall;

#[service(key = "reader", version = "1.0")]
pub trait Reader {
    async fn run(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String>;
}

struct Lookup;
impl Reader for Lookup {
    async fn run(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String> {
        Ok(ctx
            .serial::<Recall>(&query)
            .await?
            .unwrap_or_else(|| "basic".into()))
    }
}

#[plugin(
    name = "reader",
    optional(MemoryService),
    provide(ReaderService),
    emits(Recall),
    hooks(Recall)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReaderService>(Lookup)?;
    ctx.inject::<MemoryService>(|child| {
        child.on_with_ctx::<Recall>(|ctx, query| {
            Box::pin(async move { Ok(Some(ctx.memory().search(query.clone()).await?)) })
        })?;
        Ok(())
    })?;
    Ok(())
}
