//! A transparent hook must not turn a typed scheduling decision into text.
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};

#[event(topic="test/wrap", version="1.0", dispatch="waterfall", payload=String, result=u32)]
struct SyncEvent;
#[event(topic="test/async", version="1.0", dispatch="waterfall", asynchronous=true, payload=String, result=u32)]
struct Async;

#[service(key = "control", version = "1.0")]
trait Control {
    fn sync_call(&self, ctx: &Ctx<'_, Call>, mode: String, snapshot: bool) -> Result<u32>;
    async fn async_call(&self, ctx: &Ctx<'_, Call>, mode: String, snapshot: bool) -> Result<u32>;
}
fn terminal(mode: &str) -> Result<u32> {
    let full = CallError::Scheduling(ScheduleError::QueueFull);
    match mode {
        "full" => Err(full.into()),
        "timeout" => Err(ScheduleError::DeadlineExceeded.into()),
        "admission" => Err(EmitError::Admission(full).into()),
        "text" => Err("queue_full".into()),
        "panic" => panic!("plugin failure"),
        _ => Ok(1),
    }
}
struct Driver;
impl Control for Driver {
    fn sync_call(&self, ctx: &Ctx<'_, Call>, mode: String, snapshot: bool) -> Result<u32> {
        let next = || terminal(&mode);
        if snapshot {
            ctx.events().dispatch::<SyncEvent>()?[0].waterfall(&mode, next)
        } else {
            ctx.waterfall::<SyncEvent>(&mode, next)
        }
    }
    async fn async_call(&self, ctx: &Ctx<'_, Call>, mode: String, snapshot: bool) -> Result<u32> {
        let next = || -> ServiceFuture<'_, Result<u32>> {
            // The factory itself may start work before the returned future
            // is polled. Skipping next() must suppress that work too.
            assert_ne!(mode, "veto");
            Box::pin(async { terminal(&mode) })
        };
        if snapshot {
            ctx.events().dispatch::<Async>()?[0]
                .waterfall_async(&mode, next)
                .await
        } else {
            ctx.waterfall_async::<Async>(&mode, next).await
        }
    }
}

#[tokio::test]
async fn transparent_hooks_preserve_control_errors_and_identify_bad_handlers() -> Result<()> {
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("caller")
            .provide::<ControlService>(0)
            .emits::<SyncEvent>()
            .emits::<Async>(),
        |c| c.provide::<ControlService>(Driver),
    )?;
    for id in ["first", "second"] {
        host::register(
            &mut b,
            Manifest::new(id)
                .observes::<SyncEvent>()
                .observes::<Async>(),
            |c| {
                c.on::<SyncEvent>(|s| Ok(s.next()? + 1))?;
                c.on::<Async>(|s| {
                    Box::pin(async move {
                        if s.payload == "veto" {
                            return Ok(0);
                        }
                        Ok(s.next().await? + 1)
                    })
                })?;
                Ok(())
            },
        )?;
    }
    let k = b.build();
    k.set_target("app", Target::from_ids(&["caller", "first", "second"]))?;
    let h = k.service::<ControlService>("app").unwrap();
    let client = ControlService::bind(&h);
    for snapshot in [false, true] {
        assert_eq!(client.async_call("veto".into(), snapshot).await?, 0);
        for mode in ["full", "timeout", "admission", "text", "panic", "ok"] {
            for reply in [
                client.sync_call(mode.into(), snapshot),
                client.async_call(mode.into(), snapshot).await,
            ] {
                if mode == "ok" {
                    assert_eq!(reply?, if snapshot { 2 } else { 3 });
                    continue;
                }
                let err = reply.unwrap_err();
                let full = CallError::Scheduling(ScheduleError::QueueFull);
                let exact = match mode {
                    "full" => err.downcast_ref::<CallError>() == Some(&full),
                    "timeout" => {
                        err.downcast_ref::<ScheduleError>()
                            == Some(&ScheduleError::DeadlineExceeded)
                    }
                    "admission" => {
                        err.downcast_ref::<EmitError>() == Some(&EmitError::Admission(full))
                    }
                    _ => matches!(
                        err.downcast_ref::<EmitError>(),
                        Some(EmitError::Listener { .. })
                    ),
                };
                assert!(
                    exact,
                    "{mode} snapshot={snapshot} lost typed error: {err:?}"
                );
            }
        }
    }
    Ok(())
}
