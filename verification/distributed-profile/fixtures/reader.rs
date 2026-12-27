//! A second, unrelated product. The stock site.labels provider needs no
//! knowledge of networking, principals, the directory or the other fixtures.
#[path = "../../../sdk/interop/tests/site_contract.rs"]
mod contract;
use contract::SiteLabelService;
use plugin_sdk::prelude::*;

#[service(key = "site.reader", accessor = "reader", version = "1.0", wire)]
trait Reader {
    async fn read(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<Vec<String>>;
}

struct ReaderPlugin;
impl Reader for ReaderPlugin {
    async fn read(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<Vec<String>> {
        let mut answers = Vec::new();
        let view = ctx.instances("labels").await?;
        for member in view.accepting() {
            answers.push(
                ctx.at::<SiteLabelService>("labels", &member.instance)?
                    .lookup(id)
                    .await?,
            );
        }
        answers.sort();
        Ok(answers)
    }
}

#[plugin(
    name = "reader",
    provide(ReaderService),
    inject_named(SiteLabelService, "labels")
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReaderService>(ReaderPlugin)
}
