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
                for handler in handlers {
                    assert_eq!(handler.component(), "signals");
                    handler.emit(&id)?;
                }
            }
            3 => {
                let trace = self.trace.clone();
                let fiber = ctx
                    .on_with_options::<Audit>(
                        EventOptions {
                            prepend: true,
                            ..Default::default()
                        },
                        move |_| {
                            trace.lock().unwrap().push('P');
                            Ok(())
                        },
                    )
                    .await?;
                *self.live.lock().unwrap() = Some(fiber);
            }
            5 => {
                let fiber = self
                    .live
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or("no active listener")?;
                assert!(fiber.dispose_async().await?);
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
        copy.lock().unwrap().push('O');
        Ok(())
    })?;
    ctx.provide::<SignalProbeService>(Recorder {
        trace,
        live: Mutex::new(None),
    })
}
