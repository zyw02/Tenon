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
