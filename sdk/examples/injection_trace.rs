//! Compare the merged values with a real Cordis Service.resolveIntercept.
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
#[service(key = "memory", version = "1.0")]
trait Memory {
    fn get(&self, c: &Ctx<'_, Call>) -> Result<Value>;
}
struct Policy;
impl Setting for Policy {
    type Value = Value;
    fn merge(values: &[&Value]) -> Value {
        Value::Array(values.iter().map(|v| (*v).clone()).collect())
    }
}
impl ServicePolicy for Policy {
    type Service = MemoryService;
}
struct Store;
impl Memory for Store {
    fn get(&self, c: &Ctx<'_, Call>) -> Result<Value> {
        Ok(c.resolve_intercept::<Policy>()?)
    }
}
#[service(key = "reader", version = "1.0")]
trait Reader {
    fn inspect(&self, c: &Ctx<'_, Call>) -> Result<Value>;
}
struct Client;
impl Reader for Client {
    fn inspect(&self, c: &Ctx<'_, Call>) -> Result<Value> {
        c.intercept::<Policy>(json!("branch")).memory().get()
    }
}
fn main() -> Result<()> {
    let mut samples = vec![];
    for value in [
        json!(false),
        json!(0),
        json!(""),
        Value::Null,
        json!({"source":"client"}),
    ] {
        let mut b = host::builder();
        host::register(
            &mut b,
            Manifest::new("store").provide::<MemoryService>(0),
            |c| c.provide::<MemoryService>(Store),
        )?;
        let manifest = Manifest::new("consumer")
            .inject_with::<Policy>(0, value)
            .provide::<ReaderService>(0);
        let descriptor = plugin_sdk::plugin_json(&manifest, "consumer", "1.0.0")?;
        let nested = Arc::new(Mutex::new(json!({})));
        let seen = nested.clone();
        host::register(&mut b, manifest, move |c| {
            let mut branch = c.intercept::<Policy>(json!("branch"));
            let inherited = seen.clone();
            branch.plugin(move |child| {
                let value = child.memory().get()?;
                inherited.lock().unwrap()["plugin"] = value;
                Ok(())
            })?;
            let empty = seen.clone();
            branch.inject::<()>(move |child| {
                let value = child.memory().get()?;
                empty.lock().unwrap()["empty"] = value;
                Ok(())
            })?;
            let local = seen.clone();
            branch.inject::<(MemoryService,)>(move |child| {
                let value = child.memory().get()?;
                local.lock().unwrap()["inject"] = value;
                Ok(())
            })?;
            c.provide::<ReaderService>(Client)
        })?;
        let k = b.build();
        k.set_target(
            "s",
            Target::from_ids(&["store", "consumer"]).intercept::<Policy>(None, json!("outer")),
        )?;
        let reader = k.service::<ReaderService>("s").ok_or("reader missing")?;
        let result = ReaderService::bind(&reader).inspect()?;
        samples.push(json!({
            "declaration": descriptor["inject"],
            "result": result,
            "nested": *nested.lock().unwrap(),
        }));
        k.set_target("s", Target::default())?;
    }
    println!("{}", serde_json::to_string(&samples)?);
    Ok(())
}
