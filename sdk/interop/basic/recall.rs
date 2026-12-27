//! Keep the reader running and attach its recall Hook only while memory is available.
mod memory_api;
use memory_api::{MemoryExt, MemoryService};
use plugin_sdk::prelude::*;

#[event(topic = "reader/recall", version = "1.0", dispatch = "serial",
        payload = String, result = String, wire)]
pub struct Recall;

#[service(key = "reader", version = "1.0")]
pub trait Reader {
    async fn run(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String>;
}

#[plugin(name = "reader")]
mod reader {
    use super::*;

    fn apply(ctx: _) {
        ctx.provide(ReaderService, Lookup)?;
        ctx.inject([MemoryService], |child| {
            child.on(Recall, |ctx, query| async move {
                Ok(Some(ctx.memory().search(query.clone()).await?))
            })?;
            Ok(())
        })?;
    }

    struct Lookup;
    impl Reader for Lookup {
        async fn run(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String> {
            Ok(ctx
                .serial(Recall, query)
                .await?
                .unwrap_or_else(|| "basic".into()))
        }
    }
}
