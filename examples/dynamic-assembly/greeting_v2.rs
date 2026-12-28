//! The caller keeps its trait. This image derives the same contract from the implementation.
use plugin_sdk::prelude::*;

struct Greeting {
    prefix: &'static str,
}

#[service("greeting")]
impl Greeting {
    pub async fn greet(&self, name: &str) -> String {
        format!("{}，{name}！", self.prefix)
    }
}

#[plugin(name = "greeting")]
fn apply(ctx: _) {
    ctx.provide(Greeting { prefix: "你好" })?;
}
