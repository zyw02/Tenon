mod contract;
use plugin_contracts::{Report, ReportService};
use plugin_sdk::prelude::*;
use contract::{LabelStoreExt, LabelStoreService, WrapReport};

#[plugin(
    name = "reporter",
    inject(LabelStoreService),
    provide(ReportService),
    emits(WrapReport)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReportService>(Reports)
}

struct Reports;
impl Report for Reports {
    async fn render(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        ctx.waterfall_async::<WrapReport>(&id, || {
            Box::pin(async move {
                let label = ctx.labels().lookup(id).await?;
                Ok(format!("Report/{label}"))
            })
        })
        .await
    }

    async fn title(&self) -> Result<String> {
        Ok("Reports".into())
    }
}
