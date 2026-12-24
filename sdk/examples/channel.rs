//! Build with --features wire. A single-threaded host loads the two
//! independent declarations, mounts real handlers, then issues a burst.
use plugin_sdk::{
    host::{self, Target},
    policy,
    prelude::*,
};
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio::sync::Semaphore;

#[service(key = "text.normalize", version = "1.0", accessor = "text_normalizer")]
trait TextNormalizer {
    async fn run(&self, text: String) -> Result<String>;
}

struct Normalizer(Arc<Semaphore>);
impl TextNormalizer for Normalizer {
    async fn run(&self, text: String) -> Result<String> {
        self.0.acquire().await?.forget();
        Ok(text.trim().to_string())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let metadata: serde_json::Value = serde_json::from_str(include_str!(
        "../../docs/ctx-sdk/examples/replicated-plugin.json"
    ))?;
    let product = serde_json::from_str(include_str!(
        "../../docs/ctx-sdk/examples/product-scheduling.json"
    ))?;
    let declaration = policy::plugin(metadata.get("scheduling"))?;
    let limits = policy::product(&product)?;
    let mut builder = host::builder();
    builder.service_channel("text-normalizer", limits);
    let gate = Arc::new(Semaphore::new(0));
    let release = gate.clone();
    let manifest = Manifest::new("text-normalizer")
        .provide::<TextNormalizerService>(0)
        .scheduling(declaration);
    // This example deliberately holds replies so the queue is observable.
    // The service uses no kernel-specific scheduler or explicit task group.
    host::register(&mut builder, manifest, move |ctx| {
        let gate = gate.clone();
        ctx.provide_factory::<TextNormalizerService>(None, move |_| {
            Ok(Normalizer(gate.clone()).into())
        })
    })?;
    let kernel = builder.build();
    kernel.set_target("app", Target::from_ids(&["text-normalizer"]))?;
    let handle = Arc::new(
        kernel
            .service::<TextNormalizerService>("app")
            .ok_or("not mounted")?,
    );
    handle
        .resize_replicas(NonZeroUsize::new(2).unwrap())
        .await?;
    let mut calls = tokio::task::JoinSet::new();
    for id in 0..4 {
        let h = handle.clone();
        calls.spawn(async move {
            let result = TextNormalizerService::bind(&h)
                .run(format!(" {id} "))
                .await?;
            Ok::<_, plugin_sdk::ComponentError>(result == id.to_string())
        });
    }
    let observed = tokio::time::timeout(std::time::Duration::from_millis(400), async {
        loop {
            let load = handle.load()?.ok_or("no service channel")?;
            if load.running + load.queued == 4 {
                break Ok::<_, plugin_sdk::ComponentError>(load);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert_eq!((observed.running, observed.queued), (2, 2));
    println!(
        "replicas={} running={} queued={}",
        observed.ready_replicas, observed.running, observed.queued
    );
    release.add_permits(4);
    while let Some(result) = calls.join_next().await {
        assert!(result??);
    }
    handle.resize_replicas(NonZeroUsize::MIN).await?;
    let end = handle.load()?.ok_or("no service channel")?;
    assert_eq!((end.running, end.queued, end.queued_bytes), (0, 0, 0));
    println!(
        "completed=4 replicas={} running={} queued={}",
        end.ready_replicas, end.running, end.queued
    );
    Ok(())
}
