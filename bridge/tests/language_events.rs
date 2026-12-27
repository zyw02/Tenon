#![cfg(all(unix, feature = "process"))]
//! The same authenticated event channel connects each language process.
use bridge::{NodeBuilder, Result};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    ffi::{OsStr, OsString},
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

#[event(topic="python/notice",version="1.0",dispatch="emit",payload=String)]
struct Notice;
#[event(topic="python/audit",version="1.0",dispatch="emit",payload=String)]
struct Audit;
#[event(topic="python/fan",version="1.0",dispatch="parallel",payload=String)]
struct Fan;
#[event(topic="python/decision",version="1.0",dispatch="serial",payload=String,result=Option<bool>)]
struct Decision;
#[event(topic="python/guard",version="1.0",dispatch="bail",payload=String,result=u32)]
struct Guard;
#[event(topic="python/policy",version="1.0",dispatch="waterfall",asynchronous=true,payload=String,result=String)]
struct Policy;

#[service(key = "python.check", version = "1.0", accessor = "check", wire)]
trait Check {
    async fn verify(&self) -> Result<Value>;
}
#[service(key = "python.events", version = "1.0")]
trait Entry {
    async fn run(&self, ctx: &Ctx<'_, Call>, color: String) -> Result<Value>;
    fn empty(&self, ctx: &Ctx<'_, Call>) -> Result<bool>;
}

struct Producer;
impl Entry for Producer {
    async fn run(&self, ctx: &Ctx<'_, Call>, color: String) -> Result<Value> {
        ctx.emit::<Audit>(&color)?;
        for n in 0..3 {
            ctx.emit::<Notice>(&format!("rust-{n}"))?;
        }
        ctx.parallel::<Fan>(&"rust".to_owned()).await?;
        assert_eq!(
            ctx.serial::<Decision>(&"rust-null".into()).await?,
            Some(None)
        );
        assert_eq!(
            ctx.serial::<Decision>(&"rust-false".into()).await?,
            Some(Some(false))
        );
        assert_eq!(ctx.serial::<Decision>(&"rust-pass".into()).await?, None);
        assert_eq!(ctx.bail::<Guard>(&"rust-stop".into())?, Some(0));
        assert!(self.empty(ctx)?);
        let mut calls = 0;
        for (payload, expected) in [
            ("rust-veto", "python-veto".to_owned()),
            ("rust-go", format!("{color}(terminal)")),
        ] {
            let value = ctx
                .waterfall_async::<Policy>(&payload.into(), || {
                    calls += 1;
                    Box::pin(async { Ok("terminal".into()) })
                })
                .await?;
            assert_eq!(value, expected);
        }
        assert_eq!(calls, 1);
        ctx.check().verify().await
    }
    fn empty(&self, ctx: &Ctx<'_, Call>) -> Result<bool> {
        Ok(ctx.bail::<Guard>(&"rust-pass".into())?.is_none())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_events_cross_process_in_both_directions() -> Result<()> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("verification/python_events.py");
    let args = [OsStr::new("-ISB"), script.as_os_str()];
    tokio::time::timeout(
        Duration::from_secs(25),
        run("/usr/bin/python3".as_ref(), &args),
    )
    .await?
}

async fn external_worker(variable: &str) -> Result<()> {
    let program: OsString = std::env::var_os(variable)
        .ok_or_else(|| format!("set {variable} to the absolute worker executable"))?;
    tokio::time::timeout(Duration::from_secs(25), run(&program, &[])).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run bridge/verification/go_events.sh with the Go toolchain installed"]
async fn go_events_cross_process_in_both_directions() -> Result<()> {
    external_worker("BRIDGE_GO_EVENTS_BIN").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "set BRIDGE_SWIFT_EVENTS_BIN to the absolute Swift event worker executable"]
async fn swift_events_cross_process_in_both_directions() -> Result<()> {
    external_worker("BRIDGE_SWIFT_EVENTS_BIN").await
}

async fn run(program: &OsStr, args: &[&OsStr]) -> Result<()> {
    let mut builder = NodeBuilder::new("rust", "app");
    let received = Arc::new(Mutex::new(Vec::new()));
    let captured = received.clone();
    host::register(
        builder.kernel(),
        Manifest::new("receiver")
            .observes::<Notice>()
            .observes::<Fan>()
            .observes::<Decision>()
            .observes::<Guard>()
            .observes::<Policy>(),
        move |ctx| {
            let copy = captured.clone();
            ctx.on::<Notice>(move |payload| {
                if payload.starts_with("python-") {
                    copy.lock().unwrap().push(payload.clone());
                }
                Ok(())
            })?;
            let copy = captured.clone();
            ctx.on::<Fan>(move |payload| {
                let copy = copy.clone();
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    if payload == "python" {
                        copy.lock().unwrap().push("python-fan".into());
                    }
                    Ok(())
                })
            })?;
            ctx.on::<Decision>(|payload| {
                Box::pin(async move {
                    Ok(match payload.as_str() {
                        "python-null" => Some(None),
                        "python-false" => Some(Some(false)),
                        _ => None,
                    })
                })
            })?;
            ctx.on::<Guard>(|payload| Ok((payload == "python-stop").then_some(0)))?;
            ctx.on::<Policy>(|step| {
                Box::pin(async move {
                    match step.payload.as_str() {
                        "python-veto" => Ok("rust-veto".into()),
                        "python-go" => {
                            let result = step.next().await?;
                            assert!(step.next().await.is_err());
                            Ok(format!("rust({result})"))
                        }
                        _ => step.next().await,
                    }
                })
            })?;
            Ok(())
        },
    )?;
    host::register(
        builder.kernel(),
        Manifest::new("producer")
            .inject::<CheckService>(0)
            .provide::<EntryService>(0)
            .emits::<Notice>()
            .emits::<Audit>()
            .emits::<Fan>()
            .emits::<Decision>()
            .emits::<Guard>()
            .emits::<Policy>(),
        |ctx| ctx.provide::<EntryService>(Producer),
    )?;
    builder
        .peer("python")
        .import::<CheckService>("edge.python")?
        .send_event::<Notice>()?
        .send_event::<Audit>()?
        .receive_event::<Notice>()?
        .send_parallel::<Fan>()?
        .receive_parallel::<Fan>()?
        .send_serial::<Decision>()?
        .receive_serial::<Decision>()?
        .send_bail::<Guard>()?
        .receive_bail::<Guard>()?
        .send_waterfall::<Policy>()?
        .receive_waterfall::<Policy>()?;
    let node = builder
        .start(Target::from_ids(&["receiver", "producer"]))
        .await?;
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .env("BRIDGE_ID", "python")
        .env("BRIDGE_PEER", "rust")
        .env("BRIDGE_SCOPE", "guest")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let link = node
        .attach_authenticated(
            "python",
            tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap()),
        )
        .await?;
    link.ready().await?;
    let get = || node.kernel().service::<EntryService>(node.scope());
    for color in ["blue", "green"] {
        node.deploy("python", "audit", json!(color)).await?;
        node.deploy("python", "fixture", json!(color)).await?;
        let handle = get().ok_or("python fixture unavailable")?;
        let entry = EntryService::bind(&handle);
        assert_eq!(
            entry.run(color.into()).await?,
            json!([["rust-0", "rust-1", "rust-2"], 1])
        );
        assert_eq!(
            std::mem::take(&mut *received.lock().unwrap()),
            ["python-0", "python-1", "python-2", "python-fan"]
        );
        node.unmount("python", "fixture").await?;
        node.unmount("python", "audit").await?;
        assert!(get().is_none());
        assert!(entry.run(color.into()).await.is_err());
    }
    link.close().await?;
    assert!(child.wait().await?.success());
    Ok(())
}
