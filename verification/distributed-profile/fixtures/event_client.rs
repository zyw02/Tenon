//! Access a peer's event probe as an ordinary, explicitly granted service.
use plugin_sdk::{
    prelude::*,
    routing::{InstanceId, Snapshot},
};

#[service(key = "probe.local", accessor = "probe", version = "1.0", wire)]
trait Probe {
    async fn send(&self, ctx: &Ctx<'_, Call>, target: u64) -> Result<Vec<u64>>;
    async fn counts(&self) -> Result<Vec<u64>>;
}

#[service(key = "probe.client", accessor = "event_client", version = "1.0", wire)]
trait EventClient {
    async fn view(&self, ctx: &Ctx<'_, Call>) -> Result<Snapshot>;
    async fn counts(&self, ctx: &Ctx<'_, Call>, instance: InstanceId) -> Result<Vec<u64>>;
}

struct Client;
impl EventClient for Client {
    async fn view(&self, ctx: &Ctx<'_, Call>) -> Result<Snapshot> {
        ctx.instances("counts").await
    }

    async fn counts(&self, ctx: &Ctx<'_, Call>, instance: InstanceId) -> Result<Vec<u64>> {
        ctx.at::<ProbeService>("counts", &instance)?.counts().await
    }
}

#[plugin(
    name = "event-client",
    provide(EventClientService),
    inject_named(ProbeService, "counts")
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<EventClientService>(Client)
}
