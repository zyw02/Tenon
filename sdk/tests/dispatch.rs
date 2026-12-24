use plugin_sdk::{
    host::{self, ChannelLimits, QueueLimits, Target},
    prelude::*,
};
use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;

#[event(topic="flow/bail",version="1.0",dispatch="bail",payload=String,result=i32)]
struct Check;
#[event(topic="flow/vote",version="1.0",dispatch="bail",payload=String,result=bool)]
struct Vote;
#[event(topic="flow/serial",version="1.0",dispatch="serial",payload=String,result=String)]
struct Decide;
#[event(topic="flow/parallel",version="1.0",dispatch="parallel",payload=String)]
struct Notify;
#[event(topic="flow/wrap",version="1.0",dispatch="waterfall",payload=String,result=usize)]
struct Wrap;
#[event(topic="flow/wait",version="1.0",dispatch="waterfall",asynchronous=true,payload=String,result=usize)]
struct Waiting;
#[event(topic="flow/log",version="1.0",dispatch="emit",payload=String)]
struct Log;
#[service(key = "driver", version = "1.0")]
trait Driver {
    fn check(&self, ctx: &Ctx<'_, Call>, text: &str) -> Result<Option<i32>>;
    fn vote(&self, ctx: &Ctx<'_, Call>) -> Result<Option<bool>>;
    async fn decide(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<Option<String>>;
    async fn notify(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<()>;
    fn wrap(&self, ctx: &Ctx<'_, Call>, text: &str) -> Result<usize>;
    async fn around(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<usize>;
    fn history(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}
struct DriverImpl;
impl Driver for DriverImpl {
    fn check(&self, ctx: &Ctx<'_, Call>, text: &str) -> Result<Option<i32>> {
        Ok(ctx.bail::<Check>(&text.to_owned())?)
    }
    fn vote(&self, ctx: &Ctx<'_, Call>) -> Result<Option<bool>> {
        Ok(ctx.bail::<Vote>(&String::new())?)
    }
    async fn decide(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<Option<String>> {
        Ok(ctx.serial::<Decide>(&text).await?)
    }
    async fn notify(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<()> {
        Ok(ctx.parallel::<Notify>(&text).await?)
    }
    fn wrap(&self, ctx: &Ctx<'_, Call>, text: &str) -> Result<usize> {
        ctx.waterfall::<Wrap>(&text.to_owned(), || Ok(text.len()))
    }
    async fn around(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<usize> {
        ctx.waterfall_async::<Waiting>(&text, || {
            Box::pin(async {
                tokio::task::yield_now().await;
                if text == "pending" {
                    std::future::pending::<()>().await;
                }
                Ok(text.len())
            })
        })
        .await
    }
    fn history(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        let mut a = ctx.subscribe::<Log>()?;
        let mut b = ctx.subscribe::<Log>()?;
        ctx.publish::<Log>("value".into())?;
        let first = a.poll()?;
        assert_eq!(first.messages.len(), 1);
        assert!(a.poll()?.messages.is_empty());
        assert_eq!(b.poll()?.messages.len(), 1);
        Ok((*first.messages[0].payload).clone())
    }
}
fn start() -> host::KernelBuilder {
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("driver")
            .provide::<DriverService>(0)
            .emits::<Check>()
            .emits::<Decide>()
            .emits::<Vote>()
            .emits::<Notify>()
            .emits::<Wrap>()
            .emits::<Waiting>()
            .emits::<Log>()
            .observes::<Log>(),
        |ctx| ctx.provide::<DriverService>(DriverImpl),
    )
    .unwrap();
    b
}

#[tokio::test]
async fn decisions_preserve_zero_empty_and_false_and_stop_on_errors() {
    let mut b = start();
    host::register(
        &mut b,
        Manifest::new("check")
            .observes::<Check>()
            .observes::<Decide>()
            .observes::<Vote>(),
        |ctx| {
            ctx.on::<Check>(|_| Ok(None))?;
            ctx.on_with_ctx::<Check>(|c, msg| {
                assert_eq!(c.component(), "check");
                if msg == "error" {
                    return Err("stop here".into());
                }
                Ok(Some(0))
            })?;
            ctx.on::<Check>(|_| panic!("cannot run after 0"))?;
            ctx.on::<Vote>(|_| Ok(Some(false)))?;
            ctx.on::<Vote>(|_| Ok(Some(true)))?;
            ctx.on::<Decide>(|msg| {
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    if msg == "error" {
                        return Err("stop here".into());
                    }
                    Ok(None)
                })
            })?;
            ctx.on_with_ctx::<Decide>(|c, msg| {
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    assert_eq!(c.component(), "check");
                    assert_eq!(msg, "ok");
                    Ok(Some("".into()))
                })
            })?;
            ctx.on::<Decide>(|_| Box::pin(async { panic!("cannot run after empty string") }))?;
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["driver", "check"]))
        .unwrap();
    let h = k.service::<DriverService>("app").unwrap();
    let d = DriverService::bind(&h);
    assert_eq!(d.check("ok").unwrap(), Some(0));
    assert_eq!(d.vote().unwrap(), Some(true));
    assert!(
        d.check("error")
            .unwrap_err()
            .to_string()
            .contains("stop here")
    );
    assert_eq!(d.decide("ok".into()).await.unwrap(), Some(String::new()));
    assert!(
        d.decide("error".into())
            .await
            .unwrap_err()
            .to_string()
            .contains("stop here")
    );
    assert_eq!(d.history().unwrap(), "value");
    k.set_target("app", Target::from_ids(&["driver"])).unwrap();
    assert_eq!(d.check("ok").unwrap(), None);
    assert_eq!(d.decide("ok".into()).await.unwrap(), None);
}

#[test]
fn wrapping_order_short_circuit_and_next_are_exact() {
    let mut b = start();
    let trace = Arc::new(Mutex::new(Vec::new()));
    for (name, add) in [("a", 10), ("b", 20)] {
        let trace = trace.clone();
        host::register(&mut b, Manifest::new(name).observes::<Wrap>(), move |ctx| {
            let trace = trace.clone();
            ctx.on::<Wrap>(move |step| {
                trace.lock().unwrap().push((name, "enter"));
                if step.payload == "stop" {
                    return Ok(12);
                }
                let inner = step.next()?;
                assert!(step.next().is_err());
                trace.lock().unwrap().push((name, "exit"));
                Ok(inner + add)
            })?;
            Ok(())
        })
        .unwrap();
    }
    let k = b.build();
    k.set_target("app", Target::from_ids(&["driver", "a", "b"]))
        .unwrap();
    let h = k.service::<DriverService>("app").unwrap();
    let d = DriverService::bind(&h);
    assert_eq!(d.wrap("ok").unwrap(), 32);
    assert_eq!(
        *trace.lock().unwrap(),
        [("a", "enter"), ("b", "enter"), ("b", "exit"), ("a", "exit")]
    );
    trace.lock().unwrap().clear();
    assert_eq!(d.wrap("stop").unwrap(), 12);
    assert_eq!(*trace.lock().unwrap(), [("a", "enter")]);
}

#[tokio::test]
async fn parallel_waits_for_every_listener_and_preserves_error_order() {
    let mut b = start();
    let gate = Arc::new(Semaphore::new(0));
    for name in ["a", "b", "c"] {
        let gate = gate.clone();
        host::register(
            &mut b,
            Manifest::new(name).observes::<Notify>(),
            move |ctx| {
                let gate = gate.clone();
                ctx.on_with_ctx::<Notify>(move |ctx, text| {
                    let gate = gate.clone();
                    Box::pin(async move {
                        assert_eq!(ctx.component(), name);
                        assert_eq!(text, "ping");
                        match name {
                            "a" => {
                                gate.acquire().await?.forget();
                                Err("first".into())
                            }
                            "b" => Err("second".into()),
                            _ => {
                                gate.add_permits(1);
                                Ok(())
                            }
                        }
                    })
                })?;
                Ok(())
            },
        )
        .unwrap();
    }
    let k = b.build();
    k.set_target("app", Target::from_ids(&["driver", "a", "b", "c"]))
        .unwrap();
    let h = k.service::<DriverService>("app").unwrap();
    let d = DriverService::bind(&h);
    let err = tokio::time::timeout(Duration::from_secs(3), d.notify("ping".into()))
        .await
        .unwrap()
        .unwrap_err();
    let EmitError::Aggregate(errors) = err.downcast_ref::<EmitError>().unwrap() else {
        panic!("aggregate")
    };
    assert_eq!(errors.len(), 2);
    assert!(errors[0].to_string().ends_with("first"));
    assert!(errors[1].to_string().ends_with("second"));
}
#[tokio::test]
async fn pending_delivery_uses_service_permit_and_cancellation_returns_it() {
    use std::task::{Context, Waker};
    let mut b = start();
    host::register(
        &mut b,
        Manifest::new("observer")
            .observes::<Notify>()
            .provide_named::<DriverService>("observer", 0),
        |ctx| {
            ctx.provide_named::<DriverService>("observer", DriverImpl)?;
            ctx.on::<Notify>(|_| Box::pin(std::future::pending()))?;
            ctx.on::<Notify>(|_| Box::pin(std::future::pending()))?;
            Ok(())
        },
    )
    .unwrap();
    b.service_channel(
        "observer",
        ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::new(1, 1024).unwrap()),
    );
    let k = b.build();
    k.set_target("app", Target::from_ids(&["driver", "observer"]))
        .unwrap();
    let h = k.service::<DriverService>("app").unwrap();
    let observer = k.service_named::<DriverService>("app", "observer").unwrap();
    let d = DriverService::bind(&h);
    let mut pending = Box::pin(d.notify("wait".into()));
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let used = observer.load().unwrap().unwrap();
    assert_eq!((used.running, used.queued), (1, 1));
    drop(pending);
    let end = observer.load().unwrap().unwrap();
    assert_eq!((end.running, end.queued, end.queued_bytes), (0, 0, 0));
}

#[tokio::test]
async fn asynchronous_waterfall_preserves_results_veto_and_cancellation() {
    use std::task::{Context, Waker};
    let mut b = start();
    for (id, delta) in [("a", 1), ("b", 10)] {
        host::register(
            &mut b,
            Manifest::new(id)
                .observes::<Waiting>()
                .provide_named::<DriverService>(id, 0),
            move |ctx| {
                ctx.provide_named::<DriverService>(id, DriverImpl)?;
                ctx.on_with_ctx::<Waiting>(move |ctx, step| {
                    Box::pin(async move {
                        assert_eq!(ctx.component(), id);
                        if step.payload == "stop" {
                            return Ok(0);
                        }
                        let inner = step.next().await?;
                        assert!(step.next().await.is_err());
                        Ok(inner + delta)
                    })
                })?;
                Ok(())
            },
        )
        .unwrap();
    }
    let k = b.build();
    k.set_target("app", Target::from_ids(&["driver", "a", "b"]))
        .unwrap();
    let h = k.service::<DriverService>("app").unwrap();
    let d = DriverService::bind(&h);
    let active = |name| {
        k.service_named::<DriverService>("app", name)
            .unwrap()
            .load()
            .unwrap()
            .unwrap()
            .running
    };
    assert_eq!(d.around("ok".into()).await.unwrap(), 13);
    assert_eq!(d.around("stop".into()).await.unwrap(), 0);
    let mut held = Box::pin(d.around("pending".into()));
    assert!(
        held.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!((active("a"), active("b")), (1, 1));
    drop(held);
    assert_eq!((active("a"), active("b")), (0, 0));
}

#[tokio::test]
async fn consecutive_wrappers_of_one_serial_owner_borrow_one_permit() {
    use std::task::{Context, Waker};
    let mut b = start();
    host::register(
        &mut b,
        Manifest::new("wrap")
            .observes::<Wrap>()
            .observes::<Waiting>()
            .provide_named::<DriverService>("wrap", 0),
        |ctx| {
            ctx.provide_named::<DriverService>("wrap", DriverImpl)?;
            for amount in [1, 3, 5] {
                ctx.on::<Wrap>(move |s| Ok(s.next()? + amount))?;
                ctx.on::<Waiting>(move |s| Box::pin(async move { Ok(s.next().await? + amount) }))?;
            }
            Ok(())
        },
    )
    .unwrap();
    b.service_channel(
        "wrap",
        ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::new(2, 1024).unwrap()),
    );
    let k = b.build();
    k.set_target("app", Target::from_ids(&["driver", "wrap"]))
        .unwrap();
    let h = k.service::<DriverService>("app").unwrap();
    let load = k.service_named::<DriverService>("app", "wrap").unwrap();
    let d = DriverService::bind(&h);
    assert_eq!(d.wrap("ok").unwrap(), 11);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), d.around("ok".into()))
            .await
            .unwrap()
            .unwrap(),
        11
    );
    let mut call = Box::pin(d.around("pending".into()));
    assert!(
        call.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let v = load.load().unwrap().unwrap();
    assert_eq!((v.running, v.queued), (1, 0));
    drop(call);
    assert_eq!(load.load().unwrap().unwrap().running, 0);
}
