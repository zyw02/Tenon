use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

fn until() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

#[cfg(feature = "async-ipc")]
#[test]
fn async_and_thread_calls_share_limits_and_drop_withdraws_signalled_waiters() {
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let gate = Arc::new(Admission::new(WorkerChannel {
                queue_capacity: 2,
                queue_bytes: 12,
                ..Default::default()
            }));
            let first = gate.enter(None, 1, until(), &|| false).unwrap();
            let mut second = Box::pin(gate.enter_async(None, 7, until(), None));
            let mut third = Box::pin(gate.enter_async(None, 5, until(), None));
            poll_fn(|cx| {
                assert!(second.as_mut().poll(cx).is_pending());
                assert!(third.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            queued(&gate, 2, 12);
            assert_eq!(
                gate.enter_async(None, 1, until(), None)
                    .await
                    .err()
                    .unwrap()
                    .to_string(),
                "queue_full"
            );
            drop(first);
            drop(second);
            queued(&gate, 1, 5);
            let active = third.await.unwrap();
            queued(&gate, 0, 0);
            assert!(
                gate.enter_async(None, 1, Instant::now(), None)
                    .await
                    .is_err()
            );
            queued(&gate, 0, 0);
            drop(active);
            let state = gate.state.lock().unwrap();
            assert_eq!(state.roots, 0);
            assert!(state.running.is_empty());
        });
}

fn queued(gate: &Admission, count: usize, bytes: usize) {
    let deadline = until();
    loop {
        let state = gate.state.lock().unwrap();
        if state.queue.waiting() == count {
            assert_eq!(state.queue.queued_bytes(), bytes);
            return;
        }
        drop(state);
        assert!(Instant::now() < deadline, "expected {count} waiting");
        thread::yield_now();
    }
}

#[test]
fn one_serial_target_must_not_block_the_rest_of_a_shared_worker() {
    let gate = Admission::new(WorkerChannel {
        max_in_flight: 2.try_into().unwrap(),
        queue_capacity: 1,
        queue_bytes: 100,
        ..Default::default()
    });
    let first = gate.enter(Some("a"), 40, until(), &|| false).unwrap();
    let refusal = gate.enter(Some("a"), 30, until(), &|| false).err().unwrap();
    assert_eq!(refusal.to_string(), "would_deadlock");
    thread::scope(|scope| {
        let later = scope.spawn(|| {
            let _work = gate.enter(Some("a"), 100, until(), &|| false).unwrap();
        });
        queued(&gate, 1, 100);
        scope
            .spawn(|| {
                let _b = gate.enter(Some("b"), 7, until(), &|| false).unwrap();
                scope
                    .spawn(|| {
                        let error = gate.enter(Some("c"), 1, until(), &|| false).err().unwrap();
                        assert_eq!(error.to_string(), "queue_full");
                    })
                    .join()
                    .unwrap();
            })
            .join()
            .unwrap();
        queued(&gate, 1, 100);
        drop(first);
        later.join().unwrap();
    });
    queued(&gate, 0, 0);
    assert!(gate.state.lock().unwrap().callers.is_empty());
}

#[test]
fn cancellation_timeout_and_shutdown_reclaim_queued_capacity() {
    let gate = Admission::new(WorkerChannel {
        queue_capacity: 3,
        queue_bytes: 10,
        ..Default::default()
    });
    let _first = gate.enter(None, 1, until(), &|| false).unwrap();
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            gate.enter(None, 8, until(), &|| stop.load(Ordering::Acquire))
                .err()
                .unwrap()
                .to_string()
        });
        queued(&gate, 1, 8);
        scope
            .spawn(|| {
                let full = gate.enter(None, 3, until(), &|| false).err().unwrap();
                assert_eq!(full.to_string(), "queue_full");
                let expired = gate
                    .enter(None, 2, Instant::now(), &|| false)
                    .err()
                    .unwrap();
                assert!(expired.to_string().contains("timed out"));
            })
            .join()
            .unwrap();
        queued(&gate, 1, 8);
        stop.store(true, Ordering::Release);
        assert!(waiting.join().unwrap().contains("cancelled"));
        queued(&gate, 0, 0);
        let waiter = scope.spawn(|| {
            gate.enter(None, 10, until(), &|| false)
                .err()
                .unwrap()
                .to_string()
        });
        queued(&gate, 1, 10);
        gate.close();
        assert!(waiter.join().unwrap().contains("unavailable"));
    });
    queued(&gate, 0, 0);
}

#[test]
fn panicking_waiter_does_not_strand_the_queue_head() {
    let gate = Admission::new(WorkerChannel::default());
    let _first = gate.enter(None, 1, until(), &|| false).unwrap();
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let _ticket = gate.enter(None, 20, until(), &|| panic!("cancel failed"));
        });
        assert!(waiter.join().is_err());
    });
    queued(&gate, 0, 0);
}

#[test]
fn channel_options_are_host_bounded() {
    let from_json = |value| serde_json::from_value::<WorkerChannel>(value);
    let mut valid = serde_json::json!({
        "max_in_flight":8, "queue_capacity":64, "queue_bytes":1048576, "plugin_limits":{"guard":2}
    });
    assert!(from_json(valid.clone()).unwrap().validate().is_ok());
    valid["plugin_limits"]["guard"] = 9.into();
    assert!(from_json(valid.clone()).unwrap().validate().is_err());
    valid["plugin_limits"]["guard"] = 1.into();
    valid["queue_bytes"] = 0.into();
    assert!(from_json(valid.clone()).unwrap().validate().is_err());
    valid["queue_capacity"] = 0.into();
    assert!(from_json(valid.clone()).unwrap().validate().is_ok());
    valid["max_in_flight"] = 0.into();
    assert!(from_json(valid).is_err());
}

#[test]
fn teardown_waits_for_a_real_slot_even_when_data_queue_is_full() {
    let gate = Admission::new(WorkerChannel {
        queue_capacity: 1,
        queue_bytes: 8,
        ..Default::default()
    });
    let initial = gate.enter(Some("busy"), 8, until(), &|| false).unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let _call = gate.enter(Some("next"), 8, until(), &|| false).unwrap();
            sent.send("normal").unwrap();
        });
        queued(&gate, 1, 8);
        scope.spawn(|| {
            let _control = gate.release_instance(until()).unwrap();
            sent.send("unmount").unwrap();
        });
        let deadline = until();
        while gate.state.lock().unwrap().releases.is_empty() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        queued(&gate, 1, 8);
        assert!(received.try_recv().is_err());
        drop(initial);
        assert_eq!(
            received.recv_timeout(Duration::from_secs(2)).unwrap(),
            "unmount"
        );
        assert_eq!(
            received.recv_timeout(Duration::from_secs(2)).unwrap(),
            "normal"
        );
    });
    queued(&gate, 0, 0);
    assert!(gate.state.lock().unwrap().releases.is_empty());
}

#[test]
fn pending_work_stays_visible_while_its_destination_is_busy() {
    let gate = Admission::new(WorkerChannel {
        max_in_flight: 2.try_into().unwrap(),
        queue_capacity: 7,
        queue_bytes: 7,
        ..Default::default()
    });
    let first = gate.enter(Some("filler"), 1, until(), &|| false).unwrap();
    let (holding, started) = std::sync::mpsc::channel();
    let (retire, stop) = std::sync::mpsc::channel();
    let (entered, receive) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let gate = &gate;
        scope.spawn(move || {
            let _in_flight = gate.enter(Some("hot"), 1, until(), &|| false).unwrap();
            holding.send(()).unwrap();
            stop.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        for (i, name) in ["a", "b", "c", "hot", "hot", "hot", "hot"]
            .into_iter()
            .enumerate()
        {
            let entered = entered.clone();
            scope.spawn(move || {
                let _permit = gate.enter(Some(name), 1, until(), &|| false).unwrap();
                let (release, wait) = std::sync::mpsc::channel::<()>();
                entered.send((i, release)).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(3));
            });
            queued(gate, i + 1, i + 1);
        }
        // The first grant cannot go to hot, which is still executing. Yet its
        // four pending requests must contribute to the first two-grant plan.
        drop(first);
        let (a, resume_a) = receive.recv_timeout(Duration::from_secs(3)).unwrap();
        retire.send(()).unwrap();
        let (b, resume_b) = receive.recv_timeout(Duration::from_secs(3)).unwrap();
        drop((resume_a, resume_b));
        for _ in 0..5 {
            drop(receive.recv_timeout(Duration::from_secs(3)).unwrap());
        }
        assert_eq!((a, b), (0, 3));
    });
    queued(&gate, 0, 0);
    let state = gate.state.lock().unwrap();
    assert!(state.callers.is_empty() && state.running.is_empty());
}

#[cfg(feature = "async-ipc")]
#[test]
fn suspended_wrapper_waits_for_an_independent_holder_but_refuses_a_closed_cycle() {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let gate = Arc::new(Admission::new(WorkerChannel {
                max_in_flight: 2.try_into().unwrap(),
                queue_capacity: 3,
                queue_bytes: 40,
                ..Default::default()
            }));
            let (a, b) = (Some("a"), Some("b"));
            let first = gate.enter_async(a, 1, until(), None).await.unwrap();
            let second = gate.enter_async(b, 1, until(), None).await.unwrap();
            let left = || Parent {
                id: first.id,
                depth: 1,
                held: vec![a],
            };
            let right = Parent {
                id: second.id,
                depth: 1,
                held: vec![b],
            };
            let mut root = Box::pin(gate.enter_async(a, 13, until(), None));
            let mut pending = Box::pin(gate.enter_async(b, 19, until(), Some(left())));
            poll_fn(|cx| {
                assert!(root.as_mut().poll(cx).is_pending());
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            queued(&gate, 2, 32);
            assert_eq!(
                gate.enter_async(a, 4, until(), Some(right))
                    .await
                    .err()
                    .unwrap()
                    .to_string(),
                "would_deadlock"
            );
            queued(&gate, 2, 32);
            // Withdraw a child and submit again; the original root remains charged.
            drop(pending);
            queued(&gate, 1, 13);
            assert!(gate.state.lock().unwrap().suspended.is_empty());
            let mut pending = Box::pin(gate.enter_async(b, 19, until(), Some(left())));
            poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            drop(second);
            let nested = pending.await.unwrap();
            assert_eq!(nested.parent, Some(first.id));
            assert_eq!(gate.state.lock().unwrap().roots, 1);
            drop(nested);
            drop(first);
            drop(root.await.unwrap());
            queued(&gate, 0, 0);
            let state = gate.state.lock().unwrap();
            assert!(state.suspended.is_empty() && state.waiting_roots.is_empty());
            assert!(state.running.is_empty() && !state.roots_masked);
        });
}

#[cfg(feature = "async-ipc")]
#[test]
fn waiting_callback_reuses_full_connection_without_stealing_a_new_root_slot() {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let gate = Arc::new(Admission::new(WorkerChannel {
                max_in_flight: 2.try_into().unwrap(),
                ..Default::default()
            }));
            let (a, b, c) = (Some("a"), Some("b"), Some("c"));
            let first = gate.enter_async(a, 1, until(), None).await.unwrap();
            let second = gate.enter_async(b, 1, until(), None).await.unwrap();
            let child = gate
                .enter_async(
                    c,
                    1,
                    until(),
                    Some(Parent {
                        id: first.id,
                        depth: 1,
                        held: vec![a],
                    }),
                )
                .await
                .unwrap();
            let mut later = Box::pin(gate.enter_async(Some("free"), 5, until(), None));
            let mut nested = Box::pin(gate.enter_async(
                c,
                2,
                until(),
                Some(Parent {
                    id: second.id,
                    depth: 1,
                    held: vec![b],
                }),
            ));
            poll_fn(|cx| {
                assert!(later.as_mut().poll(cx).is_pending());
                assert!(nested.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            queued(&gate, 2, 7);
            drop(child);
            let borrowed = nested.await.unwrap();
            assert_eq!(borrowed.parent, Some(second.id));
            assert_eq!(gate.state.lock().unwrap().roots, 2);
            queued(&gate, 1, 5);
            drop(first);
            let last = later.await.unwrap();
            assert!(last.parent.is_none());
            drop((borrowed, last, second));
            let state = gate.state.lock().unwrap();
            assert!(state.suspended.is_empty() && state.waiting_roots.is_empty());
            assert_eq!(
                (
                    state.roots,
                    state.queue.waiting(),
                    state.queue.queued_bytes()
                ),
                (0, 0, 0)
            );
        });
}

#[cfg(feature = "async-ipc")]
#[test]
fn waiter_cycle_with_one_freeing_sibling_is_not_a_deadlock() {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let gate = Arc::new(Admission::new(WorkerChannel {
                max_in_flight: 3.try_into().unwrap(),
                plugin_limits: [("b".to_owned(), 2.try_into().unwrap())].into(),
                ..Default::default()
            }));
            let (a, b) = (Some("a"), Some("b"));
            let left = gate.enter_async(a, 1, until(), None).await.unwrap();
            let right = gate.enter_async(b, 1, until(), None).await.unwrap();
            let sibling = gate.enter_async(b, 1, until(), None).await.unwrap();
            let mut ab = Box::pin(gate.enter_async(
                b,
                3,
                until(),
                Some(Parent {
                    id: left.id,
                    depth: 1,
                    held: vec![a],
                }),
            ));
            let mut ba = Box::pin(gate.enter_async(
                a,
                5,
                until(),
                Some(Parent {
                    id: right.id,
                    depth: 1,
                    held: vec![b],
                }),
            ));
            poll_fn(|cx| {
                assert!(ab.as_mut().poll(cx).is_pending());
                assert!(ba.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            queued(&gate, 2, 8);
            drop(sibling);
            drop(ab.await.unwrap());
            drop(left);
            drop(ba.await.unwrap());
            drop(right);
            queued(&gate, 0, 0);
            assert!(gate.state.lock().unwrap().suspended.is_empty());
        });
}

#[cfg(feature = "async-ipc")]
#[test]
fn a_signalled_child_cannot_be_overtaken_and_zero_budget_never_waits() {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            for (count, bytes) in [(0, 0), (3, 8)] {
                let gate = Arc::new(Admission::new(WorkerChannel {
                    max_in_flight: 3.try_into().unwrap(),
                    queue_capacity: count,
                    queue_bytes: bytes,
                    ..Default::default()
                }));
                let (a, b, c) = (Some("a"), Some("b"), Some("c"));
                let left = gate.enter_async(a, 1, until(), None).await.unwrap();
                let right = gate.enter_async(b, 1, until(), None).await.unwrap();
                let other = gate.enter_async(c, 1, until(), None).await.unwrap();
                let mut first = Box::pin(gate.enter_async(
                    b,
                    3,
                    until(),
                    Some(Parent {
                        id: left.id,
                        depth: 1,
                        held: vec![a],
                    }),
                ));
                if count == 0 {
                    assert_eq!(first.await.err().unwrap().to_string(), "busy");
                    assert_eq!(
                        gate.enter_async(None, 1, until(), None)
                            .await
                            .err()
                            .unwrap()
                            .to_string(),
                        "busy"
                    );
                    queued(&gate, 0, 0);
                    continue;
                }
                poll_fn(|cx| {
                    assert!(first.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                drop(right);
                let mut second = Box::pin(gate.enter_async(
                    b,
                    5,
                    until(),
                    Some(Parent {
                        id: other.id,
                        depth: 1,
                        held: vec![c],
                    }),
                ));
                poll_fn(|cx| {
                    assert!(second.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                queued(&gate, 2, 8);
                drop(first.await.unwrap());
                drop(second.await.unwrap());
                drop((left, other));
                queued(&gate, 0, 0);
            }
        });
}

#[cfg(feature = "async-ipc")]
#[test]
fn waking_a_waiter_never_holds_the_admission_lock() {
    use std::{
        future::Future,
        task::{Context, Wake, Waker},
    };
    struct Inspect(Arc<Admission>, AtomicBool);
    impl Wake for Inspect {
        fn wake(self: Arc<Self>) {
            assert!(self.0.state.try_lock().is_ok());
            self.1.store(true, Ordering::Release);
        }
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            for close in [false, true] {
                let gate = Arc::new(Admission::new(WorkerChannel::default()));
                let first = gate.enter_async(None, 1, until(), None).await.unwrap();
                let next = Arc::new(Inspect(gate.clone(), AtomicBool::new(false)));
                let waker = Waker::from(next.clone());
                let mut pending = Box::pin(gate.enter_async(None, 1, until(), None));
                assert!(
                    pending
                        .as_mut()
                        .poll(&mut Context::from_waker(&waker))
                        .is_pending()
                );
                if close {
                    gate.close();
                }
                drop(first);
                assert!(next.1.load(Ordering::Acquire));
                assert_eq!(pending.await.is_err(), close);
                queued(&gate, 0, 0);
            }
        });
}
