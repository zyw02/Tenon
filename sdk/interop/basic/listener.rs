mod events;
use events::{Ping, Wrap};
use plugin_sdk::prelude::*;

#[plugin(name = "listener", observes(Ping), hook_phase(Wrap, "around"))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.on::<Ping>(|id| {
        eprintln!("ping: {id}");
        Ok(())
    })?;

    ctx.on::<Wrap>(|step| {
        Box::pin(async move {
            if *step.payload == 0 {
                return Ok("skip".into());
            }
            let value = step.next().await?;
            Ok(format!("[{value}]"))
        })
    })?;
    Ok(())
}
