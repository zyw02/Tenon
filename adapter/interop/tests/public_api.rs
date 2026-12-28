use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::json;
use unified_adapter_interop::{
    BoxFuture, CallOptions, Contract, ContractInvoker, Interop, Method, Result, RoutedCall,
    WorkerRevocation, WorkerRevocationListener, WorkerSpec, current_request_id,
};

struct EchoInvoker;

impl ContractInvoker for EchoInvoker {
    fn call(&self, call: RoutedCall) -> BoxFuture {
        Box::pin(async move { Ok(call.payload) })
    }
}

struct ReenterInvoker {
    interop: Interop,
    consumer: String,
    provider: String,
}

impl ContractInvoker for ReenterInvoker {
    fn call(&self, call: RoutedCall) -> BoxFuture {
        let interop = self.interop.clone();
        let consumer = self.consumer.clone();
        let provider = self.provider.clone();
        let parent = current_request_id();
        Box::pin(async move {
            interop
                .call_remote(RoutedCall {
                    consumer,
                    provider,
                    contract: call.contract.clone(),
                    method: call.method.clone(),
                    payload: call.payload.clone(),
                    parent,
                    deadline: call.deadline,
                })
                .await
        })
    }
}

struct RejectInvoker(Arc<AtomicUsize>);

impl ContractInvoker for RejectInvoker {
    fn call(&self, _call: RoutedCall) -> BoxFuture {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("call_remote dispatched to the binding's Rust invoker")
    }
}

fn contract(methods: Vec<Method>) -> Contract {
    Contract {
        service: "fixture.rpc".into(),
        version: "1".into(),
        methods,
    }
}

fn spec(fixture: &Path) -> WorkerSpec {
    WorkerSpec {
        program: "node".into(),
        args: vec![fixture.display().to_string()],
        cwd: None,
        env: HashMap::new(),
        startup_timeout: Duration::from_millis(750),
        pipe_stdio: false,
    }
}

#[tokio::test]
async fn public_api_supports_worker_and_rust_providers() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/worker.mjs");
    let worker = interop.spawn(spec(&fixture)).await?;

    assert!(!worker.id().is_empty());
    assert_eq!(worker.epoch(), 1);
    assert!(worker.pid() > 0);
    assert!(worker.healthy());
    assert!(interop.worker(worker.id()).is_some());
    assert_eq!(interop.workers().len(), 1);

    interop.bind_remote(
        worker.id(),
        worker.id(),
        contract(vec![
            Method {
                name: "echo".into(),
                sync: false,
            },
            Method {
                name: "syncEcho".into(),
                sync: true,
            },
        ]),
    )?;

    let echoed = worker
        .call(
            "fixture.rpc",
            "1",
            "echo",
            json!({"value": 42}),
            CallOptions::default(),
        )
        .await?;
    assert_eq!(echoed, json!({"value": 42}));

    let sync_echoed = worker
        .call(
            "fixture.rpc",
            "1",
            "syncEcho",
            json!({"value": "sync"}),
            CallOptions {
                timeout: Some(Duration::from_secs(2)),
                parent_request_id: None,
            },
        )
        .await?;
    assert_eq!(sync_echoed, json!({"value": "sync"}));

    interop.bind(
        "consumer",
        "kernel",
        contract(vec![Method {
            name: "echo".into(),
            sync: false,
        }]),
        Arc::new(EchoInvoker),
    )?;
    let provided = interop
        .call_provider(RoutedCall {
            consumer: "consumer".into(),
            provider: "kernel".into(),
            contract: contract(vec![Method {
                name: "echo".into(),
                sync: false,
            }]),
            method: "echo".into(),
            payload: json!({"from": "rust"}),
            parent: None,
            deadline: None,
        })
        .await?;
    assert_eq!(provided, json!({"from": "rust"}));

    interop.stop(worker.id()).await?;
    assert!(!worker.healthy());
    assert!(!root.path().join(worker.id()).join("control.sock").exists());
    assert!(!root.path().join(worker.id()).join("sync.sock").exists());

    let restarted = interop.restart(worker.id()).await?;
    assert_eq!(restarted.id(), worker.id());
    assert_eq!(restarted.epoch(), 2);
    assert!(restarted.healthy());
    assert_eq!(
        restarted
            .call(
                "fixture.rpc",
                "1",
                "echo",
                json!({"after": "restart"}),
                CallOptions::default(),
            )
            .await?,
        json!({"after": "restart"})
    );

    interop.shutdown().await?;
    assert!(interop.workers().is_empty());
    Ok(())
}

#[tokio::test]
async fn call_remote_bypasses_invoker_and_allows_provider_parent_chain() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/worker.mjs");
    let worker_b = interop.spawn(spec(&fixture)).await?;
    let contract = contract(vec![Method {
        name: "makeReference".into(),
        sync: false,
    }]);
    let unexpected_calls = Arc::new(AtomicUsize::new(0));

    interop.bind(
        worker_b.id(),
        "A",
        contract.clone(),
        Arc::new(ReenterInvoker {
            interop: interop.clone(),
            consumer: "A".into(),
            provider: worker_b.id().into(),
        }),
    )?;
    interop.bind(
        "A",
        worker_b.id(),
        contract.clone(),
        Arc::new(RejectInvoker(unexpected_calls.clone())),
    )?;

    let reference = interop
        .call_provider(RoutedCall {
            consumer: worker_b.id().into(),
            provider: "A".into(),
            contract,
            method: "makeReference".into(),
            payload: json!({"token": "callback-token"}),
            parent: None,
            deadline: None,
        })
        .await?;
    assert_eq!(unexpected_calls.load(Ordering::SeqCst), 0);
    assert_eq!(reference["$aiosRef"]["owner"], json!(worker_b.id()));

    let invoked = interop
        .call_provider(RoutedCall {
            consumer: worker_b.id().into(),
            provider: worker_b.id().into(),
            contract: Contract {
                service: "interop.reference".into(),
                version: "1.0".into(),
                methods: Vec::new(),
            },
            method: "invoke".into(),
            payload: json!({"reference": reference, "method": "run", "args": []}),
            parent: None,
            deadline: None,
        })
        .await?;
    assert_eq!(invoked["callback"], true);
    assert_eq!(invoked["owner"], json!(worker_b.id()));
    interop.shutdown().await
}

struct RecordingListener {
    notices: Mutex<Vec<WorkerRevocation>>,
    tx: tokio::sync::mpsc::UnboundedSender<WorkerRevocation>,
    sleep_ms: u64,
    entered: Option<Arc<AtomicBool>>,
}

impl WorkerRevocationListener for RecordingListener {
    fn worker_revoked(&self, revocation: WorkerRevocation) {
        if let Some(entered) = &self.entered {
            entered.store(true, Ordering::SeqCst);
        }
        if self.sleep_ms > 0 {
            std::thread::sleep(Duration::from_millis(self.sleep_ms));
        }
        self.notices
            .lock()
            .expect("notices poisoned")
            .push(revocation.clone());
        let _ = self.tx.send(revocation);
    }
}

fn sigkill(pid: u32) {
    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .expect("kill command")
            .success()
    );
}

#[tokio::test]
async fn revocation_listener_replays_late_crash_and_uses_weak_ownership() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/worker.mjs");
    let worker = interop.spawn(spec(&fixture)).await?;
    sigkill(worker.pid());
    tokio::time::timeout(Duration::from_secs(5), async {
        while worker.healthy() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker revocation before listener registration");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let listener = Arc::new(RecordingListener {
        notices: Mutex::new(Vec::new()),
        tx,
        sleep_ms: 0,
        entered: None,
    });
    interop.on_worker_revoked(listener.clone());
    // Interop must retain only a Weak reference to the listener.
    assert_eq!(Arc::strong_count(&listener), 1);
    let replayed = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("late replay timeout")
        .expect("revocation channel open");
    assert_eq!(replayed.worker_id, worker.id());
    assert_eq!(replayed.epoch, 1);
    assert_eq!(
        listener
            .notices
            .lock()
            .expect("notices poisoned")
            .as_slice(),
        &[WorkerRevocation {
            worker_id: worker.id().into(),
            epoch: 1,
        }]
    );

    let weak = Arc::downgrade(&listener);
    drop(listener);
    assert!(weak.upgrade().is_none(), "listener must be droppable");
    interop.shutdown().await
}

#[tokio::test]
async fn revocation_listener_skips_deliberate_stops_and_reports_exact_epoch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/worker.mjs");
    let worker = interop.spawn(spec(&fixture)).await?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let listener = Arc::new(RecordingListener {
        notices: Mutex::new(Vec::new()),
        tx,
        sleep_ms: 0,
        entered: None,
    });
    interop.on_worker_revoked(listener.clone());
    assert_eq!(Arc::strong_count(&listener), 1);

    interop.stop(worker.id()).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), rx.recv())
            .await
            .is_err(),
        "deliberate stop must not emit an unexpected revocation"
    );

    let second = interop.restart(worker.id()).await?;
    assert_eq!(second.epoch(), 2);
    sigkill(second.pid());
    let notice = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("crash notification timeout")
        .expect("revocation channel open");
    assert_eq!(notice.worker_id, second.id());
    assert_eq!(notice.epoch, 2);
    assert_eq!(second.epoch(), 2, "notification must not mutate epoch");

    // A listener registering after epoch 3 is live still receives the exact
    // epoch-2 revocation from replay, so it can fence the stale generation.
    let third = interop.restart(second.id()).await?;
    assert_eq!(third.epoch(), 3);
    assert!(third.healthy());
    let (late_tx, mut late_rx) = tokio::sync::mpsc::unbounded_channel();
    let late_listener = Arc::new(RecordingListener {
        notices: Mutex::new(Vec::new()),
        tx: late_tx,
        sleep_ms: 0,
        entered: None,
    });
    interop.on_worker_revoked(late_listener);
    let late_notice = tokio::time::timeout(Duration::from_secs(2), late_rx.recv())
        .await
        .expect("late replay timeout")
        .expect("late replay channel open");
    assert_eq!(late_notice.worker_id, third.id());
    assert_eq!(late_notice.epoch, 2);
    assert!(third.healthy(), "epoch-2 replay must not revoke epoch 3");
    interop.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revocation_listener_runs_without_transport_locks_held() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/worker.mjs");
    let worker = interop.spawn(spec(&fixture)).await?;
    let entered = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let listener = Arc::new(RecordingListener {
        notices: Mutex::new(Vec::new()),
        tx,
        sleep_ms: 250,
        entered: Some(entered.clone()),
    });
    interop.on_worker_revoked(listener.clone());

    sigkill(worker.pid());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !entered.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("listener started");

    // While the listener is still sleeping on its task thread, transport
    // operations on other threads must proceed without waiting for it.
    let started = std::time::Instant::now();
    assert_eq!(interop.workers().len(), 1);
    let _ = interop.worker(worker.id());
    assert!(started.elapsed() < Duration::from_millis(100));
    let notice = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("slow listener completion")
        .expect("revocation channel open");
    assert_eq!(notice.epoch, 1);
    interop.shutdown().await
}
