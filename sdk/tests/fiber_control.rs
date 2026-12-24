use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::sync::Notify;

#[service(key = "memory", version = "1.0")]
trait Memory {
    fn read(&self) -> Result<u32>;
}
struct Store(u32);
impl Memory for Store {
    fn read(&self) -> Result<u32> {
        Ok(self.0)
    }
}
fn take(s: &Mutex<Option<Fiber>>) -> Fiber {
    s.lock().unwrap().take().unwrap()
}

#[tokio::test]
async fn update_and_restart_retain_parent_and_siblings_and_reject_bad_candidates() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let log = Arc::new(Mutex::new(Vec::new()));
    let (copy, trace) = (saved.clone(), log.clone());
    host::register(&mut b, Manifest::new("owner"), move |ctx| {
        trace.lock().unwrap().push(100);
        let a = trace.clone();
        ctx.plugin(move |_| {
            a.lock().unwrap().push(200);
            Ok(())
        })?;
        let (commits, events) = (trace.clone(), trace.clone());
        let spec = PluginConfig::new(1_i32)
            .resolve(|n| {
                if *n <= 0 {
                    return Err("negative".into());
                }
                Ok(*n * 2)
            })
            .on_commit(move |n| {
                commits.lock().unwrap().push(1000 + *n);
                Ok(())
            });
        *copy.lock().unwrap() = Some(ctx.plugin_configured(spec, move |body, n| {
            assert_eq!(body.fiber().unwrap().state(), FiberState::Loading);
            let (value, trace) = (*n, events.clone());
            events.lock().unwrap().push(value);
            body.defer(move |c| {
                assert!(c.fiber().is_some());
                trace.lock().unwrap().push(-value);
                Ok(())
            });
            if value == 8 {
                return Err("load failed".into());
            }
            Ok(())
        })?);
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["owner"])).unwrap();
    let f = take(&saved);
    assert_eq!(f.settled().await.unwrap(), FiberState::Active);
    assert_eq!(*f.config::<i32>().unwrap(), 1);
    assert_eq!(*f.effective_config::<i32>().unwrap(), 2);
    assert_eq!(*f.resolve_config(5_i32).unwrap(), 10);
    assert!(f.update(1_u32).await.is_err());
    assert!(f.update(0_i32).await.is_err());
    assert_eq!(f.state(), FiberState::Active);
    assert!(f.update(4_i32).await.is_err());
    assert_eq!(*f.config::<i32>().unwrap(), 1);
    assert_eq!(f.state(), FiberState::Active);
    f.update(3_i32).await.unwrap();
    f.restart().await.unwrap();
    f.update_with(5_i32, true).await.unwrap();
    assert_eq!(*f.config::<i32>().unwrap(), 5);
    assert_eq!(*f.effective_config::<i32>().unwrap(), 10);
    assert!(f.dispose_async().await.unwrap());
    assert!(!f.dispose_async().await.unwrap());
    assert!(f.restart().await.is_err());
    assert!(f.update(9_i32).await.is_err());
    assert_eq!(f.state(), FiberState::Disposed);
    k.set_target("s", Target::default()).unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        [100, 200, 2, 8, -8, 6, -2, 1003, 6, -6, 10, -6, -10]
    );
}

#[tokio::test]
async fn pending_update_is_retained_and_validated_only_when_requirements_appear() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (copy, log) = (saved.clone(), seen.clone());
    host::register(
        &mut b,
        Manifest::new("app").uses_optional::<MemoryService>(0),
        move |ctx| {
            let (trace, marker) = (log.clone(), log.clone());
            let config = PluginConfig::new(0u32).resolve(move |raw| {
                marker.lock().unwrap().push(*raw);
                if *raw == 0 {
                    return Err("empty".into());
                }
                Ok(raw + 10)
            });
            *copy.lock().unwrap() = Some(ctx.inject_configured::<MemoryService, _>(
                config,
                move |child, c| {
                    let value = child.memory().read()?;
                    trace.lock().unwrap().push(value + *c);
                    Ok(())
                },
            )?);
            Ok(())
        },
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("memory").provide::<MemoryService>(0),
        |ctx| ctx.provide::<MemoryService>(Store(30)),
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["app"])).unwrap();
    let f = take(&saved);
    assert_eq!(f.state(), FiberState::Pending);
    f.update(2u32).await.unwrap();
    assert_eq!(f.settled().await.unwrap(), FiberState::Pending);
    assert_eq!(*f.config::<u32>().unwrap(), 2);
    assert!(f.effective_config::<u32>().is_none());
    assert!(seen.lock().unwrap().is_empty());
    let enable = || {
        k.set_target("s", Target::from_ids(&["app", "memory"]))
            .unwrap()
    };
    enable();
    assert_eq!(f.state(), FiberState::Active);
    k.set_target("s", Target::from_ids(&["app"])).unwrap();
    assert_eq!(f.state(), FiberState::Pending);
    enable();
    assert_eq!(*seen.lock().unwrap(), [2, 42, 2, 42]);
    k.set_target("s", Target::from_ids(&["app"])).unwrap();
    assert!(f.dispose_async().await.unwrap());
    enable();
    assert_eq!(f.state(), FiberState::Disposed);
    assert_eq!(*seen.lock().unwrap(), [2, 42, 2, 42]);
}

#[tokio::test]
async fn async_lifetime_is_observable_and_cleanup_completes_before_dispose_returns() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let load = Arc::new(Notify::new());
    let unload = Arc::new(Notify::new());
    let counter = Arc::new(AtomicUsize::new(0));
    let (copy, l, u, c) = (saved.clone(), load.clone(), unload.clone(), counter.clone());
    host::register(&mut b, Manifest::new("parent"), move |ctx| {
        let (l, u, c) = (l.clone(), u.clone(), c.clone());
        *copy.lock().unwrap() = Some(ctx.plugin_async(move |mut body| {
            let (l, u, c) = (l.clone(), u.clone(), c.clone());
            Box::pin(async move {
                l.notified().await;
                body.defer_async(move |_| {
                    Box::pin(async move {
                        u.notified().await;
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                });
                Ok(())
            })
        })?);
        Ok(())
    })
    .unwrap();
    let k = b.build();
    let mut start = Box::pin(k.set_target_async("s", Target::from_ids(&["parent"])));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(start.as_mut().poll(cx).is_pending()))
            .await
    );
    let f = take(&saved);
    assert_eq!(f.state(), FiberState::Loading);
    load.notify_one();
    start.await.unwrap();
    assert_eq!(f.state(), FiberState::Active);
    assert!(
        f.dispose()
            .unwrap_err()
            .to_string()
            .contains("dispose_async")
    );
    assert_eq!(f.state(), FiberState::Active);
    let mut stop = Box::pin(f.dispose_async());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(stop.as_mut().poll(cx).is_pending()))
            .await
    );
    assert_eq!(f.state(), FiberState::Unloading);
    assert!(
        tokio::time::timeout(Duration::from_millis(3), f.settled())
            .await
            .is_err()
    );
    unload.notify_one();
    assert!(stop.await.unwrap());
    assert_eq!(f.settled().await.unwrap(), FiberState::Disposed);
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancellation_during_loading_unwinds_staged_effects_once() {
    let mut b = host::builder();
    let count = Arc::new(AtomicUsize::new(0));
    let copy = count.clone();
    host::register(&mut b, Manifest::new("app"), move |ctx| {
        let c = copy.clone();
        ctx.plugin_async(move |mut body| {
            let c = c.clone();
            Box::pin(async move {
                body.defer(move |_| {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
                std::future::pending::<()>().await;
                Ok(())
            })
        })?;
        Ok(())
    })
    .unwrap();
    let k = b.build();
    let mut start = Box::pin(k.set_target_async("s", Target::from_ids(&["app"])));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(start.as_mut().poll(cx).is_pending()))
            .await
    );
    drop(start);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn initial_failure_is_reported_through_the_fiber() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let copy = saved.clone();
    host::register(&mut b, Manifest::new("app"), move |ctx| {
        *copy.lock().unwrap() = Some(ctx.plugin(|_| Err("broken plugin".into()))?);
        Ok(())
    })
    .unwrap();
    let k = b.build();
    assert!(k.set_target("s", Target::from_ids(&["app"])).is_err());
    let f = take(&saved);
    assert_eq!(f.state(), FiberState::Failed);
    assert!(
        f.settled()
            .await
            .unwrap_err()
            .to_string()
            .contains("broken plugin")
    );
}

#[event(topic="watch",version="1.0",dispatch="emit",payload=())]
struct Watch;
#[service(key = "sender", version = "1.0")]
trait Sender {
    fn run(&self, ctx: &Ctx<'_, Call>) -> Result<()>;
}
struct Publish;
impl Sender for Publish {
    fn run(&self, ctx: &Ctx<'_, Call>) -> Result<()> {
        ctx.emit::<Watch>(&())?;
        Ok(())
    }
}

#[test]
fn synchronous_withdrawal_never_cleans_up_under_a_running_listener() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let (arrived, waiting) = std::sync::mpsc::channel();
    let (allow, gate) = std::sync::mpsc::channel();
    let gate = Arc::new(Mutex::new(gate));
    let count = Arc::new(AtomicUsize::new(0));
    let (copy, cleared) = (saved.clone(), count.clone());
    host::register(
        &mut b,
        Manifest::new("driver")
            .emits::<Watch>()
            .provide::<SenderService>(0),
        |c| c.provide::<SenderService>(Publish),
    )
    .unwrap();
    host::register(
        &mut b,
        Manifest::new("subscriber").observes::<Watch>(),
        move |c| {
            let (start, finish, flag) = (arrived.clone(), gate.clone(), cleared.clone());
            *copy.lock().unwrap() = Some(c.plugin(move |c| {
                let (start, finish, counter) = (start.clone(), finish.clone(), flag.clone());
                let clean = flag.clone();
                c.defer(move |_| {
                    clean.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
                c.on::<Watch>(move |_| {
                    start.send(())?;
                    finish
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))?;
                    assert_eq!(counter.load(Ordering::SeqCst), 0);
                    Ok(())
                })?;
                Ok(())
            })?);
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["driver", "subscriber"]))
        .unwrap();
    let f = take(&saved);
    let handle = k.service::<SenderService>("s").unwrap();
    std::thread::scope(|s| {
        let job = s.spawn(|| SenderService::bind(&handle).run());
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(f.dispose().unwrap());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        allow.send(()).unwrap();
        job.join().unwrap().unwrap();
    });
    assert_eq!(k.collect_retired(Duration::from_secs(1)).pending, 0);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    SenderService::bind(&handle).run().unwrap();
    assert!(waiting.try_recv().is_err());
}

#[tokio::test]
async fn task_scopes_are_owned_by_a_specific_activation_and_only_that_activation() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let sibling = Arc::new(Mutex::new(None));
    let work = Arc::new(Mutex::new(Vec::new()));
    let cleaned = Arc::new(AtomicUsize::new(0));
    let (s, o, w, count) = (
        saved.clone(),
        sibling.clone(),
        work.clone(),
        cleaned.clone(),
    );
    host::register(&mut b, Manifest::new("parent"), move |ctx| {
        let o = o.clone();
        ctx.plugin(move |c| {
            *o.lock().unwrap() = Some(c.task_scope()?);
            Ok(())
        })?;
        let (w, count) = (w.clone(), count.clone());
        *s.lock().unwrap() = Some(ctx.plugin_configured(
            PluginConfig::new(1u32).on_update(|_, _| Ok(Update::Accept)),
            move |c, _| {
                let counter = count.clone();
                c.defer(move |_| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
                w.lock().unwrap().push(c.task_scope()?);
                Ok(())
            },
        )?);
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["parent"])).unwrap();
    let f = take(&saved);
    let old = work.lock().unwrap().pop().unwrap();
    let child = old.child().unwrap();
    let other = sibling.lock().unwrap().take().unwrap();
    assert_eq!(child.run(|_| async { 42 }).await.unwrap(), 42);
    f.update(2u32).await.unwrap();
    assert!(!child.status().closed);
    let mut operation = Box::pin(child.run(|_| std::future::pending::<()>()));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(operation.as_mut().poll(cx).is_pending()))
            .await
    );
    f.restart().await.unwrap();
    assert!(child.status().cancelled && old.status().cancelled);
    assert!(!other.status().cancelled);
    assert_eq!(cleaned.load(Ordering::SeqCst), 0);
    assert!(operation.await.is_err());
    assert_eq!(k.collect_retired_async().await.pending, 0);
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    assert!(old.run(|_| async { 1 }).await.is_err());
    assert!(old.child().is_err());
    let new = work.lock().unwrap().pop().unwrap();
    assert_eq!(new.run(|_| async { 2 }).await.unwrap(), 2);
    f.dispose_async().await.unwrap();
    assert!(new.status().cancelled);
    assert_eq!(other.run(|_| async { 3 }).await.unwrap(), 3);
    assert_eq!(cleaned.load(Ordering::SeqCst), 2);
    k.set_target("s", Target::default()).unwrap();
    assert!(other.status().cancelled);
}

#[tokio::test]
async fn settled_does_not_resolve_while_a_sibling_is_still_preparing() {
    let mut b = host::builder();
    let saved = Arc::new(Mutex::new(None));
    let release = Arc::new(Notify::new());
    let (out, gate) = (saved.clone(), release.clone());
    host::register(&mut b, Manifest::new("controller"), move |ctx| {
        *out.lock().unwrap() = Some(ctx.plugin(|_| Ok(()))?);
        let gate = gate.clone();
        ctx.plugin_async(move |_| {
            let gate = gate.clone();
            Box::pin(async move {
                gate.notified().await;
                Ok(())
            })
        })?;
        Ok(())
    })
    .unwrap();
    let k = b.build();
    let mut start = Box::pin(k.set_target_async("s", Target::from_ids(&["controller"])));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(start.as_mut().poll(cx).is_pending()))
            .await
    );
    let f = take(&saved);
    assert_eq!(f.state(), FiberState::Loading);
    let mut waiting = Box::pin(f.settled());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx).is_pending()))
            .await
    );
    release.notify_one();
    start.await.unwrap();
    assert_eq!(waiting.await.unwrap(), FiberState::Active);
}
