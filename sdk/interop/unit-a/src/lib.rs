//! The consumer knows the service contract, not the provider's name, type or transport.
use plugin_contracts::{CatalogExt, CatalogService, Report, ReportService};
use plugin_sdk::prelude::*;

#[plugin(name = "reports", inject(CatalogService), provide(ReportService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReportService>(Reports)
}

struct Reports;
impl Report for Reports {
    async fn render(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        let label = ctx.catalog().get_label(id).await?;
        Ok(format!("Report/{label}"))
    }

    async fn title(&self) -> Result<String> {
        Ok("AIOS".into())
    }
}
