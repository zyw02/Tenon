//! kernel dev greeter --src sdk/interop/basic/dev.rs --config '{"prefix":"Hello"}'
use plugin_sdk::prelude::*;

#[event(topic = "greet/request", version = "1.0", dispatch = "emit", payload = String, wire)]
pub struct Request;

#[event(topic = "greet/format", version = "1.0", dispatch = "serial",
        payload = String, result = String, wire)]
pub struct Format;

#[service(key = "greeter", version = "1.0", wire)]
pub trait Greeter {
    async fn greet(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String>;
}

#[plugin]
mod greeter {
    use super::*;

    struct Greeting(String);

    fn apply(ctx: _, config: plugin_sdk::Value) {
        let prefix = config["prefix"].as_str().unwrap_or("Hello");
        ctx.provide(GreeterService, Greeting(prefix.to_owned()))?;
        ctx.once(Request, |ctx, name| {
            let log = ctx.logger("greeter");
            log.info(format!("First request from {name}"));
            Ok(())
        })?;
        ctx.on(
            Format,
            |name| async move { Ok(Some(name.trim().to_owned())) },
        )?;
    }

    impl Greeter for Greeting {
        async fn greet(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String> {
            ctx.emit(Request, name)?;
            let name = ctx.serial(Format, name).await?.unwrap_or(name);
            Ok(format!("{}, {name}!", self.0))
        }
    }
}
