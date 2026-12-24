//! A profile grant controls a separate plugin. No code or service type
//! belonging to that plugin needs to be linked into the parent.
use plugin_sdk::prelude::*;

#[service(key = "manager", version = "1.0", wire)]
pub trait Manager {
    async fn switch(&self, ctx: &Ctx<'_, Call>, enabled: bool) -> Result<bool>;
}

struct Controller(ChildSlot);

impl Manager for Controller {
    async fn switch(&self, ctx: &Ctx<'_, Call>, enabled: bool) -> Result<bool> {
        let report = if enabled {
            self.0.mount(ctx).await?
        } else {
            self.0.unmount(ctx).await?
        };
        Ok(!report.stale_parent && !report.waiting_for_capacity)
    }
}

#[plugin(name = "parent", provide(ManagerService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ManagerService>(Controller(ctx.child("memory")))
}
