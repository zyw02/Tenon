#[path = "site_contract.rs"]
mod contract;

use plugin_sdk::prelude::*;
use contract::{SiteLabel, SiteLabelService};

#[plugin(name = "site-provider", provide(SiteLabelService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let prefix = ctx.config_text();
    ctx.provide::<SiteLabelService>(Labels(if prefix.is_empty() {
        "site".into()
    } else {
        prefix
    }))
}

struct Labels(String);

impl SiteLabel for Labels {
    async fn lookup(&self, id: u64) -> Result<String> {
        Ok(format!("{}-{id}", self.0))
    }
}
