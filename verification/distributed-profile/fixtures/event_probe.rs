//! The same image runs at both ends. No transport or node address is known
//! here. A number in the payload selects the listener that should answer.
use plugin_sdk::prelude::*;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::SeqCst},
};

#[event(topic="probe/notify", version="1.0", dispatch="emit", payload=u64, wire)]
struct Notice;
#[event(topic="probe/private", version="1.0", dispatch="emit", payload=u64, wire)]
struct Local;
#[event(topic="probe/parallel", version="1.0", dispatch="parallel", payload=u64, wire)]
struct ParallelNotice;
#[event(topic="probe/serial", version="1.0", dispatch="serial", payload=u64, result=u64, wire)]
struct SerialChoice;
#[event(topic="probe/bail", version="1.0", dispatch="bail", payload=u64, result=u64, wire)]
struct Immediate;
#[event(topic="probe/wrap", version="1.0", dispatch="waterfall", payload=u64, result=u64, wire)]
struct Wrap;
#[event(topic="probe/around", version="1.0", dispatch="waterfall", asynchronous=true, payload=u64, result=u64, wire)]
struct Around;

#[service(key = "probe.local", accessor = "probe", version = "1.0", wire)]
trait Probe {
    async fn send(&self, ctx: &Ctx<'_, Call>, target: u64) -> Result<Vec<u64>>;
    async fn counts(&self) -> Result<Vec<u64>>;
}
#[derive(Default)]
struct Counts([AtomicU64; 3]);
struct Events(Arc<Counts>);
impl Probe for Events {
    async fn send(&self, ctx: &Ctx<'_, Call>, target: u64) -> Result<Vec<u64>> {
        ctx.emit::<Notice>(&target)?;
        ctx.emit::<Local>(&target)?;
        ctx.parallel::<ParallelNotice>(&target).await?;
        let serial = ctx.serial::<SerialChoice>(&target).await?.unwrap_or(0);
        let immediate = ctx.bail::<Immediate>(&target)?.unwrap_or(0);
        let wrap = ctx.waterfall::<Wrap>(&target, || Ok(10))?;
        let around = ctx
            .waterfall_async::<Around>(&target, || Box::pin(async { Ok(20) }))
            .await?;
        Ok(vec![serial, immediate, wrap, around])
    }
    async fn counts(&self) -> Result<Vec<u64>> {
        Ok(self.0.0.iter().map(|n| n.load(SeqCst)).collect())
    }
}

#[plugin(
    name = "event-probe",
    provide(ProbeService),
    emits(Notice, Local, ParallelNotice, SerialChoice, Immediate, Wrap, Around),
    observes(Notice, Local, ParallelNotice),
    hooks(SerialChoice, Immediate),
    hook_phase(Wrap, "around"),
    hook_phase(Around, "around")
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let me = ctx
        .config_text()
        .parse::<u64>()
        .map_err(|_| "event participant number")?;
    let counts = Arc::new(Counts::default());
    let local = counts.clone();
    ctx.on::<Notice>(move |_| {
        local.0[0].fetch_add(1, SeqCst);
        Ok(())
    })?;
    let local = counts.clone();
    ctx.on::<Local>(move |_| {
        local.0[1].fetch_add(1, SeqCst);
        Ok(())
    })?;
    let local = counts.clone();
    ctx.on::<ParallelNotice>(move |_| {
        let current = local.clone();
        Box::pin(async move {
            current.0[2].fetch_add(1, SeqCst);
            Ok(())
        })
    })?;
    ctx.on::<SerialChoice>(move |n| Box::pin(async move { Ok((*n == me).then_some(100 + me)) }))?;
    ctx.on::<Immediate>(move |n| Ok((*n == me).then_some(200 + me)))?;
    ctx.on::<Wrap>(move |step| {
        let extra = if *step.payload == me { me } else { 0 };
        Ok(step.next()? + extra)
    })?;
    ctx.on::<Around>(move |step| {
        Box::pin(async move {
            let extra = if *step.payload == me { me } else { 0 };
            Ok(step.next().await? + extra)
        })
    })?;
    ctx.provide::<ProbeService>(Events(counts))
}
