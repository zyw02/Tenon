extern crate plugin_abi as plugin_sdk;
include!("event_contracts.rs");

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
const VERSION: &str = env!("VERSION");

// A direct publish inside #[plugin] would infer emits(Audit) and defeat this probe.
fn check_observe_only(ctx: &Ctx<'_, Call>, id: u64) -> Result<()> {
    if ctx.publish::<Audit>(id).is_ok() {
        return Err("observe grant allowed publication".into());
    }
    Ok(())
}

#[plugin(
    name = "late-listener",
    observes(Audit, Notify),
    hook_phase(Around, "around"),
    hooks(Check, Before, Decide)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let audit = Arc::new(AtomicUsize::new(0));
    let seen = audit.clone();
    ctx.on_with_ctx::<Audit>(move |ctx, id| {
        check_observe_only(ctx, *id)?;
        seen.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })?;
    let parallel = Arc::new(AtomicUsize::new(0));
    let seen = parallel.clone();
    ctx.on::<Notify>(move |_| {
        let seen = seen.clone();
        Box::pin(async move {
            seen.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    })?;
    ctx.on::<Around>(|step| {
        Box::pin(async move { Ok(format!("{VERSION}:{}", step.next().await?)) })
    })?;
    ctx.on::<Check>(|step| Ok(format!("{VERSION}:{}", step.next()?)))?;
    ctx.on::<Before>(move |_| Ok(Some(format!("audit:{}", audit.load(Ordering::Relaxed)))))?;
    ctx.on::<Decide>(move |_| {
        let count = parallel.load(Ordering::Relaxed);
        Box::pin(async move { Ok(Some(format!("parallel:{count}"))) })
    })?;
    if ctx.config() == "fail" {
        return Err("reject candidate after registering listeners".into());
    }
    Ok(())
}
