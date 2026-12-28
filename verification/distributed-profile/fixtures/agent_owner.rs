use plugin_sdk::prelude::*;
#[allow(dead_code)]
mod api;
mod document;
#[allow(dead_code)]
mod journal;
use api::DocumentService;

#[plugin(name = "agent", provide(DocumentService), scheduling = Scheduling { execution: Execution::Local, ..Default::default() })]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    document::provide(ctx, true)
}
