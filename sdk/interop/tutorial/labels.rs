#[allow(dead_code)]
mod contract;
use plugin_sdk::prelude::*;
use contract::{LabelStore, LabelStoreService};

#[plugin(name = "labels", provide(LabelStoreService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<LabelStoreService>(Labels)
}

struct Labels;
impl LabelStore for Labels {
    async fn lookup(&self, id: u64) -> Result<String> {
        Ok(format!("item-{id}"))
    }
}
