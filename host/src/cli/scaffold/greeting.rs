use plugin_sdk::prelude::*;

#[service("greeting")]
pub trait Greeting {
    async fn greet(&self, name: String) -> Result<String>;
}

#[config]
struct Config {
    prefix: Option<String>,
}

struct English(String);

impl Greeting for English {
    async fn greet(&self, name: String) -> Result<String> {
        Ok(format!("{}, {}!", self.0, name.trim()))
    }
}

#[plugin(name = "greeting")]
fn apply(ctx: _, config: Config) {
    let prefix = config.prefix.unwrap_or_else(|| "Hello".into());
    ctx.provide(GreetingService, English(prefix))?;
}
