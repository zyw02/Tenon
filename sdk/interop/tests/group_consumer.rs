#[cfg(test)]
use super::group_provider::api;
use plugin_sdk::prelude::*;
#[cfg(not(test))]
#[path = "group_api.rs"]
mod api;
use api::FormatService;

#[service(key = "pipeline", version = "1.0", wire)]
pub trait Pipeline {
    async fn render(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}
struct Reader;
impl Pipeline for Reader {
    async fn render(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        assert!(ctx.get_group::<FormatService>("missing").is_err());
        assert!(ctx.get_named::<FormatService>("steps").is_err());
        assert!(ctx.get_named::<FormatService>("b").is_err());
        assert!(ctx.get("format#b")?.is_none());
        #[cfg(not(test))]
        {
            let local = ctx.isolate::<FormatService>(None);
            if local.get_named::<FormatService>("a")?.is_some()
                || !local.get_group::<FormatService>("steps")?.is_empty()
                || local.get(FormatService)?.is_some()
                || local.get_named::<FormatService>("b").is_ok()
                || local.get_group::<FormatService>("missing").is_ok()
            {
                return Err("unexpected isolated route during a call".into());
            }
        }
        let primary = ctx
            .get_named::<FormatService>("a")?
            .ok_or("missing primary")?;
        let mut text = primary.suffix().await? + "/";
        for member in ctx.get_group::<FormatService>("steps")? {
            text.push_str(&member.suffix().await?);
        }
        Ok(text)
    }
}
#[plugin(
    name = "pipeline",
    provide(PipelineService),
    inject_named(FormatService, "a"),
    uses_group(FormatService, "steps")
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let size = ctx.get_group::<FormatService>("steps")?.len();
    // An image's startup port holds the outer named grants. A fresh
    // isolation must hide both the primary and all ordered group members.
    #[cfg(not(test))]
    {
        let primary = ctx.get_named::<FormatService>("a")?.ok_or("no primary")?;
        assert_eq!(primary.suffix().await?, "A");
        for step in ctx.get_group::<FormatService>("steps")? {
            assert!(matches!(step.suffix().await?.as_str(), "A" | "B"));
        }
        let mut local = ctx.isolate::<FormatService>(None);
        if let Some(outer) = local.get_named::<FormatService>("a")? {
            return Err(format!(
                "isolated primary leaked {:?}",
                outer.suffix().await
            ));
        }
        if let Some(outer) = local.get_group::<FormatService>("steps")?.first() {
            return Err(format!("isolated group leaked {:?}", outer.suffix().await));
        }
        local.plugin(|child| {
            if child.get_named::<FormatService>("a")?.is_some()
                || !child.get_group::<FormatService>("steps")?.is_empty()
                || child.get(FormatService)?.is_some()
            {
                return Err("isolated child inherited an outer route".into());
            }
            Ok(())
        })?;
    }
    ctx.defer_async(move |cleanup| {
        Box::pin(async move {
            let primary = cleanup
                .get_named::<FormatService>("a")?
                .ok_or("missing original primary")?;
            assert_eq!(primary.suffix().await?, "A");
            let group = cleanup.get_group::<FormatService>("steps")?;
            assert_eq!(group.len(), size);
            for step in group {
                assert!(matches!(step.suffix().await?.as_str(), "A" | "B"));
            }
            Ok(())
        })
    });
    ctx.provide::<PipelineService>(Reader)
}
