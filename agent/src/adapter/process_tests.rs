use super::*;
use std::path::Path;

fn command(args: Vec<String>) -> WorkerCommand {
    WorkerCommand {
        program: std::env::var("AIOS_NODE").expect("set AIOS_NODE").into(),
        args,
        timeout: Duration::from_secs(8),
        env: Vec::new(),
    }
}

fn file(f: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(f)
        .to_string_lossy()
        .into_owned()
}

fn concurrent() -> WorkerChannel {
    WorkerChannel {
        max_in_flight: 2.try_into().unwrap(),
        ..Default::default()
    }
}

fn no_callback(_: &str, _: Value) -> Result<Value> {
    Err("unexpected callback".into())
}

#[cfg(feature = "async-ipc")]
#[path = "async_process_tests.rs"]
mod asynchronous;

#[test]
#[ignore = "requires AIOS_NODE and AIOS_DSH_ROOT"]
fn later_dsh_call_can_finish_first_and_reenter_its_own_callback() {
    let peer = Peer::start(
        &command(vec![
            file("adapters/dsh-hooks.mjs"),
            std::env::var("AIOS_DSH_ROOT").unwrap(),
            file("tests/dsh-hook-fixture.mjs"),
        ]),
        concurrent(),
    )
    .unwrap();
    let input = |id| json!({"call":{"name":"probe","id":id,"arguments":{"text":id}}});
    let (started, first) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    thread::scope(|threads| {
        let slow_peer = &peer;
        let slow = threads.spawn(move || {
            slow_peer
                .request(
                    "hook.around_tool",
                    input("a"),
                    || false,
                    |method, _| {
                        assert_eq!(method, "hook.next");
                        started.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(4)).unwrap();
                        Ok(json!({"failed":false,"data":"a"}))
                    },
                )
                .unwrap()
        });
        first.recv_timeout(Duration::from_secs(2)).unwrap();
        let fast = peer.request(
            "hook.around_tool",
            input("b"),
            || false,
            |method, _| {
                assert_eq!(method, "hook.next");
                let nested =
                    peer.request("hook.before_tool", input("blocked"), || false, no_callback)?;
                Ok(json!({"failed":false,"data":nested["kind"]}))
            },
        );
        release.send(()).unwrap();
        assert_eq!(slow.join().unwrap()["data"], "DSH:a");
        assert_eq!(fast.unwrap()["data"], "DSH:deny");
    });
    peer.shutdown().unwrap();
}

#[test]
#[ignore = "requires AIOS_NODE"]
fn old_worker_cannot_be_silently_enabled_for_parallel_dispatch() {
    let cmd = command(vec![file("tests/multi-slot-worker.mjs")]);
    assert!(Peer::start(&cmd, concurrent()).is_err());
    let serial = Peer::start(&cmd, WorkerChannel::default()).unwrap();
    assert_eq!(
        serial
            .request("describe", Value::Null, || false, no_callback)
            .unwrap(),
        json!(["tool", "around_tool"])
    );
    serial.shutdown().unwrap();
}

#[test]
#[ignore = "requires AIOS_NODE (Node 24)"]
fn host_abort_keeps_its_slot_until_ack_and_leaves_the_other_call_alive() {
    let cmd = command(vec![file("tests/channel-worker.mjs")]);
    let peer = Peer::start(
        &cmd,
        WorkerChannel {
            queue_capacity: 0,
            queue_bytes: 0,
            ..concurrent()
        },
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    let (entered, start) = mpsc::channel();
    let (observed, ack) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    thread::scope(|scope| {
        let first = scope.spawn(|| {
            peer.request(
                "running",
                Value::Null,
                || stop.load(Ordering::Acquire),
                |method, _| {
                    assert_eq!(method, "ready");
                    entered.send(()).unwrap();
                    Ok(Value::Null)
                },
            )
        });
        start.recv_timeout(Duration::from_secs(3)).unwrap();
        let same_peer = &peer;
        let witness = scope.spawn(move || {
            same_peer.request(
                "witness",
                Value::Null,
                || false,
                |method, _| {
                    assert_eq!(method, "still_running");
                    observed.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(2)).unwrap();
                    Ok(Value::Null)
                },
            )
        });
        stop.store(true, Ordering::Release);
        ack.recv_timeout(Duration::from_secs(3)).unwrap();
        let error = peer
            .request("echo", json!(1), || false, no_callback)
            .unwrap_err();
        resume.send(()).unwrap();
        assert_eq!(error.to_string(), "busy");
        assert!(
            first
                .join()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
        assert_eq!(witness.join().unwrap().unwrap(), "done");
    });
    assert_eq!(
        peer.request("echo", json!(2), || false, no_callback)
            .unwrap(),
        2
    );
    peer.shutdown().unwrap();
}

#[test]
#[ignore = "requires AIOS_NODE (Node 24)"]
fn transport_loss_ends_every_wait_and_rejects_new_calls() {
    let peer = Peer::start(
        &command(vec![file("tests/channel-worker.mjs")]),
        concurrent(),
    )
    .unwrap();
    thread::scope(|scope| {
        let waiting: Vec<_> = (0..5)
            .map(|_| scope.spawn(|| peer.request("disconnect", Value::Null, || false, no_callback)))
            .collect();
        for work in waiting {
            let error = work.join().unwrap().unwrap_err().to_string();
            assert!(error.contains("worker"), "{error}");
            assert!(!error.contains("timed out"), "{error}");
        }
    });
    assert!(
        peer.request("echo", Value::Null, || false, no_callback)
            .is_err()
    );
    assert!(peer.transport.routes.lock().unwrap().active.is_empty());
}

#[test]
fn reply_routes_enforce_identity_authority_and_single_completion() {
    let routes = Routes::default();
    let attach = |id, signals| {
        let (inbox, rx) = mpsc::sync_channel(1);
        routes.lock().unwrap().active.insert(
            id,
            Route {
                inbox: Inbox::Thread(inbox),
                #[cfg(feature = "async-ipc")]
                mount: None,
                #[cfg(feature = "async-ipc")]
                drain: None,
                signals,
                finished: false,
            },
        );
        rx
    };
    let first = Arc::new(RequestSignals::default());
    let second = Arc::new(RequestSignals::default());
    let a = attach(1, Some(first.clone()));
    let b = attach(2, Some(second.clone()));
    let _plain = attach(3, None);
    assert!(!dispatch(&routes, json!({"v":2,"id":1,"value":1})));
    assert!(!dispatch(&routes, json!({"v":1,"id":4,"value":4})));
    assert!(!dispatch(&routes, json!({"v":1,"id":3,"control":"cancel"})));
    assert!(dispatch(&routes, json!({"v":1,"id":1,"control":"cancel"})));
    assert!(first.cancel.load(Ordering::Acquire));
    assert!(!second.cancel.load(Ordering::Acquire));
    assert!(dispatch(&routes, json!({"v":1,"id":2,"value":"second"})));
    assert_eq!(b.try_recv().unwrap()["value"], "second");
    assert!(!dispatch(&routes, json!({"v":1,"id":2,"value":"twice"})));
    assert!(a.try_recv().is_err());
    assert!(dispatch(&routes, json!({"v":1,"id":1,"value":"first"})));
    assert_eq!(a.try_recv().unwrap()["value"], "first");
    disconnect(&routes);
    assert!(routes.lock().unwrap().closed);
    assert!(!dispatch(&routes, json!({"v":1,"id":1,"value":"late"})));
}
