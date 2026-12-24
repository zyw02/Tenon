use plugin_sdk::prelude::*;

#[accessor(key="counter", version="1.0",value=u32,writable)]
pub struct Counter;

#[accessor(key="current", version="1.0",value=u32)]
pub struct Current;

#[service(key = "formatter", version = "1.0", wire)]
pub trait Formatter {
    #[method(mixin = "say")]
    async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
    #[method(scoped_mixin = "short")]
    async fn text(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

pub struct Mode;
impl Setting for Mode {
    type Value = String;
    fn merge(layers: &[&String]) -> String {
        layers
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("/")
    }
}
impl ServicePolicy for Mode {
    type Service = FormatterService;
    const KEY: &'static str = "formatter.mode";
}
