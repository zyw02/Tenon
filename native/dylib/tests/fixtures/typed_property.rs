extern crate plugin_abi as plugin_sdk;

use plugin_sdk::prelude::*;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

#[accessor(key = "counter", version = "1.0", value = u32, writable)]
pub struct Counter;

#[accessor(key = "fixed", version = "1.0", value = u32)]
pub struct Fixed;

#[accessor(key = "shadow", version = "1.0", value = u32, writable)]
pub struct Shadow;

#[service(key = "editor", version = "1.0", wire)]
pub trait Editor {
    async fn edit(&self, ctx: &Ctx<'_, Call>) -> Result<()>;
}

fn writable() -> Accessor<u32> {
    let value = Arc::new(AtomicU32::new(7));
    let read = value.clone();
    Accessor::new(move |_| Ok(read.load(Ordering::Relaxed))).with_set(move |_, next| {
        value.store(next, Ordering::Relaxed);
        Ok(())
    })
}

fn readonly() -> Accessor<u32> {
    Accessor::new(|_| Ok(99))
}

fn rejected<T>(result: Result<T>) -> StartResult {
    match result {
        Err(reason) if reason == "accessor setter and declared write access differ" => Ok(()),
        Err(reason) => Err(reason),
        Ok(_) => Err("accepted a property with the wrong setter".into()),
    }
}

struct Edits(Provision<Counter>);
impl Editor for Edits {
    async fn edit(&self, ctx: &Ctx<'_, Call>) -> Result<()> {
        rejected(self.0.set(readonly()).await)?;
        rejected(ctx.set::<Counter>(readonly()))?;
        rejected(ctx.set_named::<Counter>("backup", readonly()))?;
        rejected(ctx.set::<Fixed>(writable()))?;
        Ok(())
    }
}

#[plugin(
    name = "property",
    provide(Counter, Fixed),
    provide_named(Counter, "backup"),
    optional(Shadow)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    rejected(ctx.provide::<Counter>(readonly()))?;
    rejected(ctx.provide_factory::<Counter>(None, |_| Ok(readonly())))?;
    rejected(ctx.provide_checked::<Counter>(readonly(), || true))?;
    rejected(ctx.provide_with_handle::<Counter>(readonly()))?;
    rejected(ctx.provide_named_with_handle::<Counter>("backup", readonly()))?;
    rejected(ctx.provide_named::<Counter>("backup", readonly()))?;
    rejected(ctx.provide::<Fixed>(writable()))?;
    ctx.provide::<Fixed>(readonly())?;
    rejected(ctx.set::<Fixed>(writable()))?;
    ctx.provide_named::<Counter>("backup", writable())?;
    rejected(ctx.set_named::<Counter>("backup", readonly()))?;

    let counter = if ctx.config() == "invalid" {
        readonly()
    } else {
        writable()
    };
    let handle = ctx.provide_with_handle::<Counter>(counter)?;
    // The alias remains private, but the editor is a public scoped service.
    use self::Shadow as Hidden;
    let mut local = ctx.isolate::<Hidden>(None);
    rejected(local.provide::<Shadow>(readonly()))?;
    local.provide::<Shadow>(writable())?;
    rejected(local.set::<Shadow>(readonly()))?;
    local.provide::<EditorService>(Edits(handle))
}
