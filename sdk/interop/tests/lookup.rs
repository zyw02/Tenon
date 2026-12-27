// One consumer imports a built-in wire contract and a contract supplied
// exclusively by plugins. Neither import requires a discovery grant.
use plugin_contracts::CatalogService;
use plugin_sdk::{Value, prelude::*};

#[path = "../basic/api.rs"]
mod echo;
use echo::EchoService;

#[service(key = "demo.lookup", version = "1.0", accessor = "probe", wire)]
pub trait Probe {
    async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<Value>;
}

#[plugin(
    name = "lookup",
    provide(ProbeService),
    optional(CatalogService, EchoService),
    scheduling = Scheduling { execution: EXECUTION, ..Default::default() }
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ProbeService>(Reader)
}

mod legacy {
    use plugin_contracts::CatalogService;
    use plugin_sdk::compat::Get;
    use plugin_sdk::prelude::*;

    pub fn present(ctx: &Ctx<'_, Call>) -> Result<bool> {
        Ok(ctx.get::<CatalogService>()?.is_some())
    }
}

struct Reader;
impl Probe for Reader {
    async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<Value> {
        if !plugin_sdk::discovery::keys(ctx)?.is_empty() || ctx.get("report")?.is_some() {
            return Err("a service leaked into the caller's scope".into());
        }
        let catalog = ctx.get("catalog")?;
        let old = plugin_sdk::compat::Get::get::<CatalogService>(ctx)?;
        if catalog.is_some() != legacy::present(ctx)? || old.is_some() != catalog.is_some() {
            return Err("legacy lookup diverged".into());
        }
        let label = match (catalog, ctx.get(CatalogService)?) {
            (Some(service), Some(client)) => {
                let value = service.call("getLabel", Value::from(42)).await?;
                if value != client.get_label(42).await?
                    || service.describe().await?["methods"]["getLabel"] != 1
                    || service.call("get_label", Value::from(42)).await.is_ok()
                {
                    return Err("catalog method mapping diverged".into());
                }
                value
            }
            (None, None) => Value::Null,
            _ => return Err("catalog binding diverged".into()),
        };
        let echo = match (ctx.get("example.echo")?, ctx.get(EchoService)?) {
            (Some(service), Some(client)) => {
                let value = service.call("send", Value::from("typed")).await?;
                if value != client.send("typed".to_owned()).await?
                    || service.describe().await?["key"] != "example.echo"
                {
                    return Err("echo invocation diverged".into());
                }
                value
            }
            (None, None) => Value::Null,
            _ => return Err("echo binding diverged".into()),
        };
        Ok(Value::Array(vec![label, echo]))
    }
}
