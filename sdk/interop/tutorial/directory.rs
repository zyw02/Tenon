//! Tutorial provider for the same catalog contract as unit-b and unit-b2.
use plugin_contracts::{Catalog, CatalogService, ReportService};
use plugin_sdk::prelude::*;

#[plugin(name = "directory", provide(CatalogService), optional(ReportService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let config = ctx.config_text();
    let prefix = config.trim();
    let prefix = if prefix.is_empty() {
        "tutorial"
    } else {
        prefix
    };
    ctx.provide::<CatalogService>(Directory(prefix.to_owned()))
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
