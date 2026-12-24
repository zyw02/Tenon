#[path = "site_event_contract.rs"]
mod contract;

use plugin_contracts::{Report, ReportService};
use plugin_sdk::prelude::*;
use contract::{SiteNotice, SiteWrap};

#[plugin(
    name = "site-event-publisher",
    provide(ReportService),
    emits(SiteNotice, SiteWrap)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReportService>(SiteReports)
}

struct SiteReports;

impl Report for SiteReports {
    async fn render(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        ctx.emit::<SiteNotice>(&id)?;
        ctx.waterfall_async::<SiteWrap>(&id, || {
            Box::pin(async move { Ok(format!("Report/site-event-{id}")) })
        })
        .await
    }

    async fn title(&self) -> Result<String> {
        Ok("Site event reports".into())
    }
}
