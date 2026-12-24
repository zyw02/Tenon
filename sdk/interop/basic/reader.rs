mod memory_api;
use plugin_sdk::prelude::*;
use memory_api::{MemoryExt, MemoryService};

#[service(key = "reader", version = "1.0")]
pub trait Reader {
    async fn run(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String>;
}

struct Lookup;

impl Reader for Lookup {
    async fn run(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String> {
        ctx.memory().search(query).await
    }
}

#[plugin(name = "reader", inject(MemoryService), provide(ReaderService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReaderService>(Lookup)
}
