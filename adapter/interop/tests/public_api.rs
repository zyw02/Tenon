use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aios_adapter_interop::{
    BoxFuture, CallOptions, Contract, ContractInvoker, Interop, Method, Result, RoutedCall,
    WorkerSpec, current_request_id,
};
use serde_json::json;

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
