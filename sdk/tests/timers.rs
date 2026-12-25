use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
fn make() -> host::KernelBuilder {
    let mut b = host::builder();
    b.async_task_executor(|job| {
        tokio::spawn(job);
    });
    b
}
async fn next(rx: &mut mpsc::UnboundedReceiver<u32>) -> u32 {
    tokio::time::timeout(Duration::from_secs(4), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_saturated_singleton_does_not_permanently_stop_an_interval() {
    interval_admission(true, false).await;
    interval_admission(false, false).await;
}

#[tokio::test]
async fn an_interval_disposed_while_queued_cannot_fire_on_handoff() {
    interval_admission(true, true).await;
}

async fn interval_admission(wait: bool, cancel: bool) {
    let mut b = make();
    if !wait {
        b.service_backpressure(false);
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let saved = Arc::new(Mutex::new(None));
    let out = saved.clone();
    host::register(&mut b, Manifest::new("timer"), move |ctx| {
        let tx = tx.clone();
        let interval = ctx.interval(
            move || {
                tx.send(1)?;
                Ok(())
            },
            Duration::from_millis(3),
        )?;
        *out.lock().unwrap() = Some((ctx.task_scope()?, interval));
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["timer"])).unwrap();
    let (group, timer) = saved.lock().unwrap().take().unwrap();
    {
        let mut busy = std::pin::pin!(group.run(|_| std::future::pending::<()>()));
        tokio::select! {
            biased;
            r=&mut busy=>panic!("service permit lost: {r:?}"),
            _=tokio::time::timeout(Duration::from_secs(3),async{
                while group.load().backpressured==0 && group.load().rejected==0 && !timer.is_disposed(){
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })=> {}
        }
        assert_eq!(group.load().running, 1);
        let load = group.load();
        if wait {
            assert_eq!((load.backpressured, load.rejected), (1, 0));
        } else {
            assert!(
                load.rejected > 0,
                "strict host must exercise a refused timer admission"
            );
        }
        assert!(rx.try_recv().is_err(), "timer bypassed admission");
        if cancel {
            assert!(timer.dispose());
            assert!(timer.is_disposed());
        }
    }
    if cancel {
        k.set_target_async("s", Target::default()).await.unwrap();
        k.wait_retired_work(&k.registry("s").unwrap())
            .await
            .unwrap();
        assert!(rx.try_recv().is_err(), "disposed tick fired on handoff");
        return;
    }
    assert!(
        !timer.is_disposed(),
        "a busy service permanently killed its timer"
    );
    assert_eq!(next(&mut rx).await, 1);
    assert!(timer.dispose());
    k.set_target_async("s", Target::default()).await.unwrap();
}

#[tokio::test]
async fn due_callbacks_wait_without_bypassing_admission_or_repeating_after_cancel() {
    callback_admission(true).await;
    callback_admission(false).await;
}

async fn callback_admission(wait: bool) {
    let mut b = make();
    if !wait {
        b.service_backpressure(false);
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let saved = Arc::new(Mutex::new(None));
    let out = saved.clone();
    host::register(&mut b, Manifest::new("timer"), move |ctx| {
        let t = tx.clone();
        let second = tx.clone();
        let skip = tx.clone();
        let delay = Duration::from_millis(2);
        ctx.timeout(
            move || {
                t.send(1)?;
                Ok(())
            },
            delay,
        )?;
        let trigger = ctx.debounce(
            move |i| {
                second.send(i)?;
                Ok(())
            },
            delay,
        )?;
        let cancel = ctx.timeout(
            move || {
                skip.send(99)?;
                Ok(())
            },
            delay,
        )?;
        *out.lock().unwrap() = Some((ctx.task_scope()?, trigger, cancel));
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["timer"])).unwrap();
    let (group, trigger, cancel) = saved.lock().unwrap().take().unwrap();
    assert!(trigger.trigger(2).unwrap());
    {
        let mut blocked = std::pin::pin!(group.run(|_| std::future::pending::<()>()));
        // Wait for the host to observe contention. A busy executor can wake
        // this test before it has polled all three due callbacks.
        let contention = async {
            loop {
                let load = group.load();
                if load.backpressured >= 3 || load.rejected >= 3 {
                    break load;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let load = tokio::select! {
            biased;
            r = &mut blocked => panic!("service permit lost: {r:?}"),
            r = tokio::time::timeout(Duration::from_secs(3), contention) =>
                r.expect("timer callbacks did not reach admission"),
        };
        if wait {
            assert_eq!((load.backpressured, load.rejected), (3, 0));
        } else {
            assert_eq!(load.backpressured, 0);
            assert!(load.rejected >= 3);
        }
        assert_eq!(load.running, 1);
        assert!(cancel.dispose());
        assert!(rx.try_recv().is_err());
    }
    let mut items = [next(&mut rx).await, next(&mut rx).await];
    items.sort();
    assert_eq!(items, [1, 2]);
    assert!(trigger.trigger(3).unwrap());
    assert_eq!(next(&mut rx).await, 3);
    trigger.dispose();
    k.set_target_async("s", Target::default()).await.unwrap();
    k.wait_retired_work(&k.registry("s").unwrap())
        .await
        .unwrap();
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn a_timeout_is_disposed_before_its_callback_and_cancellation_has_one_winner() {
    let mut b = make();
    let saved = Arc::new(Mutex::new(None::<Timer>));
    let inside = saved.clone();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Mutex::new(None));
    let copy = shared.clone();
    host::register(&mut b, Manifest::new("timer"), move |ctx| {
        let handle = inside.clone();
        let tx = tx.clone();
        *inside.lock().unwrap() = Some(ctx.timeout(
            move || {
                let timer = handle.lock().unwrap().take().unwrap();
                tx.send((timer.is_disposed(), timer.dispose()))?;
                Ok(())
            },
            Duration::ZERO,
        )?);
        *copy.lock().unwrap() = Some(ctx.interval(|| Ok(()), Duration::from_secs(60))?);
        let labels: Vec<_> = ctx
            .get_effects()
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert_eq!(labels, ["ctx.timeout()", "ctx.interval()"]);
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["timer"])).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap(),
        Some((true, false))
    );
    let timer = shared.lock().unwrap().take().unwrap();
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|group| {
        let calls: Vec<_> = (0..8)
            .map(|_| {
                group.spawn(|| {
                    start.wait();
                    timer.dispose()
                })
            })
            .collect();
        assert_eq!(
            calls
                .into_iter()
                .map(|call| call.join().unwrap())
                .filter(|ok| *ok)
                .count(),
            1
        );
    });
    assert!(timer.is_disposed());
    k.set_target_async("s", Target::default()).await.unwrap();
}

#[tokio::test]
async fn timing_begins_at_commit_and_dormant_timers_do_not_take_a_service_slot() {
    let mut b = make();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let saved = Arc::new(Mutex::new(None));
    let out = saved.clone();
    host::register(&mut b, Manifest::new("worker"), move |c| {
        let t = tx.clone();
        let timer = c.timeout(
            move || {
                t.send(1)?;
                Ok(())
            },
            Duration::from_millis(5),
        )?;
        let other = c.timeout(|| panic!("a disposed alarm fired"), Duration::from_secs(3))?;
        *out.lock().unwrap() = Some((timer, other, c.task_scope()?));
        Ok(())
    })
    .unwrap();
    let k = b.build();
    let prepared = k.prepare("s", &["worker"]).unwrap();
    tokio::time::sleep(Duration::from_millis(12)).await;
    assert!(rx.try_recv().is_err());
    k.commit(prepared).unwrap();
    let (timer, other, scope) = saved.lock().unwrap().take().unwrap();
    assert_eq!(next(&mut rx).await, 1);
    assert!(timer.is_disposed());
    assert_eq!(scope.load().running, 0);
    assert_eq!(scope.run(|_| async { 42 }).await.unwrap(), 42);
    assert!(other.dispose());
    assert!(!other.dispose());
    tokio::task::yield_now().await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn debounce_retains_latest_and_throttle_preserves_leading_and_optional_trailing() {
    let mut b = make();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let saved = Arc::new(Mutex::new(None));
    let out = saved.clone();
    host::register(&mut b, Manifest::new("worker"), move |c| {
        let delay = Duration::from_millis(12);
        let (a, p, q) = (tx.clone(), tx.clone(), tx.clone());
        let debounced = c.debounce(
            move |i| {
                a.send(i)?;
                Ok(())
            },
            delay,
        )?;
        let leading = c.throttle(
            move |i| {
                p.send(i)?;
                Ok(())
            },
            delay,
            true,
        )?;
        let both = c.throttle(
            move |i| {
                q.send(i)?;
                Ok(())
            },
            delay,
            false,
        )?;
        *out.lock().unwrap() = Some((debounced, leading, both));
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["worker"])).unwrap();
    let (d, first, both) = saved.lock().unwrap().take().unwrap();
    for i in 1..=3 {
        assert!(d.trigger(i).unwrap());
        assert_eq!(first.trigger(i + 10).unwrap(), i == 1);
        assert!(both.trigger(i + 20).unwrap());
    }
    let mut values = Vec::new();
    for _ in 0..4 {
        values.push(next(&mut rx).await)
    }
    values.sort();
    assert_eq!(values, [3, 11, 21, 23]);
    assert!(rx.try_recv().is_err());
    d.trigger(30).unwrap();
    assert!(d.dispose());
    assert!(!d.trigger(31).unwrap());
    k.set_target_async("s", Target::default()).await.unwrap();
    tokio::task::yield_now().await;
    assert!(first.is_disposed() && both.is_disposed());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn interval_is_cancelled_with_local_registration_and_failed_setup_never_runs() {
    let mut b = make();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let saved = Arc::new(Mutex::new(None));
    let out = saved.clone();
    host::register(&mut b, Manifest::new("owner"), move |ctx| {
        let (tx, out) = (tx.clone(), out.clone());
        let copy = out.clone();
        let f = ctx.plugin(move |c| {
            let tx = tx.clone();
            let timer = c.interval(
                move || {
                    tx.send(1)?;
                    Ok(())
                },
                Duration::from_millis(5),
            )?;
            *out.lock().unwrap() = Some((timer, None));
            Ok(())
        })?;
        let store = copy.clone();
        ctx.plugin(move |_| {
            store.lock().unwrap().as_mut().unwrap().1 = Some(f.clone());
            Ok(())
        })?;
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["owner"])).unwrap();
    let (timer, f) = saved.lock().unwrap().take().unwrap();
    assert_eq!(next(&mut rx).await, 1);
    assert_eq!(next(&mut rx).await, 1);
    f.unwrap().dispose_async().await.unwrap();
    assert!(timer.is_disposed());
    tokio::task::yield_now().await;
    assert_eq!(k.collect_retired_async().await.pending, 0);
    assert!(rx.try_recv().is_err());
    let mut b = make();
    let (tx, mut rx) = mpsc::unbounded_channel();
    host::register(&mut b, Manifest::new("bad"), move |c| {
        let tx = tx.clone();
        c.timeout(
            move || {
                tx.send(99u32)?;
                Ok(())
            },
            Duration::ZERO,
        )?;
        Err("failed".into())
    })
    .unwrap();
    let k = b.build();
    assert!(
        k.set_target_async("s", Target::from_ids(&["bad"]))
            .await
            .is_err()
    );
    tokio::task::yield_now().await;
    assert!(rx.try_recv().is_err());
}
