//! Compatibility entrypoint for profiles which still load a separate image.
use plugin_sdk::{prelude::*, routing::NodeSourceService};
mod client;
mod selection;
mod source;

#[plugin(name = "discovery-kubernetes", provide(NodeSourceService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let settings: selection::Settings = serde_json::from_str(&ctx.config_text())
        .map_err(|_| "invalid discovery-kubernetes configuration")?;
    ctx.provide::<NodeSourceService>(source::Discovery::new(settings)?)
}

#[cfg(test)]
mod tests;
