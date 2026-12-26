use plugin_sdk::{
    host::{KernelBuilder, Target},
    prelude::*,
};

#[service(key = "echo", version = "1.0", accessor = "echo")]
pub trait Echo {
    async fn reply(&self, ctx: &Ctx<'_, Call>, value: String) -> Result<String>;
    fn stop(&self, ctx: &Ctx<'_, Call>) -> Result<bool>;
}
struct EchoImpl(String, plugin_sdk::EffectDisposer);
impl Echo for EchoImpl {
    async fn reply(&self, _: &Ctx<'_, Call>, value: String) -> Result<String> {
        Ok(format!("{}:{value}", self.0))
    }
    fn stop(&self, ctx: &Ctx<'_, Call>) -> Result<bool> {
        self.1.dispose(ctx)
    }
}
struct MyPlugin;
impl Plugin for MyPlugin {
    type Config = String;
    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, config: &String) -> StartResult {
        let release = ctx.effect(|| Ok(|| Ok(())))?;
        ctx.provide::<EchoService>(EchoImpl(config.clone(), release))
    }
}
fn manifest() -> Manifest {
    Manifest::new("echo").provide::<EchoService>(0)
}
mod custom {
    use super::*;
    export_plugin!(manifest, || MyPlugin, config = String);
}
mod defaults {
    use super::*;
    export_plugin!(manifest, || MyPlugin);
}

#[cfg(feature = "wire")]
#[test]
fn setup_decodes_json_without_reinterpreting_strings_or_null() {
    use plugin_sdk::{
        Value,
        host::{self, ComponentSelection},
    };
    use serde_json::json;

    let mut builder = host::builder();
    host::register(&mut builder, Manifest::new("empty"), |ctx| {
        assert_eq!(ctx.config_as::<Value>()?, json!({}));
        Ok(())
    })
    .unwrap();
    host::register_with::<String>(&mut builder, Manifest::new("text"), |ctx, text| {
        assert_eq!(ctx.config_as::<String>()?, *text);
        assert!(ctx.config_as::<u32>().is_err());
        assert_eq!(ctx.config_text(), *text);
        Ok(())
    })
    .unwrap();
    host::register_with::<Value>(&mut builder, Manifest::new("json"), |ctx, value| {
        assert_eq!(ctx.config_as::<Value>()?, *value);
        if value.is_object() {
            #[derive(serde::Deserialize)]
            struct Config {
                limit: u32,
            }
            assert_eq!(ctx.config_as::<Config>()?.limit, 3);
        }
        Ok(())
    })
    .unwrap();
    let kernel = builder.build();
    for value in [
        json!({"limit": 3}),
        json!(null),
        json!("true"),
        json!(123),
        json!(true),
        json!(""),
    ] {
        kernel
            .set_target(
                "lab",
                Target::new(&[
                    ComponentSelection::new("empty"),
                    ComponentSelection::configured_value("text", "123".to_owned()),
                    ComponentSelection::configured_value("json", value),
                ]),
            )
            .unwrap();
    }
}

#[tokio::test]
async fn exported_entry_accepts_configuration_and_a_typed_host_can_call_the_plugin() {
    for (custom, expected) in [(true, "custom:msg"), (false, ":msg")] {
        let mut b = KernelBuilder::new();
        if custom {
            custom::register(&mut b, "custom".into()).unwrap()
        } else {
            defaults::register(&mut b).unwrap()
        }
        let k = b.build();
        k.set_target_async("s", Target::from_ids(&["echo"]))
            .await
            .unwrap();
        let handle = k.service::<EchoService>("s").unwrap();
        let client = EchoService::bind(&handle);
        assert_eq!(client.reply("msg".into()).await.unwrap(), expected);
        assert!(client.stop().unwrap());
        assert!(!client.stop().unwrap());
        k.set_target_async("s", Target::default()).await.unwrap();
        assert!(client.reply("after unload".into()).await.is_err());
    }
}
