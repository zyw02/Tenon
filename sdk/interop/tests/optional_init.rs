//! A replacement may read optional services during apply without a startup edge.
use plugin_sdk::prelude::*;

#[service(key = "memory", version = "1.0", wire)]
pub trait Memory {
    async fn search(&self, query: String) -> Result<String>;
}
#[service(key = "preview", version = "1.0", wire)]
pub trait Preview {
    async fn read(&self) -> Result<String>;
}
struct Cached(String);
impl Preview for Cached {
    async fn read(&self) -> Result<String> {
        Ok(self.0.clone())
    }
}

#[plugin(name = "preview", optional(MemoryService), provide(PreviewService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let current = ctx.get(MemoryService)?;
    let by_name = ctx.get("memory")?;
    let value = match (current, by_name) {
        (Some(client), Some(dynamic)) => {
            let text = client.search("project".into()).await?;
            if dynamic.call("search", "project".into()).await? != text {
                return Err("inconsistent optional input".into());
            }
            text
        }
        (None, None) => "absent".to_owned(),
        _ => return Err("inconsistent optional lookup".into()),
    };
    let mode = ctx.config_text();
    if mode == "reject" {
        return Err(format!("reject after reading {value}").into());
    }
    if let Some(path) = mode.strip_prefix("cleanup:") {
        use std::io::Write;
        let mut sink = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        writeln!(sink, "setup").map_err(|e| e.to_string())?;
        ctx.defer(move |_| {
            writeln!(sink, "cleanup").map_err(|e| e.to_string())?;
            Ok(())
        });
    }
    ctx.provide::<PreviewService>(Cached(value))
}
