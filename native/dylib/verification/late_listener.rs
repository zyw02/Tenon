//! A fifth team knows the contract types, not the providers or their code.
use plugin_contracts::{Deny, ReportService, Requested, Review};
use plugin_sdk::prelude::*;

#[plugin(
    name = "reviewer",
    observes(Requested, Review),
    hook_phase(Deny, "before")
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let first = EventOptions {
        prepend: true,
        ..Default::default()
    };
    ctx.on_with_ctx_options::<Requested>(first, |c, id| {
        if c.component() != "reviewer" || c.receiver::<u64>() != Some(id) {
            return Err("wrong callback identity or receiver".into());
        }
        // The publisher has both grants. This observer has neither.
        if c.get(ReportService)?.is_some()
            || c.get("report")?.is_some()
            || c.events().dispatch::<Deny>().is_ok()
        {
            return Err("an observer acquired the publisher's grants".into());
        }
        if *id == 98 {
            return Err("reviewer notification error".into());
        }
        Ok(())
    })?;
    ctx.on::<Requested>(|id| {
        if *id == 98 {
            return Err("secondary notification error".into());
        }
        Ok(())
    })?;
    ctx.on_with_options::<Review>(first, |review| {
        Box::pin(async move {
            if review.id == 99 {
                return Err("reviewer parallel error".into());
            }
            Ok(())
        })
    })?;
    ctx.on_with_options::<Deny>(first, |id| {
        if *id == 97 {
            return Err("approval handler unavailable".into());
        }
        Ok((*id == 13).then(|| "reviewer/blocked".into()))
    })?;
    Ok(())
}
