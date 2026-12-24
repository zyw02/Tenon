extern crate plugin_abi as plugin_sdk;
include!("event_contracts.rs");

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
const VERSION: &str = env!("VERSION");

#[plugin(
    name = "bridge",
    provide(PortService),
    observes(Audit, Record),
    emits(Audit, Record, Notify, Before, Decide, Check, Around),
    hook_phase(Around, "around"),
    hooks(Check)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let pending = ctx.on::<Audit>(|_| Err("disposed before commit".into()))?;
    if !pending.dispose() || pending.dispose() {
        return Err("not idempotent".into());
    }
    let mut log = Vec::new();
    let count = Arc::new(AtomicUsize::new(0));
    let audit = count.clone();
    log.push(ctx.on::<Audit>(move |_| {
        audit.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })?);
    let global = count.clone();
    ctx.on_global::<Audit>(move |_| {
        global.fetch_add(10, Ordering::Relaxed);
        Ok(())
    })?;
    let extra = count.clone();
    ctx.once_with_ctx::<Audit>(move |c, id| {
        if c.receiver::<u64>() != Some(id) || c.component() != "bridge" {
            return Err("missing receiver".into());
        }
        extra.fetch_add(100, Ordering::Relaxed);
        Ok(())
    })?;
    ctx.on::<Check>(|step| {
        if *step.payload == 11 {
            return Ok("no".into());
        }
        if *step.payload == 77 {
            return Err("hook rejected".into());
        }
        if *step.payload == 78 {
            panic!("hook panic")
        }
        let reply = step.next()?;
        if *step.payload == 12 {
            return step.next();
        }
        Ok(format!("{VERSION}:{reply}"))
    })?;
    ctx.on::<Around>(|step| {
        Box::pin(async move {
            if *step.payload == 11 {
                return Ok("no".into());
            }
            let reply = step.next().await?;
            if *step.payload == 12 {
                return step.next().await;
            }
            if *step.payload == 13 {
                return Err("rejected after next".into());
            }
            Ok(format!("{VERSION}:{reply}"))
        })
    })?;
    if ctx.config() == "fail" {
        return Err("after on".into());
    }
    ctx.provide::<PortService>(Image {
        listeners: log,
        count,
        fiber: Mutex::new(None),
    })
}

struct Image {
    listeners: Vec<plugin_sdk::ListenerDisposer>,
    count: Arc<AtomicUsize>,
    fiber: Mutex<Option<plugin_sdk::Fiber>>,
}
impl Port for Image {
    async fn attempt(&self, c: &Ctx<'_, Call>, id: u64) -> Result<String> {
        match id {
            1 => {
                c.filter(|_| false).emit::<Audit>(&id)?;
            }
            2 => {
                c.with_receiver(id).emit::<Audit>(&id)?;
            }
            3 => {
                let saved = c.events().dispatch::<Audit>()?;
                if !self.listeners[0].dispose() || self.listeners[0].dispose() {
                    return Err("listener not idempotent".into());
                }
                for handler in saved {
                    if handler.component() != "bridge" {
                        return Err("wrong subscriber".into());
                    }
                    handler.emit(&id)?;
                }
            }
            4 => {
                let count = self.count.clone();
                let f = c
                    .on::<Audit>(move |_| {
                        count.fetch_add(1000, Ordering::Relaxed);
                        Ok(())
                    })
                    .await?;
                *self.fiber.lock().unwrap() = Some(f);
            }
            5 => {
                let f = self.fiber.lock().unwrap().take().ok_or("missing fiber")?;
                if !f.dispose_async().await? || f.dispose()? {
                    return Err("fiber not idempotent".into());
                }
            }
            6 => {
                if c.emit::<Secret>(&7).is_ok() || c.on::<Secret>(|_| Ok(())).await.is_ok() {
                    return Err("undeclared event accepted".into());
                }
            }
            7 => {
                let mut reader = c.subscribe::<Record>()?;
                let seq = c.publish::<Record>(id)?;
                let batch = reader.wait_async().await?;
                if batch.lagged
                    || batch.messages.len() != 1
                    || batch.messages[0].sequence != seq
                    || *batch.messages[0].payload != id
                    || !reader.poll()?.messages.is_empty()
                {
                    return Err("mailbox mismatch".into());
                }
            }
            8 => {
                let via = c.with_receiver(id);
                let saved = via.events().dispatch::<Before>()?;
                if saved.len() != 2 || saved[0].bail(&id)?.is_some() {
                    return Err("unexpected prepended callback".into());
                }
                let b = saved[1].bail(&id)?.ok_or("missing bail")?;
                let s = via.events().dispatch::<Decide>()?[0]
                    .serial(&id)
                    .await?
                    .ok_or("missing serial")?;
                via.events().dispatch::<Notify>()?[0].parallel(&id).await?;
                let x =
                    via.events().dispatch::<Check>()?[0].waterfall(&id, || Ok("sync".into()))?;
                let y = via.events().dispatch::<Around>()?[0]
                    .waterfall_async(&id, || Box::pin(async { Ok("async".into()) }))
                    .await?;
                return Ok(format!("{b}:{s}:{x}:{y}"));
            }
            9 => {
                return Ok(c.bail::<Before>(&id)?.ok_or("missing first reply")?);
            }
            10 => {
                return c
                    .waterfall_async::<Around>(&id, || Box::pin(async { Ok("nested".into()) }))
                    .await;
            }
            _ => return Ok(VERSION.to_owned()),
        }
        Ok(format!("{VERSION}/{}", self.count.load(Ordering::Relaxed)))
    }
}
