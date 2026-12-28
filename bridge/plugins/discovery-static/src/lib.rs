//! Compatibility entrypoint for profiles which still load a separate image.
use plugin_sdk::{prelude::*, routing::NodeSourceService};
mod source;
use source::{Config, Inventory};

#[plugin(name = "discovery-static", provide(NodeSourceService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let inventory = Inventory::try_from(ctx.config_as::<Config>()?)?;
    ctx.provide::<NodeSourceService>(inventory)
}
