#[path = "site_event_contract.rs"]
mod contract;

use plugin_sdk::prelude::*;
use contract::{SiteNotice, SiteWrap};
use std::sync::{Arc, Mutex};

#[plugin(
    name = "site-event-listener",
    observes(SiteNotice),
    hook_phase(SiteWrap, "around")
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let notice = Arc::new(Mutex::new(None));
    let observed = notice.clone();
    ctx.on::<SiteNotice>(move |id| {
        *observed.lock().unwrap() = Some(*id);
        Ok(())
    })?;
    ctx.on::<SiteWrap>(move |step| {
        let observed = notice.lock().unwrap().take();
        Box::pin(async move {
            let id = *step.payload;
            if observed != Some(id) {
                return Err(format!("site notice for {id} not delivered: {observed:?}").into());
            }
            Ok(format!("Observed/{id}/{}", step.next().await?))
        })
    })?;
    Ok(())
}
