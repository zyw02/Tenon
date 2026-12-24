extern crate plugin_abi as plugin_sdk;
include!("text_service.rs");
#[plugin(name = "text-provider", provide(TextService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    // Existing synchronous plugin doing blocking startup on its *dedicated*
    // owner. Same code in both versions. Never admitted to a shared lane.
    if ctx.config() == "slow" {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    ctx.provide::<TextService>(Store)
}
struct Store;
impl Text for Store {
    async fn read_value(&self, n: u64) -> Result<String> {
        Ok(format!("{}-{n}", env!("VERSION")))
    }
}
