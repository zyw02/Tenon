//! The SDK constructs only the local service. The product sets the count.
use plugin_sdk::prelude::*;

#[service(key = "worker", version = "1.0", wire)]
pub trait Worker {
    async fn index(&self, ctx: &Ctx<'_, Call>) -> Result<u64>;
}

struct Replica(usize);
impl Worker for Replica {
    async fn index(&self, ctx: &Ctx<'_, Call>) -> Result<u64> {
        if ctx.replica() != self.0 {
            return Err("wrong replica".into());
        }
        Ok(self.0 as u64)
    }
}

#[plugin(
    name = "workers",
    provide(WorkerService),
    scheduling = Scheduling {
        concurrency: Concurrency::Single,
        replication: Replication::Stateless,
        execution: Execution::Async,
    }
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide_factory::<WorkerService>(None, |index| Ok(Replica(index).into()))
}
