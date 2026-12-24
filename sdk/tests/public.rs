//! A consumer needs only plugin_sdk for declarations, registration and invocation.
use plugin_sdk::prelude::*;

#[service(key = "greeting", version = "1.0", accessor = "greeting")]
pub trait Greeting {
    async fn message(&self) -> Result<String>;
}

struct Hello;
impl Greeting for Hello {
    async fn message(&self) -> Result<String> {
        Ok("hello".into())
    }
}

#[event(topic = "greeting/ready", version = "1.0", dispatch = "emit", payload = String)]
pub struct Ready;

#[plugin(name = "hello", provide(GreetingService), emits(Ready))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<GreetingService>(Hello)
}

#[test]
fn the_public_sdk_exposes_one_runtime_and_one_contract() {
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
