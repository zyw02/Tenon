//! The reverse lookup is optional. This provider can start without a report plugin.
use plugin_contracts::{Catalog, CatalogService, ReportService};
use plugin_sdk::prelude::*;

#[plugin(name = "directory", provide(CatalogService), optional(ReportService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let prefix = ctx.config_text();
    let prefix = if prefix.is_empty() {
        "item".into()
    } else {
        prefix
    };
    ctx.provide::<CatalogService>(Directory(prefix))
}

struct Directory(String);
impl Catalog for Directory {
    async fn get_label(&self, id: u64) -> Result<String> {
        Ok(format!("{}-{id}", self.0))
    }

    async fn get_source(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        match ctx.get(ReportService)? {
            Some(report) => report.title().await,
            None => Ok("standalone".into()),
        }
    }
}
