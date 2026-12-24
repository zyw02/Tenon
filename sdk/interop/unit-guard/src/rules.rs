use plugin_contracts::{Approve, Counts, Deny, Execute, Label, ReportService, Requested, Review};
use plugin_sdk::prelude::*;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Default)]
struct Totals {
    requested: AtomicU64,
    first: AtomicU64,
    reviewed: AtomicU64,
}

#[plugin(
    name = "guard",
    optional(ReportService),
    observes(Requested, Review),
    hook_phase(Deny, "before"),
    hooks(Approve, Label, Execute, Counts)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let totals = Arc::new(Totals::default());
    let events = totals.clone();
    ctx.on_with_ctx::<Requested>(move |ctx, id| {
        if ctx.receiver::<u64>() != Some(id) {
            return Err("receiver mismatch".into());
        }
        events.requested.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })?;
    let first = totals.clone();
    ctx.once::<Requested>(move |_| {
        first.first.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })?;
    let review = totals.clone();
    ctx.on::<Review>(move |request| {
        let review = review.clone();
        Box::pin(async move {
            if request.action != "render" || request.id == 13 {
                return Err("unexpected review request".into());
            }
            review.reviewed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    })?;
    ctx.on::<Deny>(|id| Ok((*id == 13).then(|| format!("denied/{VERSION}"))))?;
    // The listener can consult another plugin with its own grants. No request
    // is sent to the provider when the report service is absent.
    ctx.on_with_ctx::<Approve>(|ctx, id| {
        Box::pin(async move {
            let Some(report) = ctx.get(ReportService)? else {
                return Ok(None);
            };
            Ok(Some(*id != 14 && report.title().await? == "AIOS"))
        })
    })?;
    ctx.on::<Label>(|step| Ok(format!("{VERSION}/{}", step.next()?)))?;
    ctx.on::<Execute>(|step| {
        Box::pin(async move {
            if *step.payload == 15 {
                return Ok("blocked".into());
            }
            let output = step.next().await?;
            Ok(format!("{VERSION}/{output}"))
        })
    })?;
    ctx.on::<Counts>(move |_| {
        let totals = totals.clone();
        Box::pin(async move {
            Ok(Some(format!(
                "{VERSION};requested={};once={};reviewed={}",
                totals.requested.load(Ordering::Relaxed),
                totals.first.load(Ordering::Relaxed),
                totals.reviewed.load(Ordering::Relaxed)
            )))
        })
    })?;
    if REJECT {
        return Err("guard self-check failed".into());
    }
    Ok(())
}
