#[allow(dead_code)]
mod contract;
use plugin_sdk::prelude::*;
use contract::WrapReport;

#[plugin(name = "preview", hook_phase(WrapReport, "around"))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.on::<WrapReport>(|step| {
        Box::pin(async move {
            if *step.payload == 0 {
                return Ok("Preview/empty".into());
            }
            let report = step.next().await?;
            Ok(format!("Preview/{report}"))
        })
    })?;
    Ok(())
}
