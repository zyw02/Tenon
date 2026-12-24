use plugin_sdk::prelude::*;

#[service(key = "probe", version = "1.0", accessor = "probe", wire)]
pub trait Probe {
    async fn echo(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<u64>;
    async fn count(&self) -> Result<Vec<u64>>;
}
