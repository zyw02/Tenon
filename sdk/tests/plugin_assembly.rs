//! Test the public API as another crate would use it. No kernel internals.
use plugin_sdk::{
    Contract,
    host::{self, PluginBatch, Target},
    prelude::*,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[service(key = "catalog", version = "1.2", rename_all = "camelCase")]
trait Catalog {
    #[method(scoped_mixin = "label")]
    fn get_label(&self) -> Result<String>;
    #[method(name = "getID", scoped_mixin = "identify")]
    async fn get_id(&self) -> Result<u32>;
}
struct Provider;
impl Catalog for Provider {
    fn get_label(&self) -> Result<String> {
        Ok("label".into())
    }
    async fn get_id(&self) -> Result<u32> {
        Ok(7)
    }
}

#[service(key = "output", version = "1.0")]
trait Output {
    fn query(&self, c: &Ctx<'_, Call>) -> Result<String>;
    async fn alias(&self, c: &Ctx<'_, Call>) -> Result<String>;
}
mod consumer {
    use super::*;
    struct Reader;
    impl Output for Reader {
        fn query(&self, c: &Ctx<'_, Call>) -> Result<String> {
            c.catalog().get_label()
        }
        async fn alias(&self, c: &Ctx<'_, Call>) -> Result<String> {
            Ok(format!("{}-{}", c.label()?, c.identify().await?))
        }
    }
    #[plugin(name = "consumer", inject(CatalogService), provide(OutputService))]
    pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
        ctx.provide::<OutputService>(Reader)
    }
}

mod ordinary {
    use super::*;
    #[plugin(name = "ordinary", provide(CatalogService))]
    pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
        tokio::task::yield_now().await;
        ctx.provide::<CatalogService>(Provider)
    }
}

#[tokio::test]
async fn late_plugin_from_same_declaration_respects_selection_and_owns_shortcuts() -> Result<()> {
    assert_eq!(CatalogService::METHODS, &["getLabel", "getID"]);
    assert_eq!(CatalogService::SCOPED_MIXINS, &["label", "identify"]);
    let mut builder = host::builder();
    consumer::register(&mut builder)?;
    let kernel = builder.build();
    let target = || Target::from_ids(&["consumer", "extended"]);
    let original = kernel.set_target("s", target())?;
    assert!(original.unregistered.iter().any(|v| v == "extended"));
    kernel.set_target("other", Target::from_ids(&["consumer"]))?;
    let aliases = Arc::new(Mutex::new(Vec::new()));
    let copy = aliases.clone();
    let mut batch = PluginBatch::new();
    host::register(
        &mut batch,
        Manifest::new("extended").provide::<CatalogService>(2),
        move |c| {
            assert!(c.mixin::<CatalogService>(Provider, &["unknown"]).is_err());
            assert!(
                c.mixin::<CatalogService>(Provider, &["label", "label"])
                    .is_err()
            );
            let m = c.mixin::<CatalogService>(Provider, &["label", "identify"])?;
            copy.lock().unwrap().push(m);
            Ok(())
        },
    )?;
    batch.install(&kernel)?;
    assert!(kernel.service::<OutputService>("other").is_none());
    let old = kernel.service::<OutputService>("s").unwrap();
    assert_eq!(OutputService::bind(&old).alias().await?, "label-7");
    assert!(aliases.lock().unwrap()[0].dispose());
    assert!(!aliases.lock().unwrap()[0].dispose());
    assert!(OutputService::bind(&old).alias().await.is_err());
    assert_eq!(OutputService::bind(&old).query()?, "label");
    let mut additional = PluginBatch::new();
    ordinary::register(&mut additional)?;
    additional.install_async(&kernel).await?;
    assert_eq!(OutputService::bind(&old).query()?, "label");
    kernel
        .set_target_async("s", Target::from_ids(&["consumer", "ordinary"]))
        .await?;
    assert!(OutputService::bind(&old).query().is_err());
    let next = kernel.service::<OutputService>("s").unwrap();
    assert!(OutputService::bind(&next).alias().await.is_err());
    assert_eq!(OutputService::bind(&next).query()?, "label");
    kernel.set_target_async("s", target()).await?;
    let reloaded = kernel.service::<OutputService>("s").unwrap();
    assert!(!aliases.lock().unwrap()[0].dispose());
    assert_eq!(OutputService::bind(&reloaded).alias().await?, "label-7");
    kernel.set_target("s", Target::default())?;
    assert_eq!(kernel.collect_retired(Duration::from_secs(2)).pending, 0);
    assert!(!aliases.lock().unwrap()[1].dispose());
    Ok(())
}

#[test]
fn no_unguarded_install_or_partial_duplicate_batch() -> Result<()> {
    let bare = host::KernelBuilder::new().build();
    let mut batch = PluginBatch::new();
    consumer::register(&mut batch)?;
    assert!(batch.install(&bare).is_err());
    let mut builder = host::builder();
    consumer::register(&mut builder)?;
    let kernel = builder.build();
    let mut duplicate = PluginBatch::new();
    ordinary::register(&mut duplicate)?;
    consumer::register(&mut duplicate)?;
    assert!(duplicate.install(&kernel).is_err());
    let report = kernel.set_target("s", Target::from_ids(&["ordinary", "consumer"]))?;
    assert!(report.unregistered.iter().any(|v| v == "ordinary"));
    Ok(())
}

#[test]
fn failed_selection_does_not_publish_candidate_or_retire_working_provider() -> Result<()> {
    let mut builder = host::builder();
    consumer::register(&mut builder)?;
    host::register(
        &mut builder,
        Manifest::new("good").provide::<CatalogService>(2),
        |c| c.provide::<CatalogService>(Provider),
    )?;
    let kernel = builder.build();
    kernel.set_target("s", Target::from_ids(&["good", "consumer"]))?;
    let old = kernel.service::<OutputService>("s").unwrap();
    let mut batch = PluginBatch::new();
    host::register(
        &mut batch,
        Manifest::new("bad").provide::<CatalogService>(2),
        |_| Err("failed self-check".into()),
    )?;
    batch.install(&kernel)?;
    assert!(
        kernel
            .set_target("s", Target::from_ids(&["bad", "consumer"]))
            .is_err()
    );
    assert_eq!(OutputService::bind(&old).query()?, "label");
    Ok(())
}
