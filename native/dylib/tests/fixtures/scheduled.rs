extern crate plugin_abi as plugin_sdk;

include!("scheduled_service.rs");

use std::num::NonZeroUsize;
use std::sync::Arc;

const REPLICATION: Replication = if cfg!(replicated) {
    Replication::Stateless
} else if cfg!(keyed) {
    Replication::Keyed
} else {
    Replication::Singleton
};

const POLICY: Scheduling = Scheduling {
    concurrency: Concurrency::Limited(NonZeroUsize::new(8).unwrap()),
    replication: REPLICATION,
    execution: Execution::Async,
};

#[cfg_attr(hooked, plugin(name = "scheduled", provide(SlotsService, StatusService),
    inject(GateService), observes(Pulse), scheduling = POLICY))]
#[cfg_attr(not(hooked), plugin(name = "scheduled", provide(SlotsService, StatusService),
    inject(GateService), scheduling = POLICY))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    if ctx.config() == "reject" {
        return Err("deliberate setup failure".into());
    }
    #[cfg(hooked)]
    ctx.on::<Pulse>(|_| Ok(()))?;
    let state = Arc::new(0_u8);
    ctx.provide::<SlotsService>(Worker(state.clone()))?;
    ctx.provide::<StatusService>(Worker(state))
}

struct Worker(Arc<u8>);
impl Worker {
    fn id(&self) -> String {
        format!("{}:{:p}", env!("VERSION"), Arc::as_ptr(&self.0))
    }
}
impl Slots for Worker {
    async fn run(&self, ctx: &Ctx<'_, Call>, task: u64) -> Result<String> {
        ctx.gate().wait(task).await?;
        Ok(format!("{task}:{}", self.id()))
    }
}
impl Status for Worker {
    async fn instance(&self) -> Result<String> {
        Ok(self.id())
    }
}
