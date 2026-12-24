#[path = "group_api.rs"]
pub mod api;
use api::{Format, FormatService};
use plugin_sdk::prelude::*;

struct Append(&'static str);
impl Format for Append {
    async fn suffix(&self) -> Result<String> {
        Ok(self.0.to_owned())
    }
}

#[plugin(
    name = "formats",
    provide_named(FormatService, "a"),
    provide_named(FormatService, "b")
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide_named::<FormatService>("a", Append("initial"))?;
    ctx.set_named::<FormatService>("a", Append("A"))?;
    ctx.provide_named_with_handle::<FormatService>("b", Append("B"))?;
    Ok(())
}
