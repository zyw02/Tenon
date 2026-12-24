//! Keep the plugin's string and the authority issued by the host in the
//! resident SDK. The control is usable only by its original activation.
use plugin_abi::child::{Binding, ChildReport, Grant};
use plugin_sdk::{Call, Ctx, Setup};
use std::sync::Arc;

pub(super) fn attach(ctx: &Ctx<'_, Setup>, slot: &Binding) -> plugin_sdk::StartResult {
    slot.grant
        .set(Arc::new(ctx.child(slot.id.clone())))
        .map_err(|_| "child slot already bound".into())
}
pub(super) async fn edit(
    ctx: &Ctx<'_, Call>,
    grant: Grant,
    enabled: bool,
) -> plugin_abi::Result<ChildReport> {
    let slot = grant
        .downcast_ref::<plugin_sdk::ChildSlot>()
        .ok_or("invalid child slot")?;
    let report = if enabled {
        slot.mount(ctx).await
    } else {
        slot.unmount(ctx).await
    }
    .map_err(|e| e.to_string())?;
    Ok(ChildReport {
        revision: report.revision,
        waiting_for_capacity: report.waiting_for_capacity,
        stale_parent: report.stale_parent,
    })
}
