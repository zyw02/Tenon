//! No dependency on the provider. The entire definition can be supplied later.
use plugin_sdk::prelude::*;
#[service(key = "memory", version = "1.0", wire)]
pub trait Memory {
    async fn search(&self, query: String) -> Result<String>;
}
#[service(key = "summary", version = "1.0", wire)]
pub trait Summary {
    async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}
struct Cached(String);
// No prelude in this module. This also tests the explicit Get import.
mod consumer {
    use super::{Cached, MemoryService, Summary};
    use plugin_sdk::{Call, Ctx, Get, Result};

    impl Summary for Cached {
        async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
            let typed = ctx
                .get(MemoryService)?
                .ok_or("missing typed call binding")?;
            let named = ctx.get("memory")?.ok_or("missing wire call binding")?;
            let project = typed.search("project".to_owned()).await?;
            let result = named.call("search", "project".into()).await?;
            assert_eq!(result, project);
            Ok(self.0.clone())
        }
    }
}
fn mark(text: &str, record: &str) -> StartResult {
    if let Some((_, path)) = text.split_once('|') {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        writeln!(file, "{record}").map_err(|e| e.to_string())?;
    }
    Ok(())
}
#[plugin(name = "summary", inject(MemoryService), provide(SummaryService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let project = ctx.memory().search("project".to_owned()).await?;
    let version = ctx
        .get(MemoryService)?
        .ok_or("memory missing")?
        .search("release".to_owned())
        .await?;
    let dynamic = ctx.get("memory")?.ok_or("memory missing by name")?;
    let named = dynamic.call("search", "project".into()).await?;
    assert_eq!(named, project);
    assert!(ctx.get("unrelated")?.is_none());
    let recording = ctx.config_text();
    if recording.starts_with("decline") {
        ctx.defer_async(move |undo| {
            Box::pin(async move {
                assert!(undo.get(MemoryService)?.is_none());
                mark(&recording, "rollback")
            })
        });
        return Err("declined after dependency check".into());
    }
    let sync = recording.clone();
    ctx.defer(move |retiring| {
        assert!(retiring.get(MemoryService)?.is_some());
        mark(&sync, "sync")
    });
    ctx.defer_async(move |retiring| {
        Box::pin(async move {
            let original = retiring
                .get(MemoryService)?
                .ok_or("lost original dependency")?;
            let title = original.search("project".into()).await?;
            let release = retiring.memory().search("release".into()).await?;
            assert_eq!(title, "AIOS");
            assert_eq!(release, "1.0");
            mark(&recording, &format!("{title}@{release}"))
        })
    });
    ctx.provide::<SummaryService>(Cached(format!("{}@{}", project, version)))
}
