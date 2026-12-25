//! Emit the observable results of a plugin across five assembly states.
//! The upstream fixture independently runs the same sequence on Cordis.
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[service(key = "memory", version = "1.0", wire)]
trait Memory {
    fn search(&self, query: &str) -> Result<String>;
}
struct Store(&'static str);
impl Memory for Store {
    fn search(&self, query: &str) -> Result<String> {
        Ok(format!("{}:{query}", self.0))
    }
}

#[event(topic="trace/note",version="1.0",dispatch="emit",payload=String)]
struct Note;
#[event(topic="trace/check",version="1.0",dispatch="bail",payload=String,result=i32)]
struct Check;
#[event(topic="trace/vote",version="1.0",dispatch="serial",payload=String,result=String)]
struct Vote;
#[event(topic="trace/wrap",version="1.0",dispatch="waterfall",payload=String,result=usize)]
struct Wrap;
#[event(topic="trace/async-wrap",version="1.0",dispatch="waterfall",asynchronous=true,payload=String,result=usize)]
struct AsyncWrap;
#[service(key = "probe", version = "1.0")]
trait Probe {
    async fn snapshot(&self, ctx: &Ctx<'_, Call>, input: String) -> Result<Value>;
}
struct Driver;
impl Probe for Driver {
    async fn snapshot(&self, c: &Ctx<'_, Call>, input: String) -> Result<Value> {
        let typed = c
            .get(MemoryService)?
            .map(|s| s.search(&input))
            .transpose()?;
        let service = match c.get("memory")? {
            Some(client) => client.call("search", json!(input)).await?,
            None => Value::Null,
        };
        assert_eq!(service, json!(typed));
        let isolated = c.isolate::<MemoryService>(None);
        let shadow = isolated.get("memory")?.is_some();
        assert_eq!(shadow, isolated.get(MemoryService)?.is_some());
        let before = c.events().dispatch::<Note>()?.len();
        c.emit::<Note>(&input)?;
        let listeners = [before, c.events().dispatch::<Note>()?.len()];
        let check = c.bail::<Check>(&input)?;
        let vote = c.serial::<Vote>(&input).await?;
        let wrap = c.waterfall::<Wrap>(&input, || Ok(2))?;
        let mut runs = 0;
        let snapshot = match c.events().dispatch::<AsyncWrap>()?.first() {
            Some(outer) => Some(
                outer
                    .waterfall_async(&input, || {
                        runs += 1;
                        Box::pin(async { Ok(2) })
                    })
                    .await?,
            ),
            None => None,
        };
        Ok(json!({
            "input": input, "memory": service, "shadow": shadow, "listeners": listeners,
            "check": check, "vote": vote, "wrap": wrap, "snapshot": snapshot, "runs": runs
        }))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut builder = host::builder();
    for name in ["v1", "v2"] {
        host::register(
            &mut builder,
            Manifest::new(name).provide::<MemoryService>(0),
            move |c| c.provide::<MemoryService>(Store(name)),
        )?;
    }
    host::register(
        &mut builder,
        Manifest::new("driver")
            .provide::<ProbeService>(0)
            .uses_optional::<MemoryService>(0)
            .emits::<Note>()
            .emits::<Check>()
            .emits::<Vote>()
            .emits::<AsyncWrap>()
            .emits::<Wrap>(),
        |c| c.provide::<ProbeService>(Driver),
    )?;
    let reads = Arc::new(Mutex::new(Vec::new()));
    let output = reads.clone();
    host::register(
        &mut builder,
        Manifest::new("reader")
            .inject::<MemoryService>(0)
            .observes::<Note>(),
        move |c| {
            let output = output.clone();
            c.on_with_ctx::<Note>(move |ctx, text| {
                let direct = ctx.memory().search(text)?;
                let found = ctx
                    .get(MemoryService)?
                    .ok_or("missing memory")?
                    .search(text)?;
                let shadow = ctx
                    .isolate::<MemoryService>(None)
                    .get(MemoryService)?
                    .is_some();
                output.lock().unwrap().push((direct, found, shadow));
                Ok(())
            })?;
            Ok(())
        },
    )?;
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture = log.clone();
    let effects = Arc::new(Mutex::new(Vec::new()));
    let observed = effects.clone();
    host::register(
        &mut builder,
        Manifest::new("observer")
            .uses_optional::<MemoryService>(0)
            .observes::<Note>()
            .observes::<Check>()
            .observes::<Vote>()
            .observes::<AsyncWrap>()
            .observes::<Wrap>(),
        move |c| {
            let capture = capture.clone();
            let observed = observed.clone();
            c.inject::<MemoryService>(move |c| {
                capture.lock().unwrap().push(c.memory().search("start")?);
                let seen = capture.clone();
                c.on::<Note>(move |text| {
                    seen.lock().unwrap().push(format!("on:{text}"));
                    Ok(())
                })?;
                let seen = capture.clone();
                let observed = observed.clone();
                c.once_with_ctx::<Note>(move |ctx, text| {
                    let live: Vec<_> = ctx
                        .get_effects()
                        .into_iter()
                        .map(|e| e.label)
                        .filter(|label| label.starts_with("ctx.on("))
                        .collect();
                    observed.lock().unwrap().push(live);
                    seen.lock().unwrap().push(format!("once:{text}"));
                    Ok(())
                })?;
                let seen = capture.clone();
                c.on_with_options::<Note>(true, move |text| {
                    seen.lock().unwrap().push(format!("first:{text}"));
                    Ok(())
                })?;
                c.on::<Check>(|_| Ok(None))?;
                c.on::<Check>(|_| Ok(Some(0)))?;
                c.on::<Check>(|_| Ok(Some(7)))?;
                c.on::<Vote>(|_| Box::pin(async { Ok(Some(String::new())) }))?;
                c.on::<Vote>(|_| Box::pin(async { Ok(Some("later".into())) }))?;
                c.on::<Wrap>(|step| {
                    if step.payload == "stop" {
                        Ok(12)
                    } else {
                        Ok(10 + step.next()?)
                    }
                })?;
                c.on::<Wrap>(|step| Ok(20 + step.next()?))?;
                c.on::<AsyncWrap>(|step| {
                    Box::pin(async move {
                        if step.payload == "stop" {
                            Ok(12)
                        } else {
                            Ok(10 + step.next().await?)
                        }
                    })
                })?;
                let end = capture.clone();
                c.effect(move || {
                    Ok(move || {
                        end.lock().unwrap().push("cleanup".into());
                        Ok(())
                    })
                })?;
                Ok(())
            })?;
            Ok(())
        },
    )?;
    let kernel = builder.build();
    let mut samples = Vec::new();
    for (provider, input) in [
        (None, "missing"),
        (Some("v1"), "ok"),
        (Some("v1"), "stop"),
        (None, "removed"),
        (Some("v2"), "back"),
    ] {
        let mut ids = vec!["driver", "observer", "reader"];
        ids.extend(provider);
        kernel.set_target("app", Target::from_ids(&ids))?;
        assert_eq!(kernel.collect_retired(Duration::from_secs(1)).pending, 0);
        if input == "stop" {
            // Same registration, new value. An index must not cache Store("v1").
            kernel
                .service::<MemoryService>("app")
                .ok_or("missing memory")?
                .call(|_, ctx| ctx.set::<MemoryService>(Box::new(Store("updated"))))??;
        }
        let handle = kernel
            .service::<ProbeService>("app")
            .ok_or("missing driver")?;
        samples.push(ProbeService::bind(&handle).snapshot(input.into()).await?);
    }
    kernel.set_target("app", Target::default())?;
    assert_eq!(kernel.collect_retired(Duration::from_secs(1)).pending, 0);
    println!(
        "{}",
        json!({"samples":samples,"log":&*log.lock().unwrap(),"reads":&*reads.lock().unwrap(),
               "effects":&*effects.lock().unwrap()})
    );
    Ok(())
}
