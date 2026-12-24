extern crate plugin_abi as plugin_sdk;
include!("scheduled_service.rs");

struct Replica(usize);

#[plugin(
    name="scheduled",
    provide(SlotsService,StatusService),
    inject(GateService),
    observes(Pulse),
    scheduling=Scheduling {
        concurrency: Concurrency::Limited(std::num::NonZeroUsize::new(8).unwrap()),
        replication: Replication::Stateless,
        execution: Execution::Async,
    }
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let reject = ctx.config_text() == "reject-third";
    ctx.provide_factory::<SlotsService>(None, move |index| {
        if reject && index == 2 {
            return Err("third replica rejected".into());
        }
        Ok(Replica(index).into())
    })?;
    ctx.provide_factory::<StatusService>(None, |index| Ok(Replica(index).into()))
}
impl Slots for Replica {
    async fn run(&self, ctx: &Ctx<'_, Call>, task: u64) -> Result<String> {
        if self.0 != ctx.replica() {
            return Err("misrouted".into());
        }
        ctx.gate().wait(task).await?;
        Ok(self.0.to_string())
    }
}
impl Status for Replica {
    async fn instance(&self) -> Result<String> {
        Ok(self.0.to_string())
    }
}
