extern crate plugin_abi as plugin_sdk;
use plugin_sdk::prelude::*;

#[cfg_attr(rollback, plugin(name = "undo-rollback"))]
#[cfg_attr(not(rollback), plugin(name = "undo-stop"))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.effect(|| Ok(|| Err("failed fixture cleanup".into())))?;
    if cfg!(rollback) {
        return Err("reject candidate".into());
    }
    Ok(())
}
