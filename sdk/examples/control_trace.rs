//! Trace local config updates through a live event listener.
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
#[event(topic="sample",version="1.0",dispatch="emit",payload=())]
struct Sample;
#[service(key = "probe", version = "1.0")]
trait Probe {
    fn sample(&self, c: &Ctx<'_, Call>) -> Result<()>;
}
struct Driver;
impl Probe for Driver {
    fn sample(&self, c: &Ctx<'_, Call>) -> Result<()> {
        c.emit::<Sample>(&())?;
        Ok(())
    }
}
#[derive(Default)]
struct Log {
    starts: Vec<u32>,
    stops: Vec<u32>,
    observed: Vec<u32>,
    commits: Vec<u32>,
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut builder = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let trace = Arc::new(Mutex::new(Log::default()));
    let (shared, log) = (saved.clone(), trace.clone());
    host::register(
        &mut builder,
        Manifest::new("probe")
            .provide::<ProbeService>(0)
            .emits::<Sample>(),
        |c| c.provide::<ProbeService>(Driver),
    )?;
    host::register(
        &mut builder,
        Manifest::new("observer").observes::<Sample>(),
        move |ctx| {
            let (listener, store) = (log.clone(), log.clone());
            let config = PluginConfig::new(1u32)
                .on_update(|_, new| {
                    Ok(if *new == 2 {
                        Update::Accept
                    } else {
                        Update::Restart
                    })
                })
                .on_commit(move |n| {
                    store.lock().unwrap().commits.push(*n);
                    Ok(())
                });
            *shared.lock().unwrap() = Some(ctx.plugin_configured(config, move |c, n| {
                let n = *n;
                assert_eq!(c.config::<u32>().as_deref(), Some(&n));
                listener.lock().unwrap().starts.push(n);
                let (event, stop) = (listener.clone(), listener.clone());
                c.on_with_ctx::<Sample>(move |ctx, _| {
                    let value = ctx.config::<u32>().ok_or("no live config")?;
                    event.lock().unwrap().observed.push(*value);
                    Ok(())
                })?;
                c.defer(move |_| {
                    stop.lock().unwrap().stops.push(n);
                    Ok(())
                });
                Ok(())
            })?);
            Ok(())
        },
    )?;
    let kernel = builder.build();
    kernel.set_target("trace", Target::from_ids(&["probe", "observer"]))?;
    let fiber = saved.lock().unwrap().take().unwrap();
    let mut states = Vec::new();
    let mut sample = || -> Result<()> {
        states.push(fiber.state() as u8);
        ProbeService::bind(
            &kernel
                .service::<ProbeService>("trace")
                .ok_or("missing probe")?,
        )
        .sample()
    };
    sample()?;
    fiber.update(2u32).await?;
    sample()?;
    fiber.update_with(3u32, true).await?;
    sample()?;
    fiber.restart().await?;
    sample()?;
    fiber.dispose_async().await?;
    sample()?;
    let log = trace.lock().unwrap();
    println!(
        "{}",
        json!({"starts":log.starts,"stops":log.stops,"observed":log.observed,"commits":log.commits,"states":states})
    );
    Ok(())
}
