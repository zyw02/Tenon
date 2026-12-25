//! One public plugin source for resident and independent-image verification.
use plugin_sdk::prelude::*;
use std::sync::{Arc, Mutex};

#[event(topic="signals/audit", version="1.0", dispatch="emit", payload=u64, wire)]
pub struct Audit;
#[event(topic="signals/record", version="1.0", dispatch="emit", payload=u64, wire)]
pub struct Record;
#[service(key = "signalprobe", version = "1.0", wire)]
pub trait SignalProbe {
    async fn run(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String>;
}

const AUDIT: &str = r#"ctx.on("signals/audit")"#;
const RECORD: &str = r#"ctx.on("signals/record")"#;
fn listeners(effects: Vec<EffectInfo>) -> Vec<String> {
    effects
        .into_iter()
        .map(|e| e.label)
        .filter(|s| s.starts_with("ctx.on("))
        .collect()
}

struct Recorder {
    trace: Arc<Mutex<String>>,
    live: Mutex<Option<Fiber>>,
}

impl SignalProbe for Recorder {
    async fn run(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        let attached = ctx.with_receiver(id);
        match id {
            1 => attached.filter(|_| false).emit::<Audit>(&id)?,
            2 => {
                let handlers = attached.events().dispatch::<Audit>()?;
                assert_eq!(handlers.len(), 2);
                for handler in handlers {
                    assert_eq!(handler.component(), "signals");
                    handler.emit(&id)?;
                }
                assert_eq!(attached.events().dispatch::<Audit>()?.len(), 1);
            }
            3 => {
                let trace = self.trace.clone();
                let fiber = ctx
                    .on_with_options::<Audit>(true, move |_| {
                        trace.lock().unwrap().push('P');
                        Ok(())
                    })
                    .await?;
                assert_eq!(listeners(fiber.get_effects()), [AUDIT]);
                *self.live.lock().unwrap() = Some(fiber);
            }
            5 => {
                let fiber = self
                    .live
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or("no active listener")?;
                assert_eq!(listeners(fiber.get_effects()), [AUDIT]);
                assert!(fiber.dispose_async().await?);
                assert!(fiber.get_effects().is_empty());
                // This call still owns the old routes. The next run (6)
                // must reach only the global listener, in both SDKs.
                attached.emit::<Audit>(&id)?;
                assert_eq!(std::mem::take(&mut *self.trace.lock().unwrap()), "PG");
                assert!(fiber.get_effects().is_empty());
                assert!(!fiber.dispose()?);
            }
            7 => {
                let mut subscription = ctx.subscribe::<Record>()?;
                let seq = ctx.publish::<Record>(id)?;
                let batch = subscription.wait_async().await?;
                assert!(!batch.lagged);
                assert_eq!(batch.messages.len(), 1);
                assert_eq!(batch.messages[0].sequence, seq);
                assert_eq!(*batch.messages[0].payload, id);
                assert!(subscription.poll()?.messages.is_empty());
                return Ok("mailbox".into());
            }
            _ => attached.emit::<Audit>(&id)?,
        }
        Ok(std::mem::take(&mut *self.trace.lock().unwrap()))
    }
}
#[plugin(
    name = "signals",
    provide(SignalProbeService),
    observes(Audit, Record),
    emits(Audit, Record)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    assert!(ctx.get("notDeclared")?.is_none());
    let trace = Arc::new(Mutex::new(String::new()));
    let copy = trace.clone();
    ctx.on_global::<Audit>(move |_| {
        copy.lock().unwrap().push('G');
        Ok(())
    })?;
    let copy = trace.clone();
    ctx.once_with_ctx::<Audit>(move |c, id| {
        assert_eq!(c.receiver::<u64>(), Some(id));
        assert_eq!(listeners(c.get_effects()), [AUDIT]);
        copy.lock().unwrap().push('O');
        Ok(())
    })?;
    let transient = ctx.on::<Record>(|_| Ok(()))?;
    assert_eq!(listeners(ctx.get_effects()), [AUDIT, AUDIT, RECORD]);
    assert!(transient.dispose());
    assert_eq!(listeners(ctx.get_effects()), [AUDIT, AUDIT]);
    ctx.provide::<SignalProbeService>(Recorder {
        trace,
        live: Mutex::new(None),
    })
}
