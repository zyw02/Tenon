// Host callers use text_service.rs. The extra ctx parameter stays local
// to the provider and does not change the public wire signature.
use plugin_sdk::prelude::*;

#[service(key = "text", version = "1.0", wire, rename_all = "camelCase")]
pub trait Text {
    async fn read_value(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<String>;
}
