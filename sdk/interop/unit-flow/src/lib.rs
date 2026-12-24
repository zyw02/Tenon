//! Unit C: dispatch with an explicit application decision. A missing approval
//! is NOT permission. Neither the host nor the event bus knows this policy.
use plugin_contracts::{
    Approve, Counts, Deny, Execute, Flow, FlowService, Label, ReportExt, ReportService, Requested,
    Review, ReviewRequest,
};
use plugin_sdk::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};

#[plugin(
    name = "flow",
    inject(ReportService),
    provide(FlowService),
    emits(Requested, Review, Deny, Approve, Label, Execute, Counts)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<FlowService>(Actions(AtomicU64::new(0)))
}

struct Actions(AtomicU64);
impl Flow for Actions {
    async fn run(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        ctx.with_receiver(id).emit::<Requested>(&id)?;
        if let Some(reason) = ctx.bail::<Deny>(&id)? {
            return Ok(reason);
        }
        ctx.parallel::<Review>(&ReviewRequest {
            id,
            action: "render".into(),
        })
        .await?;
        if ctx.serial::<Approve>(&id).await? != Some(true) {
            return Ok("not-approved".into());
        }
        let label = ctx.waterfall::<Label>(&id, || Ok("ready".into()))?;
        let output = ctx
            .waterfall_async::<Execute>(&id, || {
                Box::pin(async {
                    self.0.fetch_add(1, Ordering::Relaxed);
                    ctx.report().render(id).await
                })
            })
            .await?;
        Ok(format!("{label}|{output}"))
    }
    async fn stats(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        let listeners = ctx
            .serial::<Counts>(&())
            .await?
            .unwrap_or_else(|| "absent".into());
        Ok(format!(
            "executed={};{listeners}",
            self.0.load(Ordering::Relaxed)
        ))
    }
}
