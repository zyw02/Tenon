#[path = "site_contract.rs"]
mod contract;

use plugin_contracts::{Report, ReportService};
use plugin_sdk::prelude::*;
use contract::{SiteLabelExt, SiteLabelService};

#[plugin(
    name = "site-consumer",
    inject(SiteLabelService),
    provide(ReportService)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReportService>(Reports)
}

struct Reports;

impl Report for Reports {
    async fn render(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        Ok(format!("Report/{}", ctx.site_label().lookup(id).await?))
    }

    async fn title(&self) -> Result<String> {
        Ok("Site reports".into())
    }
}
