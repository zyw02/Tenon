extern crate plugin_abi as plugin_sdk;
include!("event_contracts.rs");
include!("incremental_gate.rs");

#[plugin(
    name = "late-emitter",
    provide(PortService),
    inject(GateService),
    observes(Record),
    emits(Audit, Record, Notify, Before, Decide, Check, Around)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<PortService>(Emitter)
}

struct Emitter;
impl Port for Emitter {
    async fn attempt(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        // Audit, Notify and Record must not alias one another, even though
        // two of them share a mode and all three have the same payload type.
        if ctx.subscribe::<Audit>().is_ok() {
            return Err("emit grant allowed subscription".into());
        }
        ctx.emit::<Audit>(&id)?;
        ctx.emit::<Record>(&id)?;
        ctx.parallel::<Notify>(&id).await?;
        let mut reader = ctx.subscribe::<Record>()?;
        let sequence = ctx.publish::<Record>(id)?;
        let message = reader
            .wait_async()
            .await?
            .messages
            .pop()
            .ok_or("missing message")?;
        if *message.payload != id || message.sequence != sequence {
            return Err("wrong topic history".into());
        }
        let phase = ctx
            .waterfall_async::<Around>(&id, || {
                Box::pin(async {
                    ctx.get::<GateService>()?
                        .ok_or("missing gate")?
                        .wait(id)
                        .await?;
                    Ok("terminal".into())
                })
            })
            .await?;
        let sync = ctx.waterfall::<Check>(&id, || Ok("sync".into()))?;
        let bail = ctx.bail::<Before>(&id)?.unwrap_or_default();
        let serial = ctx.serial::<Decide>(&id).await?.unwrap_or_default();
        Ok(format!("{phase}|{sync}|{bail}|{serial}"))
    }
}
