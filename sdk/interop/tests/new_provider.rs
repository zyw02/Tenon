//! Developed independently after the product host and report plugin have started.
use plugin_contracts::{Catalog, CatalogService};
use plugin_sdk::prelude::*;

#[plugin(name = "extra-directory", provide(CatalogService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<CatalogService>(Extra)
}

struct Extra;
impl Catalog for Extra {
    async fn get_label(&self, id: u64) -> Result<String> {
        Ok(format!("extra-{id}"))
    }

    async fn get_source(&self, _: &Ctx<'_, Call>) -> Result<String> {
        Ok("extra".into())
    }
}
