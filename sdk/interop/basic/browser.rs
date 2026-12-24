//! A product-controlled entry point that does not import any provider trait.
use plugin_sdk::{Value, prelude::*};

#[service(key = "demo.browser", version = "1.0", accessor = "browser", wire)]
pub trait Browser {
    async fn list(&self, ctx: &Ctx<'_, Call>) -> Result<Vec<String>>;
    async fn describe(&self, ctx: &Ctx<'_, Call>, key: String) -> Result<Value>;
    async fn invoke(
        &self,
        ctx: &Ctx<'_, Call>,
        key: String,
        method: String,
        payload: Value,
    ) -> Result<Value>;
}

#[plugin(name = "browser", provide(BrowserService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<BrowserService>(BrowserImpl)
}

struct BrowserImpl;
impl Browser for BrowserImpl {
    async fn list(&self, ctx: &Ctx<'_, Call>) -> Result<Vec<String>> {
        plugin_sdk::discovery::keys(ctx)
    }

    async fn describe(&self, ctx: &Ctx<'_, Call>, key: String) -> Result<Value> {
        let service = ctx.get(key)?.ok_or("service unavailable")?;
        service.describe().await
    }

    async fn invoke(
        &self,
        ctx: &Ctx<'_, Call>,
        key: String,
        method: String,
        payload: Value,
    ) -> Result<Value> {
        let service = ctx.get(key)?.ok_or("service unavailable")?;
        service.call(&method, payload).await
    }
}
