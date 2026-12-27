//! A consumer needs only plugin_sdk for declarations, registration and invocation.
use plugin_sdk::prelude::*;

#[service("greeting")]
pub trait Greeting {
    async fn message(&self) -> Result<String>;
}

struct Hello;
impl Greeting for Hello {
    async fn message(&self) -> Result<String> {
        Ok("hello".into())
    }
}

#[event("greeting/ready", payload = String)]
pub struct Ready;

#[plugin(name = "hello", provide(GreetingService), emits(Ready))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<GreetingService>(Hello)
}

#[test]
fn the_public_sdk_exposes_one_runtime_and_one_contract() {
    assert_eq!(GreetingService::KEY, "greeting");
    assert_eq!(GreetingService::VERSION, "1.0");
    assert_eq!(Ready::TOPIC, "greeting/ready");
    assert_eq!(Ready::VERSION, "1.0");
    let descriptor: plugin_sdk::Manifest = plugin_manifest();
    assert_eq!(descriptor.id, "hello");
    let mut builder = plugin_sdk::host::builder();
    register(&mut builder).unwrap();
    #[cfg(feature = "wire")]
    {
        let metadata = plugin_sdk::plugin_json(&descriptor, "example", "1.0.0").unwrap();
        assert_eq!(metadata["provide"], "greeting");
        assert!(!metadata.to_string().contains("aios"));
    }
}

#[cfg(feature = "wire")]
#[test]
fn config_uses_sdk_serde_and_preserves_field_and_container_options() {
    use plugin_sdk::{Value, config, serde::Deserialize};

    #[config]
    struct Prefix(String);

    #[config(deny_unknown_fields)]
    struct Settings {
        #[serde(default)]
        enabled: bool,
    }

    let prefix = Prefix::deserialize(Value::String("hi".into())).unwrap();
    assert_eq!(prefix.0, "hi");
    let mut obj = Value::Object(Default::default());
    assert!(!Settings::deserialize(&obj).unwrap().enabled);
    obj["enabled"] = Value::Bool(true);
    assert!(Settings::deserialize(&obj).unwrap().enabled);
    obj["unexpected"] = Value::Bool(true);
    assert!(Settings::deserialize(&obj).is_err());
}
