// The fixture compiler supplies the ABI. Use the real image SDK for both
// overloads of ctx.get instead of implementing a test-only lookup adapter.
extern crate self as plugin_sdk;
#[path = "../../../../sdk/src/lib.rs"]
mod facade;
pub use facade::*;
// Lab::compiler supplies the entry macro through its direct ABI build.
use plugin_abi::plugin;

mod text_service;
use text_service::TextService;
include!("typed_reader_contract.rs");

#[cfg_attr(owner, plugin(name = "typed-reader", scheduling = Scheduling::default()))]
#[cfg_attr(not(owner), plugin(name = "typed-reader"))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReaderService>(Probe)
}

struct Probe;
impl Reader for Probe {
    async fn read(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<Option<String>> {
        if !discovery::keys(ctx)?.is_empty() || ctx.get(TextService)?.is_some() {
            return Err("a late wire grant leaked into discovery or typed imports".into());
        }
        let Some(text) = ctx.get("text")? else {
            return Ok(None);
        };
        if text.describe().await?["methods"]["readValue"] != 1 {
            return Err("wrong wire contract".into());
        }
        let value = text.call("readValue", n.into()).await?;
        Ok(Some(value.as_str().ok_or("expected text")?.to_owned()))
    }

    async fn at_start(&self) -> Result<Option<String>> {
        Ok(None)
    }
}
