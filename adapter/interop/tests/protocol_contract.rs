use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use unified_adapter_interop::{
    CallOptions, Contract, Interop, Method, Result, RoutedCall, WorkerHandle, WorkerSpec,
};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/worker.mjs")
}

fn spec(mode: Option<&str>) -> WorkerSpec {
    let mut env = HashMap::new();
    if let Some(mode) = mode {
        env.insert("FIXTURE_MODE".into(), mode.into());
    }
    WorkerSpec {
        program: "node".into(),
        args: vec![fixture().display().to_string()],
        cwd: None,
        env,
        startup_timeout: Duration::from_millis(750),
        pipe_stdio: false,
    }
}

fn contract(methods: &[(&str, bool)]) -> Contract {
    Contract {
        service: "fixture.rpc".into(),
        version: "1".into(),
        methods: methods
            .iter()
            .map(|(name, sync)| Method {
                name: (*name).into(),
                sync: *sync,
            })
            .collect(),
    }
}

async fn spawn_with(interop: &Interop, methods: &[(&str, bool)]) -> Result<WorkerHandle> {
    let worker = interop.spawn(spec(None)).await?;
    interop.bind_remote(worker.id(), worker.id(), contract(methods))?;
    Ok(worker)
}

fn deadline_after(milliseconds: u64) -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
        + milliseconds
}

fn options(timeout: Duration) -> CallOptions {
    CallOptions {
        timeout: Some(timeout),
        parent_request_id: None,
    }
}

fn process_is_alive(pid: u32) -> bool {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        return stat
            .rsplit_once(") ")
            .is_none_or(|(_, state)| !state.starts_with('Z'));
    }
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .is_ok_and(|status| status.success())
}

#[tokio::test]
async fn disconnect_is_outcome_unknown_and_restart_uses_a_new_epoch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let worker = spawn_with(
        &interop,
        &[("echo", false), ("syncEcho", true), ("disconnect", false)],
    )
    .await?;

    let error = worker
        .call(
            "fixture.rpc",
            "1",
            "disconnect",
            Value::Null,
            options(Duration::from_secs(2)),
        )
        .await
        .expect_err("a dispatched call cannot succeed after provider EOF");
    assert_eq!(error.code(), "outcome_unknown");
    assert!(error.started());
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!root.path().join(worker.id()).join("control.sock").exists());
    assert!(!root.path().join(worker.id()).join("sync.sock").exists());

    let restarted = interop.restart(worker.id()).await?;
    assert_eq!(restarted.epoch(), worker.epoch() + 1);
    assert_eq!(
        restarted
            .call(
                "fixture.rpc",
                "1",
                "echo",
                json!({"value": "alive"}),
                CallOptions::default(),
            )
            .await?,
        json!({"value": "alive"})
    );
    interop.shutdown().await
}

#[tokio::test]
async fn deadlines_cancel_and_late_responses_do_not_poison_the_epoch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let worker = spawn_with(
        &interop,
        &[
            ("slow", false),
            ("echo", false),
            ("cancel", false),
            ("cancelCount", false),
            ("cancelReasons", false),
        ],
    )
    .await?;

    let too_large = worker
        .call(
            "fixture.rpc",
            "1",
            "echo",
            json!({"data": "x".repeat(1024 * 1024)}),
            CallOptions::default(),
        )
        .await
        .expect_err("outgoing frames are bounded before dispatch");
    assert_eq!(too_large.code(), "too_large");
    assert!(!too_large.started());
    assert!(worker.healthy());

    let error = worker
        .call(
            "fixture.rpc",
            "1",
            "slow",
            json!({"delayMs": 180}),
            options(Duration::from_millis(30)),
        )
        .await
        .expect_err("the deadline must win");
    assert_eq!(error.code(), "deadline_exceeded");
    assert!(worker.healthy());
    let cancelled = worker
        .call(
            "fixture.rpc",
            "1",
            "cancel",
            Value::Null,
            options(Duration::from_millis(30)),
        )
        .await
        .expect_err("a cancelled request still completes at its caller deadline");
    assert_eq!(cancelled.code(), "deadline_exceeded");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        worker
            .call(
                "fixture.rpc",
                "1",
                "cancelCount",
                Value::Null,
                CallOptions::default(),
            )
            .await?,
        json!(1)
    );
    assert_eq!(
        worker
            .call(
                "fixture.rpc",
                "1",
                "cancelReasons",
                Value::Null,
                CallOptions::default(),
            )
            .await?,
        json!(["deadline_exceeded"])
    );
    tokio::time::sleep(Duration::from_millis(170)).await;
    assert_eq!(
        worker
            .call(
                "fixture.rpc",
                "1",
                "echo",
                json!({"value": "still healthy"}),
                CallOptions::default(),
            )
            .await?,
        json!({"value": "still healthy"})
    );
    interop.shutdown().await
}

#[tokio::test]
async fn cancel_reason_is_forwarded_and_legacy_cancel_is_explicit() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let caller = interop.spawn(spec(None)).await?;
    let provider = interop.spawn(spec(None)).await?;
    interop.bind_remote(
        caller.id(),
        caller.id(),
        contract(&[
            ("startChild", false),
            ("sendCancel", false),
            ("finishChild", false),
        ]),
    )?;
    interop.bind_remote(caller.id(), provider.id(), contract(&[("cancel", false)]))?;
    interop.bind_remote(
        provider.id(),
        provider.id(),
        contract(&[
            ("pendingCancel", false),
            ("cancelReasons", false),
            ("echo", false),
        ]),
    )?;

    for (reason, expected) in [
        (Some("deadline_exceeded"), "deadline_exceeded"),
        (Some("cancelled"), "cancelled"),
        (None, "cancelled"),
    ] {
        let started = caller
            .call(
                "fixture.rpc",
                "1",
                "startChild",
                json!({}),
                options(Duration::from_secs(2)),
            )
            .await?;
        let child_id = started["requestId"]
            .as_str()
            .expect("child request id")
            .to_owned();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if provider
                    .call(
                        "fixture.rpc",
                        "1",
                        "pendingCancel",
                        json!({}),
                        options(Duration::from_secs(1)),
                    )
                    .await
                    .expect("query pending cancel")
                    == json!(true)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("child cancel request reached provider");

        caller
            .call(
                "fixture.rpc",
                "1",
                "sendCancel",
                json!({
                    "requestId": child_id,
                    "includeReason": reason.is_some(),
                    "reason": reason,
                }),
                options(Duration::from_secs(2)),
            )
            .await?;
        let finished = caller
            .call(
                "fixture.rpc",
                "1",
                "finishChild",
                json!({"requestId": child_id}),
                options(Duration::from_secs(2)),
            )
            .await?;
        assert_eq!(finished, json!({"code": expected}));
        let reasons = provider
            .call(
                "fixture.rpc",
                "1",
                "cancelReasons",
                Value::Null,
                CallOptions::default(),
            )
            .await?;
        assert_eq!(
            reasons.as_array().and_then(|list| list.last()),
            Some(&json!(expected))
        );
    }

    assert!(caller.healthy() && provider.healthy());
    interop.shutdown().await
}

#[tokio::test]
async fn invalid_cancel_reason_on_wire_fails_closed() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let worker = interop.spawn(spec(None)).await?;
    let peer = interop.spawn(spec(None)).await?;
    interop.bind_remote(worker.id(), worker.id(), contract(&[("sendCancel", false)]))?;
    interop.bind_remote(peer.id(), peer.id(), contract(&[("echo", false)]))?;

    let _ = worker
        .call(
            "fixture.rpc",
            "1",
            "sendCancel",
            json!({
                "requestId": uuid::Uuid::new_v4().to_string(),
                "reason": "not-a-cancel-reason",
            }),
            options(Duration::from_secs(1)),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while worker.healthy() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("invalid cancel reason revokes the sending epoch");

    assert!(peer.healthy());
    assert_eq!(
        peer.call(
            "fixture.rpc",
            "1",
            "echo",
            json!({"healthy": true}),
            CallOptions::default(),
        )
        .await?,
        json!({"healthy": true})
    );
    interop.shutdown().await
}

#[tokio::test]
async fn nested_calls_inherit_and_cannot_extend_the_parent_deadline() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let worker = spawn_with(
        &interop,
        &[
            ("echo", false),
            ("nestedEcho", false),
            ("nestedExtend", false),
        ],
    )
    .await?;

    let nested = worker
        .call(
            "fixture.rpc",
            "1",
            "nestedEcho",
            json!({"value": 7}),
            options(Duration::from_secs(1)),
        )
        .await?;
    assert_eq!(nested, json!({"nested": {"value": 7}}));

    let extended = worker
        .call(
            "fixture.rpc",
            "1",
            "nestedExtend",
            Value::Null,
            options(Duration::from_secs(1)),
        )
        .await
        .expect_err("a child cannot extend its parent's absolute deadline");
    assert_eq!(extended.code(), "invalid_request");
    assert!(worker.healthy());
    interop.shutdown().await
}

#[tokio::test]
async fn startup_authenticates_hello_and_rejects_bad_frames() -> Result<()> {
    for mode in ["bad_token", "wrong_pid", "malformed", "oversize"] {
        let root = tempfile::tempdir()?;
        let interop = Interop::new(root.path())?;
        let error = interop
            .spawn(spec(Some(mode)))
            .await
            .expect_err("bad startup must not create a healthy worker");
        assert!(
            error.code() == "permission_denied"
                || error.code() == "invalid_request"
                || error.code() == "too_large"
                || error.code() == "dependency_unavailable",
            "unexpected error for {mode}: {error:?}"
        );
        assert!(interop.workers().is_empty());
        interop.shutdown().await?;
    }

    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let error = interop
        .spawn(spec(Some("control_only")))
        .await
        .expect_err("both channels are mandatory");
    assert_eq!(error.code(), "deadline_exceeded");
    interop.shutdown().await
}

#[tokio::test]
async fn pipe_stdio_is_independent_from_protocol_channels() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let mut worker_spec = spec(None);
    worker_spec.pipe_stdio = true;
    worker_spec.env.insert("FIXTURE_STDIO".into(), "1".into());
    let worker = interop.spawn(worker_spec).await?;
    interop.bind_remote(worker.id(), worker.id(), contract(&[("echo", false)]))?;

    let mut stdin = worker.take_stdin().expect("piped stdin");
    let stdout = worker.take_stdout().expect("piped stdout");
    assert!(worker.take_stdin().is_none());
    assert!(worker.take_stdout().is_none());
    stdin.write_all(b"plain io\n").await?;
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).await?;
    assert_eq!(line, "stdio:plain io\n");
    assert_eq!(
        worker
            .call(
                "fixture.rpc",
                "1",
                "echo",
                json!({"value": "protocol"}),
                CallOptions::default(),
            )
            .await?,
        json!({"value": "protocol"})
    );
    interop.shutdown().await
}

fn reference_call_for(
    consumer: &str,
    worker: &WorkerHandle,
    method: &str,
    payload: Value,
) -> RoutedCall {
    RoutedCall {
        consumer: consumer.into(),
        provider: worker.id().into(),
        contract: Contract {
            service: "interop.reference".into(),
            version: "1.0".into(),
            methods: vec![],
        },
        method: method.into(),
        payload,
        parent: None,
        deadline: Some(2_000_000_000_000),
    }
}

fn reference_call(worker: &WorkerHandle, method: &str, payload: Value) -> RoutedCall {
    reference_call_for("kernel", worker, method, payload)
}

#[tokio::test]
async fn reference_grants_are_scanned_scoped_and_revocable() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let worker = interop.spawn(spec(None)).await?;
    let methods = contract(&[("makeReference", false), ("returnReference", false)]);
    interop.bind_remote("kernel", worker.id(), methods.clone())?;
    interop.bind_remote("third", worker.id(), methods)?;

    let tag = interop
        .call_provider(RoutedCall {
            consumer: "kernel".into(),
            provider: worker.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"token": "callback-token"}),
            parent: None,
            deadline: None,
        })
        .await?;

    let invoked = interop
        .call_provider(reference_call(
            &worker,
            "invoke",
            json!({"reference": tag.clone(), "method": "run", "args": [1, 2]}),
        ))
        .await?;
    assert_eq!(invoked["callback"], true);
    assert_eq!(invoked["args"], json!([1, 2]));

    let returned = interop
        .call_provider(RoutedCall {
            consumer: "kernel".into(),
            provider: worker.id().into(),
            contract: contract(&[("returnReference", false)]),
            method: "returnReference".into(),
            payload: tag.clone(),
            parent: None,
            deadline: None,
        })
        .await?;
    assert_eq!(returned, tag);

    let sync_tag = interop
        .call_provider(RoutedCall {
            consumer: "kernel".into(),
            provider: worker.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"token": "sync-token", "sync": true}),
            parent: None,
            deadline: None,
        })
        .await?;
    let sync_result = interop
        .call_provider(reference_call(
            &worker,
            "invoke",
            json!({"reference": sync_tag.clone(), "method": "render", "args": ["ok"]}),
        ))
        .await?;
    assert_eq!(sync_result["syncCallback"], true);
    assert_eq!(sync_result["method"], "render");

    let mixed_channel = interop
        .call_provider(reference_call(
            &worker,
            "invoke",
            json!({
                "reference": sync_tag.clone(),
                "methodSync": false,
                "method": "render",
                "args": ["mixed-async"],
            }),
        ))
        .await?;
    assert_eq!(mixed_channel["syncCallback"], true);
    assert_eq!(mixed_channel["method"], "render");
    let invalid_metadata = interop
        .call_provider(reference_call(
            &worker,
            "invoke",
            json!({
                "reference": sync_tag,
                "methodSync": "not-a-boolean",
                "method": "render",
                "args": [],
            }),
        ))
        .await
        .expect_err("reference methodSync must be a boolean");
    assert!(invalid_metadata.to_string().contains("must be a boolean"));

    let signal = interop
        .call_provider(RoutedCall {
            consumer: "kernel".into(),
            provider: worker.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"kind": "signal", "token": "signal-token"}),
            parent: None,
            deadline: None,
        })
        .await?;
    let aborted = interop
        .call_provider(reference_call(
            &worker,
            "signalAbort",
            json!({"reference": signal}),
        ))
        .await?;
    assert_eq!(aborted["aborted"], "signal-token");

    let third_party = interop
        .call_provider(RoutedCall {
            consumer: "third".into(),
            provider: worker.id().into(),
            contract: contract(&[("returnReference", false)]),
            method: "returnReference".into(),
            payload: tag.clone(),
            parent: None,
            deadline: None,
        })
        .await
        .expect_err("a grant cannot be re-exported to a third worker");
    assert_eq!(third_party.code(), "permission_denied");

    let third_tag = interop
        .call_provider(RoutedCall {
            consumer: "third".into(),
            provider: worker.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"token": "callback-token"}),
            parent: None,
            deadline: None,
        })
        .await?;
    assert_eq!(third_tag, tag);

    let mut forged_kind = tag.clone();
    forged_kind["$aiosRef"]["kind"] = json!("signal");
    let forged_kind_error = interop
        .call_provider(reference_call(
            &worker,
            "signalAbort",
            json!({"reference": forged_kind}),
        ))
        .await
        .expect_err("reference kind metadata cannot be forged");
    assert_eq!(forged_kind_error.code(), "permission_denied");

    let mut forged = tag.clone();
    forged["$aiosRef"]["token"] = json!("forged");
    let forged_error = interop
        .call_provider(reference_call(
            &worker,
            "invoke",
            json!({"reference": forged, "method": null, "args": []}),
        ))
        .await
        .expect_err("an ungranted forged token must not invoke");
    assert_eq!(forged_error.code(), "permission_denied");

    interop
        .call_provider(reference_call(
            &worker,
            "release",
            json!({"references": [tag.clone()]}),
        ))
        .await?;
    let still_granted = interop
        .call_provider(reference_call_for(
            "third",
            &worker,
            "invoke",
            json!({"reference": tag.clone(), "method": "run", "args": [3]}),
        ))
        .await?;
    assert_eq!(still_granted["callback"], true);
    interop
        .call_provider(reference_call_for(
            "third",
            &worker,
            "release",
            json!({"references": [tag.clone()]}),
        ))
        .await?;
    let released = interop
        .call_provider(reference_call(
            &worker,
            "invoke",
            json!({"reference": tag, "method": null, "args": []}),
        ))
        .await
        .expect_err("release revokes the exact grant");
    assert_eq!(released.code(), "permission_denied");
    interop.shutdown().await
}

#[tokio::test]
async fn owner_abort_is_broadcast_to_grantees_not_echoed_to_owner() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let owner = interop.spawn(spec(None)).await?;
    let grantee = interop.spawn(spec(None)).await?;
    interop.bind_remote(
        grantee.id(),
        owner.id(),
        contract(&[("makeReference", false)]),
    )?;
    interop.bind_remote(owner.id(), owner.id(), contract(&[("signalState", false)]))?;
    interop.bind_remote(
        grantee.id(),
        grantee.id(),
        contract(&[("signalState", false)]),
    )?;
    let tag = interop
        .call_provider(RoutedCall {
            consumer: grantee.id().into(),
            provider: owner.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"kind": "signal", "token": "owner-abort"}),
            parent: None,
            deadline: None,
        })
        .await?;
    let outcome = interop
        .call_provider(reference_call_for(
            owner.id(),
            &owner,
            "signalAbort",
            json!({"reference": tag}),
        ))
        .await?;
    assert_eq!(outcome["aborted"], "owner-abort");
    assert_eq!(
        grantee
            .call(
                "fixture.rpc",
                "1",
                "signalState",
                json!({"token": "owner-abort"}),
                CallOptions::default(),
            )
            .await?["aborted"],
        true
    );
    assert_eq!(
        owner
            .call(
                "fixture.rpc",
                "1",
                "signalState",
                json!({"token": "owner-abort"}),
                CallOptions::default(),
            )
            .await?["aborted"],
        false
    );
    interop.shutdown().await
}

#[tokio::test]
async fn abort_continues_to_other_grantees_after_a_recipient_disconnects() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let owner = interop.spawn(spec(None)).await?;
    let first = interop.spawn(spec(None)).await?;
    let second = interop.spawn(spec(None)).await?;
    let (failing, surviving) = if first.id() < second.id() {
        (&first, &second)
    } else {
        (&second, &first)
    };
    let mut tag = Value::Null;
    for grantee in [&first, &second] {
        interop.bind_remote(
            grantee.id(),
            owner.id(),
            contract(&[("makeReference", false)]),
        )?;
        interop.bind_remote(
            grantee.id(),
            grantee.id(),
            contract(&[("armAbortDisconnect", false), ("signalState", false)]),
        )?;
        tag = interop
            .call_provider(RoutedCall {
                consumer: grantee.id().into(),
                provider: owner.id().into(),
                contract: contract(&[("makeReference", false)]),
                method: "makeReference".into(),
                payload: json!({"kind": "signal", "token": "owner-abort"}),
                parent: None,
                deadline: None,
            })
            .await?;
        if grantee.id() == failing.id() {
            grantee
                .call(
                    "fixture.rpc",
                    "1",
                    "armAbortDisconnect",
                    Value::Null,
                    CallOptions::default(),
                )
                .await?;
        }
        if grantee.id() == surviving.id() {
            assert_eq!(tag["$aiosRef"]["token"], "owner-abort");
        }
    }
    let error = interop
        .call_provider(reference_call_for(
            owner.id(),
            &owner,
            "signalAbort",
            json!({"reference": tag}),
        ))
        .await
        .expect_err("a disconnected recipient must be reported after all deliveries");
    assert_eq!(error.code(), "outcome_unknown");
    assert_eq!(
        surviving
            .call(
                "fixture.rpc",
                "1",
                "signalState",
                json!({"token": "owner-abort"}),
                CallOptions::default(),
            )
            .await?["aborted"],
        true
    );
    interop.shutdown().await
}

#[tokio::test]
async fn abort_result_is_not_overwritten_by_an_ignored_recipient() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let owner = interop.spawn(spec(None)).await?;
    let first = interop.spawn(spec(None)).await?;
    let second = interop.spawn(spec(None)).await?;
    let (answering, ignoring) = if first.id() < second.id() {
        (&first, &second)
    } else {
        (&second, &first)
    };
    let mut tag = Value::Null;
    for grantee in [&first, &second] {
        interop.bind_remote(
            grantee.id(),
            owner.id(),
            contract(&[("makeReference", false)]),
        )?;
        interop.bind_remote(
            grantee.id(),
            grantee.id(),
            contract(&[("armAbortIgnore", false)]),
        )?;
        tag = interop
            .call_provider(RoutedCall {
                consumer: grantee.id().into(),
                provider: owner.id().into(),
                contract: contract(&[("makeReference", false)]),
                method: "makeReference".into(),
                payload: json!({"kind": "signal", "token": "owner-abort"}),
                parent: None,
                deadline: None,
            })
            .await?;
    }
    ignoring
        .call(
            "fixture.rpc",
            "1",
            "armAbortIgnore",
            Value::Null,
            CallOptions::default(),
        )
        .await?;
    assert!(answering.id() != ignoring.id());
    let outcome = interop
        .call_provider(reference_call_for(
            owner.id(),
            &owner,
            "signalAbort",
            json!({"reference": tag}),
        ))
        .await?;
    assert_eq!(outcome["aborted"], "owner-abort");
    interop.shutdown().await
}

#[tokio::test]
async fn reexport_is_rejected_while_the_last_release_is_in_flight() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let owner = interop.spawn(spec(None)).await?;
    let first = interop.spawn(spec(None)).await?;
    let third = interop.spawn(spec(None)).await?;
    interop.bind_remote(
        first.id(),
        owner.id(),
        contract(&[("makeReference", false), ("holdRelease", false)]),
    )?;
    interop.bind_remote(
        third.id(),
        owner.id(),
        contract(&[("makeReference", false)]),
    )?;
    let tag = interop
        .call_provider(RoutedCall {
            consumer: first.id().into(),
            provider: owner.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"token": "callback-token"}),
            parent: None,
            deadline: None,
        })
        .await?;
    first
        .call(
            "fixture.rpc",
            "1",
            "holdRelease",
            json!({"delayMs": 200}),
            CallOptions::default(),
        )
        .await?;
    let pending = {
        let interop = interop.clone();
        let tag = tag.clone();
        let owner = owner.clone();
        let consumer = first.id().to_owned();
        tokio::spawn(async move {
            interop
                .call_provider(reference_call_for(
                    &consumer,
                    &owner,
                    "release",
                    json!({"references": [tag]}),
                ))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let reexport = interop
        .call_provider(RoutedCall {
            consumer: third.id().into(),
            provider: owner.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"token": "callback-token"}),
            parent: None,
            deadline: None,
        })
        .await
        .expect_err("a releasing reference cannot gain a new grant");
    assert_eq!(reexport.code(), "permission_denied");
    pending.await.map_err(|error| {
        unified_adapter_interop::InteropError::new("internal", error.to_string())
    })??;
    let invoke = interop
        .call_provider(reference_call_for(
            third.id(),
            &owner,
            "invoke",
            json!({"reference": tag, "method": "run", "args": []}),
        ))
        .await
        .expect_err("a destroyed reference cannot be invoked by a late grantee");
    assert_eq!(invoke.code(), "permission_denied");
    interop.shutdown().await
}

#[tokio::test]
async fn timed_out_release_cannot_reopen_before_late_owner_completion() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let owner = interop.spawn(spec(None)).await?;
    let first = interop.spawn(spec(None)).await?;
    let third = interop.spawn(spec(None)).await?;
    interop.bind_remote(
        first.id(),
        owner.id(),
        contract(&[("makeReference", false), ("holdRelease", false)]),
    )?;
    interop.bind_remote(
        third.id(),
        owner.id(),
        contract(&[("makeReference", false)]),
    )?;
    let tag = interop
        .call_provider(RoutedCall {
            consumer: first.id().into(),
            provider: owner.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"token": "callback-token"}),
            parent: None,
            deadline: None,
        })
        .await?;
    first
        .call(
            "fixture.rpc",
            "1",
            "holdRelease",
            json!({"delayMs": 200}),
            CallOptions::default(),
        )
        .await?;
    let mut release = reference_call_for(
        first.id(),
        &owner,
        "release",
        json!({"references": [tag.clone()]}),
    );
    release.deadline = Some(deadline_after(50));
    let error = interop
        .call_provider(release)
        .await
        .expect_err("the owner is slower than the release deadline");
    assert_eq!(error.code(), "deadline_exceeded");
    assert!(error.started());
    let reexport = interop
        .call_provider(RoutedCall {
            consumer: third.id().into(),
            provider: owner.id().into(),
            contract: contract(&[("makeReference", false)]),
            method: "makeReference".into(),
            payload: json!({"token": "callback-token"}),
            parent: None,
            deadline: None,
        })
        .await
        .expect_err("an outcome-unknown release cannot reopen the tag");
    assert_eq!(reexport.code(), "permission_denied");
    tokio::time::sleep(Duration::from_millis(220)).await;
    let invoke = interop
        .call_provider(reference_call_for(
            third.id(),
            &owner,
            "invoke",
            json!({"reference": tag, "method": "run", "args": []}),
        ))
        .await
        .expect_err("the late owner cleanup cannot authorize a replacement grant");
    assert_eq!(invoke.code(), "permission_denied");
    interop.shutdown().await
}

#[tokio::test]
async fn nested_sync_callback_can_return_to_its_waiting_ancestor() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let first = interop.spawn(spec(None)).await?;
    let second = interop.spawn(spec(None)).await?;
    interop.bind_remote(
        first.id(),
        first.id(),
        contract(&[("syncOuter", true), ("makeReference", false)]),
    )?;
    interop.bind_remote(first.id(), second.id(), contract(&[("syncCallback", true)]))?;
    let tag = first
        .call(
            "fixture.rpc",
            "1",
            "makeReference",
            json!({"token": "sync-token", "sync": true}),
            CallOptions::default(),
        )
        .await?;
    let result = first
        .call(
            "fixture.rpc",
            "1",
            "syncOuter",
            tag,
            options(Duration::from_secs(2)),
        )
        .await?;
    assert_eq!(result["nested"]["syncCallback"], true);
    assert_eq!(result["nested"]["args"], json!(["nested"]));
    interop.shutdown().await
}

#[tokio::test]
async fn dropping_owner_kills_all_workers_without_shutdown() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let first = interop.spawn(spec(None)).await?;
    let second = interop.spawn(spec(None)).await?;
    let pids = [first.pid(), second.pid()];
    let directories = [
        root.path().join(first.id()).to_path_buf(),
        root.path().join(second.id()).to_path_buf(),
    ];

    drop(interop);
    assert!(!first.healthy());
    assert!(!second.healthy());
    for _ in 0..100 {
        if pids.into_iter().all(|pid| !process_is_alive(pid)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for pid in pids {
        assert!(
            !process_is_alive(pid),
            "worker process {pid} survived its interop owner"
        );
    }
    for directory in directories {
        assert!(!directory.join("control.sock").exists());
        assert!(!directory.join("sync.sock").exists());
        assert!(!directory.exists());
    }
    Ok(())
}

#[tokio::test]
async fn dedicated_bindings_reject_arbitrary_forwarding() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let worker = spawn_with(&interop, &[("echo", false)]).await?;
    let error = worker
        .call(
            "fixture.rpc",
            "1",
            "syncEcho",
            Value::Null,
            CallOptions::default(),
        )
        .await
        .expect_err("unbound method");
    assert_eq!(error.code(), "permission_denied");

    let error = interop
        .call_provider(RoutedCall {
            consumer: "somebody-else".into(),
            provider: worker.id().into(),
            contract: contract(&[("echo", false)]),
            method: "echo".into(),
            payload: Value::Null,
            parent: None,
            deadline: None,
        })
        .await
        .expect_err("bindings are consumer-specific");
    assert_eq!(error.code(), "permission_denied");
    interop.shutdown().await
}

#[tokio::test]
async fn owner_abort_before_first_grant_upgrades_old_signal_payloads() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let owner = interop.spawn(spec(None)).await?;
    let grantee = interop.spawn(spec(None)).await?;
    interop.bind_remote(owner.id(), grantee.id(), contract(&[("echo", false)]))?;
    let baseline_grants = interop.reference_stats().grants;

    let signal_tag = |token: &str| {
        json!({
            "kind": "signal",
            "owner": owner.id(),
            "ownerEpoch": owner.epoch(),
            "token": token,
            "sync": false,
        })
    };

    // Encode the business payload while the signal is still un-aborted.
    let old_tag = signal_tag("sig-before-grant");
    let old_payload = json!({ "options": { "signal": { "$aiosRef": old_tag } } });
    assert_eq!(
        old_payload["options"]["signal"]["$aiosRef"].get("aborted"),
        None
    );

    // Explicit owner abort notification reaches the host with zero grantees,
    // strictly before the first business request carrying that signal.
    let outcome = interop
        .call_provider(reference_call_for(
            owner.id(),
            &owner,
            "signalAbort",
            json!({ "reference": signal_tag("sig-before-grant") }),
        ))
        .await?;
    assert_eq!(outcome["handled"], "ignored");
    assert_eq!(interop.reference_stats().grants, baseline_grants);

    // The unchanged old payload is authorized (granting B) and upgraded before
    // provider decode.
    let echoed = interop
        .call_provider(RoutedCall {
            consumer: owner.id().into(),
            provider: grantee.id().into(),
            contract: contract(&[("echo", false)]),
            method: "echo".into(),
            payload: old_payload.clone(),
            parent: None,
            deadline: None,
        })
        .await?;
    assert_eq!(
        echoed["options"]["signal"]["$aiosRef"]["aborted"],
        json!(true)
    );
    assert_eq!(
        echoed["options"]["signal"]["$aiosRef"]["token"],
        "sig-before-grant"
    );
    assert_eq!(interop.reference_stats().grants, baseline_grants + 1);

    // Later owner exports carrying an explicit stale false stay monotonic.
    let mut stale_false_tag = signal_tag("sig-before-grant");
    stale_false_tag["aborted"] = json!(false);
    let mut stale_false_payload = json!({ "signal": { "$aiosRef": stale_false_tag } });
    let echoed_again = interop
        .call_provider(RoutedCall {
            consumer: owner.id().into(),
            provider: grantee.id().into(),
            contract: contract(&[("echo", false)]),
            method: "echo".into(),
            payload: stale_false_payload.clone(),
            parent: None,
            deadline: None,
        })
        .await?;
    assert_eq!(echoed_again["signal"]["$aiosRef"]["aborted"], json!(true));
    stale_false_payload["signal"]["$aiosRef"]["aborted"] = json!("bad");
    let bad_type = interop
        .call_provider(RoutedCall {
            consumer: owner.id().into(),
            provider: grantee.id().into(),
            contract: contract(&[("echo", false)]),
            method: "echo".into(),
            payload: stale_false_payload,
            parent: None,
            deadline: None,
        })
        .await
        .expect_err("non-boolean aborted metadata fails closed");
    assert_eq!(bad_type.code(), "permission_denied");

    for kind in ["callback", "handle", "promise"] {
        for value in [json!(true), json!(false)] {
            let mut tag = signal_tag("non-signal-aborted");
            tag["kind"] = json!(kind);
            tag["aborted"] = value;
            let error = interop
                .call_provider(RoutedCall {
                    consumer: owner.id().into(),
                    provider: grantee.id().into(),
                    contract: contract(&[("echo", false)]),
                    method: "echo".into(),
                    payload: json!({ "arg": { "$aiosRef": tag } }),
                    parent: None,
                    deadline: None,
                })
                .await
                .expect_err("aborted metadata on a non-signal must fail closed");
            assert_eq!(error.code(), "permission_denied");
        }
    }

    // A grantee-initiated signalAbort notifies the owner but does not mark
    // authoritative owner-aborted state on the host.
    let grantee_signal = signal_tag("sig-grantee-abort");
    interop
        .call_provider(RoutedCall {
            consumer: owner.id().into(),
            provider: grantee.id().into(),
            contract: contract(&[("echo", false)]),
            method: "echo".into(),
            payload: json!({ "signal": { "$aiosRef": grantee_signal } }),
            parent: None,
            deadline: None,
        })
        .await?;
    let mut forged_owner_abort = grantee_signal.clone();
    forged_owner_abort["aborted"] = json!(true);
    interop
        .call_provider(reference_call_for(
            grantee.id(),
            &owner,
            "signalAbort",
            json!({ "reference": forged_owner_abort }),
        ))
        .await?;
    let after_grantee_abort = interop
        .call_provider(RoutedCall {
            consumer: owner.id().into(),
            provider: grantee.id().into(),
            contract: contract(&[("echo", false)]),
            method: "echo".into(),
            payload: json!({ "signal": { "$aiosRef": signal_tag("sig-grantee-abort") } }),
            parent: None,
            deadline: None,
        })
        .await?;
    assert_eq!(
        after_grantee_abort["signal"]["$aiosRef"].get("aborted"),
        None,
        "non-owner signalAbort must not mark owner signal state"
    );

    // Release retires the first tag and restores the grant baseline.
    interop
        .call_provider(reference_call_for(
            owner.id(),
            &owner,
            "release",
            json!({ "references": [signal_tag("sig-before-grant")] }),
        ))
        .await?;
    interop
        .call_provider(reference_call_for(
            owner.id(),
            &owner,
            "release",
            json!({ "references": [grantee_signal] }),
        ))
        .await?;
    assert_eq!(interop.reference_stats().grants, baseline_grants);
    // Retired tags reject re-granting even when an old payload is re-sent.
    let reexport = interop
        .call_provider(RoutedCall {
            consumer: owner.id().into(),
            provider: grantee.id().into(),
            contract: contract(&[("echo", false)]),
            method: "echo".into(),
            payload: old_payload,
            parent: None,
            deadline: None,
        })
        .await
        .expect_err("retired tag cannot be granted again");
    assert_eq!(reexport.code(), "permission_denied");
    interop.shutdown().await
}

fn codec_spec() -> WorkerSpec {
    WorkerSpec {
        program: std::env::var_os("AIOS_NODE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("node")),
        args: vec![
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/codec-worker.mjs")
                .display()
                .to_string(),
        ],
        cwd: None,
        env: HashMap::new(),
        startup_timeout: Duration::from_secs(10),
        pipe_stdio: false,
    }
}

fn codec_contract(methods: &[&str]) -> Contract {
    Contract {
        service: "fixture.codec".into(),
        version: "1".into(),
        methods: methods
            .iter()
            .map(|name| Method {
                name: (*name).into(),
                sync: false,
            })
            .collect(),
    }
}

async fn call_codec(
    interop: &Interop,
    consumer: &str,
    provider: &str,
    method: &str,
    payload: Value,
) -> Result<Value> {
    interop
        .call_provider(RoutedCall {
            consumer: consumer.into(),
            provider: provider.into(),
            contract: codec_contract(&[method]),
            method: method.into(),
            payload,
            parent: None,
            deadline: None,
        })
        .await
}

#[tokio::test]
async fn real_codec_host_signal_abort_before_grant_decodes_aborted() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let owner = interop.spawn(codec_spec()).await?;
    let grantee = interop.spawn(codec_spec()).await?;
    interop.bind_remote(
        grantee.id(),
        owner.id(),
        codec_contract(&[
            "exportSignal",
            "abortSignal",
            "sendOldSignal",
            "release",
            "stats",
        ]),
    )?;
    interop.bind_remote(owner.id(), grantee.id(), codec_contract(&["observeSignal"]))?;
    let baseline_grants = interop.reference_stats().grants;

    // Initially aborted signal decodes synchronously aborted on first delivery.
    let initial_exported = call_codec(
        &interop,
        grantee.id(),
        owner.id(),
        "exportSignal",
        json!({ "slot": "initial", "aborted": true }),
    )
    .await?;
    let initial_token = initial_exported["token"].as_str().unwrap().to_owned();
    assert_eq!(interop.reference_stats().grants, baseline_grants);
    let initial_observed = call_codec(
        &interop,
        grantee.id(),
        owner.id(),
        "sendOldSignal",
        json!({ "slot": "initial" }),
    )
    .await?;
    assert_eq!(initial_observed["aborted"], true);
    assert_eq!(initial_observed["nestedAborted"], true);

    // Pre-encoded tag exported un-aborted, then explicitly aborted with zero grants.
    let exported = call_codec(
        &interop,
        grantee.id(),
        owner.id(),
        "exportSignal",
        json!({ "slot": "old" }),
    )
    .await?;
    let token = exported["token"].as_str().unwrap().to_owned();
    assert_eq!(interop.reference_stats().grants, baseline_grants + 1);

    let aborted = call_codec(
        &interop,
        grantee.id(),
        owner.id(),
        "abortSignal",
        json!({ "slot": "old" }),
    )
    .await?;
    assert_eq!(aborted["outcome"]["handled"], "ignored");
    assert_eq!(aborted["tagHadAborted"], false);
    assert_eq!(aborted["laterAborted"], true);
    assert_eq!(aborted["token"], json!(token));
    assert_eq!(aborted["laterToken"], json!(token));
    assert_eq!(
        interop.reference_stats().grants,
        baseline_grants + 1,
        "owner abort with zero grants for this signal must not grant anyone"
    );

    // A sends the exact pre-abort encoded payload through its real endpoint; the
    // host grants and upgrades it and B's real createValueCodec decodes it.
    let observed = call_codec(
        &interop,
        grantee.id(),
        owner.id(),
        "sendOldSignal",
        json!({ "slot": "old" }),
    )
    .await?;
    assert_eq!(observed["aborted"], true);
    assert_eq!(observed["nestedAborted"], true);
    assert_eq!(observed["token"], json!(token));

    let tag_for = |t: &str| {
        json!({
            "kind": "signal",
            "owner": owner.id(),
            "ownerEpoch": owner.epoch(),
            "token": t,
            "sync": false,
        })
    };
    call_codec(
        &interop,
        grantee.id(),
        owner.id(),
        "release",
        json!({ "references": [tag_for(&token), tag_for(&initial_token)] }),
    )
    .await?;
    assert_eq!(interop.reference_stats().grants, baseline_grants);
    let owner_stats = call_codec(&interop, grantee.id(), owner.id(), "stats", Value::Null).await?;
    assert_eq!(owner_stats["codec"]["localReferences"], 0);
    assert_eq!(owner_stats["codec"]["localSignals"], 0);
    interop.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn real_codec_host_promise_continuations_restore_grants_and_locals() -> Result<()> {
    let root = tempfile::tempdir()?;
    let interop = Interop::new(root.path())?;
    let owner = interop.spawn(codec_spec()).await?;
    let consumer = interop.spawn(codec_spec()).await?;
    interop.bind_remote(
        consumer.id(),
        owner.id(),
        codec_contract(&["getPromise", "stats"]),
    )?;
    interop.bind_remote(
        owner.id(),
        consumer.id(),
        codec_contract(&["consumePromise", "release"]),
    )?;
    let baseline_grants = interop.reference_stats().grants;
    assert_eq!(baseline_grants, 0);

    for _ in 0..4 {
        let result = call_codec(
            &interop,
            owner.id(),
            consumer.id(),
            "consumePromise",
            json!({ "reject": false }),
        )
        .await?;
        assert_eq!(result["awaited"], 21);
        assert_eq!(result["mapped"], 42);
        assert_eq!(result["finallyValue"], 21);
        assert_eq!(result["drain"]["pendingContinuationReleases"], 0);
        assert_eq!(result["drain"]["failedContinuationReleases"], 0);
        assert_eq!(result["statsAfterDrain"]["localReferences"], 0);
        assert_eq!(result["statsAfterDrain"]["failedContinuationReleases"], 0);

        // Only the original promise remains granted and owned on A.
        assert_eq!(interop.reference_stats().grants, baseline_grants + 1);
        let promise_tag = result["promiseTag"].clone();
        assert_eq!(promise_tag["owner"], json!(owner.id()));

        // Explicitly release the original promise via the real host route.
        call_codec(
            &interop,
            owner.id(),
            consumer.id(),
            "release",
            json!({ "references": [promise_tag] }),
        )
        .await?;
        assert_eq!(interop.reference_stats().grants, baseline_grants);
        let owner_stats =
            call_codec(&interop, consumer.id(), owner.id(), "stats", Value::Null).await?;
        assert_eq!(owner_stats["codec"]["localReferences"], 0);
    }

    // Rejected continuation and finally on a rejecting native promise also clean up.
    let rejected = call_codec(
        &interop,
        owner.id(),
        consumer.id(),
        "consumePromise",
        json!({ "reject": true }),
    )
    .await?;
    assert_eq!(rejected["caught"], "caught");
    assert_eq!(rejected["finallyReason"], "promise-boom");
    assert_eq!(rejected["statsAfterDrain"]["localReferences"], 0);
    assert_eq!(rejected["drain"]["failedContinuationReleases"], 0);
    assert_eq!(interop.reference_stats().grants, baseline_grants + 1);
    call_codec(
        &interop,
        owner.id(),
        consumer.id(),
        "release",
        json!({ "references": [rejected["promiseTag"].clone()] }),
    )
    .await?;
    assert_eq!(interop.reference_stats().grants, baseline_grants);
    interop.shutdown().await?;
    Ok(())
}
