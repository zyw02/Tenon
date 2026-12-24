//! The reverse lookup is optional. This provider can start without a report plugin.
use plugin_contracts::{Catalog, CatalogService, ReportService};
use plugin_sdk::prelude::*;

#[plugin(name = "directory", provide(CatalogService), optional(ReportService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<CatalogService>(Index)
}

struct Index;
impl Catalog for Index {
    async fn get_label(&self, id: u64) -> Result<String> {
        Ok(format!("asset-{id:04}"))
    }

    async fn get_source(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        match ctx.get(ReportService)? {
            Some(report) => report.title().await,
            None => Ok("standalone".into()),
        }
    }
}
