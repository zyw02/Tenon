extern crate plugin_abi as plugin_sdk;

include!("text_service_ctx.rs");

#[plugin(name = "text-provider", provide(TextService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    if ctx.config() == "reject" {
        return Err("deliberate rejection".into());
    }
    ctx.provide::<TextService>(Store(ctx.config().into()))
}

struct Store(std::path::PathBuf);
impl Text for Store {
    async fn read_value(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<String> {
        if n == 0 {
            // The async executor polls on wake. An external file change
            // alone cannot wake a Future, so register a real timer.
            std::fs::write(self.0.join("started"), b"").map_err(|e| e.to_string())?;
            while !self.0.join("release").exists() {
                ctx.sleep(std::time::Duration::from_millis(1)).await?;
            }
        }
        Ok(format!("{}-{n}", env!("VERSION")))
    }
}
