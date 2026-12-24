mod memory_api;
use plugin_sdk::prelude::*;
use memory_api::{Memory, MemoryService};

struct Store;

impl Memory for Store {
    async fn search(&self, query: String) -> Result<String> {
        match query.as_str() {
            "project" => Ok("AIOS".into()),
            "release" => Ok("1.0".into()),
            _ => Err("no matching record".into()),
        }
    }
}

#[plugin(name = "memory", provide(MemoryService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<MemoryService>(Store)
}
