#![cfg(feature = "references")]
use bridge::{
    Connection, Node, NodeBuilder, Result,
    references::{Operation, Publisher, Reference, ReferencesService},
};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

#[service(key = "test.handles", version = "1.0", wire)]
trait Handles {
    async fn object(&self) -> Result<Reference>;
    async fn deferred(&self) -> Result<Reference>;
    async fn callback(&self, label: String) -> Result<Reference>;
    async fn revoke(&self, handle: Reference) -> Result<()>;
}

struct Exports(Publisher);
impl Handles for Exports {
    async fn deferred(&self) -> Result<Reference> {
        self.0
            .future(Duration::from_secs(5), async { Ok(json!(42)) })
    }
    async fn object(&self) -> Result<Reference> {
        let counter = Arc::new(AtomicU64::default());
        self.0.object(move |_, op| {
            let counter = counter.clone();
            Box::pin(async move {
                let n = match op {
                    Operation::Get(name) if name == "n" => counter.load(Ordering::SeqCst),
                    Operation::Method(name, args) if name == "add" => {
                        // The Cordis helper sends a positional argument list.
                        let amount = match args.as_array().map(Vec::as_slice) {
                            Some([value]) => value.as_u64(),
                            _ => args.as_u64(),
                        }
                        .ok_or("expected a number")?;
                        counter.fetch_add(amount, Ordering::SeqCst) + amount
                    }
                    _ => return Err("no such method or property".into()),
                };
                Ok(json!(n))
            })
        })
    }
    async fn callback(&self, label: String) -> Result<Reference> {
        self.0.function(move |_, args| {
            let label = label.clone();
            Box::pin(async move { Ok(json!([label, args])) })
        })
    }
    async fn revoke(&self, handle: Reference) -> Result<()> {
        self.0.revoke(&handle)
    }
}

type Last = Arc<Mutex<Option<Publisher>>>;

async fn origin(peer: &str, last: Last) -> Result<Node> {
    build_origin(peer, last, false).await
}

#[service(key = "test.check", version = "1.0", wire)]
trait Check {
    async fn verify(&self) -> Result<bool>;
}

async fn build_origin(peer: &str, last: Last, check: bool) -> Result<Node> {
    let mut b = NodeBuilder::new("origin", "source");
    if check {
        b.peer(peer).import::<CheckService>("check")?;
    }
    let scope = b
        .peer(peer)
        .export::<HandlesService>()?
        .share_references(None, 3)?;
    host::register(
        b.kernel(),
        Manifest::new("owner")
            .provide::<HandlesService>(0)
            .provide::<ReferencesService>(0),
        move |ctx| {
            let publisher = scope.provide(ctx)?;
            *last.lock().unwrap() = Some(publisher.clone());
            ctx.provide::<HandlesService>(Exports(publisher))
        },
    )?;
    b.start(Target::from_ids(&["owner"])).await
}

async fn reader(peer: &str) -> Result<Node> {
    let mut b = NodeBuilder::new("reader", "consumer");
    b.peer(peer)
        .import::<HandlesService>("handles")?
        .import::<ReferencesService>("operations")?;
    b.start(Target::default()).await
}

async fn connect(a: &Node, b: &Node) -> Result<(Connection, Connection)> {
    #[cfg(unix)]
    let (x, y) = tokio::net::UnixStream::pair()?;
    #[cfg(not(unix))]
    let (x, y) = tokio::io::duplex(113);
    let (out, back) = tokio::try_join!(
        a.attach_authenticated(b.id(), x),
        b.attach_authenticated(a.id(), y)
    )?;
    tokio::try_join!(out.ready(), back.ready())?;
    Ok((out, back))
}

async fn present(node: &Node, peer: &str, available: bool) -> Result<()> {
    let mut status = node.watch(peer)?;
    tokio::time::timeout(
        Duration::from_secs(5),
        status.wait_for(|_| {
            node.kernel()
                .service::<HandlesService>(node.scope())
                .is_some()
                == available
                && node
                    .kernel()
                    .service::<ReferencesService>(node.scope())
                    .is_some()
                    == available
        }),
    )
    .await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_settlement_is_shared_and_limited_to_its_grants() -> Result<()> {
    let owner = Last::default();
    let b = origin("reader", owner.clone()).await?;
    let a = reader("origin").await?;
    let (ab, ba) = connect(&a, &b).await?;
    present(&a, "origin", true).await?;
    let publisher = owner.lock().unwrap().clone().unwrap();
    let (resolve, pending) = tokio::sync::oneshot::channel::<Value>();
    let handle = publisher.future(Duration::from_secs(5), async { Ok(pending.await?) })?;
    let proxy = a.kernel().service::<ReferencesService>(a.scope()).unwrap();
    let refs = ReferencesService::bind(&proxy);
    let copy = refs.retain(handle.clone()).await?;
    assert!(copy.same_object(&handle));

    let wait = |handle| {
        let caller = a.clone();
        tokio::spawn(async move {
            let p = caller
                .kernel()
                .service::<ReferencesService>(caller.scope())
                .ok_or("missing operations service")?;
            ReferencesService::bind(&p)
                .invoke(handle, Operation::Await)
                .await
        })
    };
    let first = wait(handle.clone());
    let still_waiting = wait(copy.clone());
    tokio::time::timeout(Duration::from_secs(2), async {
        while b.link_load("reader").unwrap().unwrap().incoming < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    refs.release(handle.clone()).await?;
    assert!(refs.invoke(handle, Operation::Await).await.is_err());
    assert_eq!(resolve.send(json!([false, 0, null])), Ok(()));
    assert_eq!(still_waiting.await??, json!([false, 0, null]));
    assert_eq!(
        refs.invoke(copy.clone(), Operation::Await).await?,
        json!([false, 0, null])
    );
    refs.release(copy).await?;

    let (unsettled, stopped) = tokio::sync::oneshot::channel::<()>();
    let timed_out = publisher.future(Duration::from_millis(40), async move {
        let _unsettled = unsettled;
        std::future::pending().await
    })?;
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            refs.invoke(timed_out.clone(), Operation::Await)
        )
        .await?
        .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), stopped)
            .await?
            .is_err()
    );
    refs.release(timed_out).await?;
    let oversized = publisher.future(Duration::from_secs(2), async {
        Ok(json!("x".repeat(1 << 20)))
    })?;
    assert!(
        refs.invoke(oversized.clone(), Operation::Await)
            .await
            .is_err()
    );
    refs.release(oversized).await?;

    let (producer, stopped) = tokio::sync::oneshot::channel::<()>();
    let revoked = publisher.future(Duration::from_secs(5), async move {
        let _producer = producer;
        std::future::pending().await
    })?;
    let waiter = wait(revoked.clone());
    publisher.revoke(&revoked)?;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), stopped)
            .await?
            .is_err()
    );
    assert!(waiter.await?.is_err());
    let (producer, stopped) = tokio::sync::oneshot::channel::<()>();
    publisher.future(Duration::from_secs(5), async move {
        let _producer = producer;
        std::future::pending().await
    })?;
    b.set_target(Target::default()).await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), stopped)
            .await?
            .is_err()
    );
    assert!(
        publisher
            .future(Duration::from_secs(5), std::future::pending())
            .is_err()
    );
    tokio::try_join!(ab.close(), ba.wait())?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_callback_object_identity_independent_release_and_capacity() -> Result<()> {
    let b = origin("reader", Last::default()).await?;
    let a = reader("origin").await?;
    let (ab, ba) = connect(&a, &b).await?;
    present(&a, "origin", true).await?;
    let h = a.kernel().service::<HandlesService>(a.scope()).unwrap();
    let handles = HandlesService::bind(&h);
    let s = a.kernel().service::<ReferencesService>(a.scope()).unwrap();
    let refs = ReferencesService::bind(&s);
    let obj = handles.object().await?;
    let copy = refs.retain(obj.clone()).await?;
    assert_ne!(obj, copy);
    assert!(obj.same_object(&copy));
    let cb = handles.callback("ok".into()).await?;
    assert!(!cb.same_object(&obj));
    assert!(handles.object().await.is_err());
    assert!(refs.retain(cb.clone()).await.is_err());
    assert_eq!(
        refs.invoke(obj.clone(), Operation::Method("add".into(), json!(2)))
            .await?,
        json!(2)
    );
    assert_eq!(
        refs.invoke(copy.clone(), Operation::Get("n".into()))
            .await?,
        json!(2)
    );
    assert!(
        refs.invoke(copy.clone(), Operation::Get("other".into()))
            .await
            .is_err()
    );
    assert!(
        refs.invoke(cb.clone(), Operation::Get("n".into()))
            .await
            .is_err()
    );
    assert!(
        refs.invoke(obj.clone(), Operation::Call(Value::Null))
            .await
            .is_err()
    );
    refs.release(obj.clone()).await?;
    assert!(refs.release(obj.clone()).await.is_err());
    assert!(
        refs.invoke(obj.clone(), Operation::Get("n".into()))
            .await
            .is_err()
    );
    assert_eq!(
        refs.invoke(copy.clone(), Operation::Get("n".into()))
            .await?,
        json!(2)
    );
    // A retained grant alone cannot prevent the owner from withdrawing the object.
    handles.revoke(obj).await?;
    assert!(refs.invoke(copy, Operation::Get("n".into())).await.is_err());
    for argument in [json!(false), json!(0), Value::Null] {
        assert_eq!(
            refs.invoke(cb.clone(), Operation::Call(argument.clone()))
                .await?,
            json!(["ok", argument])
        );
    }
    tokio::try_join!(ab.close(), ba.wait())?;
    let (ab, ba) = connect(&a, &b).await?;
    present(&a, "origin", true).await?;
    let new = a.kernel().service::<ReferencesService>(a.scope()).unwrap();
    assert!(
        ReferencesService::bind(&new)
            .invoke(cb, Operation::Call(Value::Null))
            .await
            .is_err()
    );
    assert!(handles.object().await.is_err());
    let h = a.kernel().service::<HandlesService>(a.scope()).unwrap();
    let _fresh = HandlesService::bind(&h).object().await?;
    tokio::try_join!(ab.close(), ba.wait())?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forward_over_a_relay_then_withdraw_only_the_owner_plugin() -> Result<()> {
    let saved = Last::default();
    let b = origin("middle", saved.clone()).await?;
    let a = reader("middle").await?;
    let mut middle = NodeBuilder::new("middle", "relay");
    middle.peer("reader").transit_references();
    middle.peer("origin").transit_references();
    let mid = middle.start(Target::default()).await?;
    let (bm, mb) = connect(&b, &mid).await?;
    let (am, ma) = connect(&a, &mid).await?;
    present(&a, "middle", true).await?;
    let h = a.kernel().service::<HandlesService>(a.scope()).unwrap();
    let handle = HandlesService::bind(&h).callback("returned".into()).await?;
    let r = a.kernel().service::<ReferencesService>(a.scope()).unwrap();
    assert_eq!(
        ReferencesService::bind(&r)
            .invoke(handle.clone(), Operation::Call(json!(4)))
            .await?,
        json!(["returned", 4])
    );
    let old = saved.lock().unwrap().clone().unwrap();
    b.set_target(Target::default()).await?;
    present(&a, "middle", false).await?;
    assert!(
        old.function(|_, _| Box::pin(async { Ok(Value::Null) }))
            .is_err()
    );
    b.set_target(Target::from_ids(&["owner"])).await?;
    present(&a, "middle", true).await?;
    let r = a.kernel().service::<ReferencesService>(a.scope()).unwrap();
    assert!(
        ReferencesService::bind(&r)
            .invoke(handle, Operation::Call(json!(5)))
            .await
            .is_err()
    );
    let h = a.kernel().service::<HandlesService>(a.scope()).unwrap();
    assert!(HandlesService::bind(&h).object().await.is_ok());
    tokio::try_join!(bm.close(), mb.wait(), am.close(), ma.wait())?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_transit_does_not_enable_reference_operations() -> Result<()> {
    for opted_in in [None, Some("origin"), Some("reader")] {
        let b = origin("middle", Last::default()).await?;
        let a = reader("middle").await?;
        let mut middle = NodeBuilder::new("middle", "relay");
        for peer in ["reader", "origin"] {
            let link = middle.peer(peer);
            if opted_in == Some(peer) {
                link.transit_references();
            } else {
                link.transit();
            }
        }
        let mid = middle.start(Target::default()).await?;
        let (bm, mb) = connect(&b, &mid).await?;
        let (am, ma) = connect(&a, &mid).await?;
        let mut status = a.watch("middle")?;
        tokio::time::timeout(
            Duration::from_secs(5),
            status.wait_for(|s| s.ready && s.services.iter().any(|s| s.key == "test.handles")),
        )
        .await??;
        let h = a
            .kernel()
            .service::<HandlesService>(a.scope())
            .ok_or("ordinary relay")?;
        let _ = HandlesService::bind(&h).object().await?;
        assert!(a.kernel().service::<ReferencesService>(a.scope()).is_none());
        assert!(
            !a.status("middle")?
                .services
                .iter()
                .any(|s| s.key == "bridge.references")
        );
        tokio::try_join!(bm.close(), mb.wait(), am.close(), ma.wait())?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_grant_requires_receipt_and_cannot_survive_source_withdrawal() -> Result<()> {
    let b = origin("reader", Last::default()).await?;
    let a = reader("origin").await?;
    let (_ab, _ba) = connect(&a, &b).await?;
    present(&a, "origin", true).await?;
    let handles = a.kernel().service::<HandlesService>(a.scope()).unwrap();
    let operations = a.kernel().service::<ReferencesService>(a.scope()).unwrap();
    let refs = ReferencesService::bind(&operations);
    let obj = HandlesService::bind(&handles).object().await?;
    let child = refs.reserve(obj.clone()).await?;
    let cancelled = refs.reserve(obj.clone()).await?;
    assert!(
        refs.invoke(child.clone(), Operation::Method("add".into(), json!(1)))
            .await
            .is_err()
    );
    assert!(refs.retain(child.clone()).await.is_err());
    refs.release(cancelled.clone()).await?;
    assert!(refs.claim(cancelled).await.is_err());
    refs.claim(child.clone()).await?;
    refs.claim(child.clone()).await?;
    let pending = refs.reserve(obj.clone()).await?;
    refs.release(obj).await?;
    assert!(refs.claim(pending).await.is_err());
    assert_eq!(
        refs.invoke(child.clone(), Operation::Method("add".into(), json!(1)))
            .await?,
        json!(1)
    );
    refs.release(child.clone()).await?;
    assert!(refs.claim(child).await.is_err());
    Ok(())
}

#[cfg(feature = "process")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node.js and the locked Cordis dependencies"]
async fn native_cordis_references_share_results_and_release_independent_grants() -> Result<()> {
    let node = origin("reader", Last::default()).await?;
    // Two passes through a three-slot publisher catch any leaked grants.
    worker::twice(&node, "reader", "verification/approved-references.mjs").await
}

#[cfg(feature = "process")]
#[path = "support/worker.rs"]
mod worker;

#[cfg(feature = "process")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node.js and the locked Cordis dependencies"]
async fn native_cordis_publisher_cannot_reuse_a_grant_after_unmount() -> Result<()> {
    check_publisher(worker::cordis("verification/reference-publisher.mjs")?).await
}

#[cfg(feature = "process")]
async fn check_publisher(command: tokio::process::Command) -> Result<()> {
    let node = reader("origin").await?;
    let mut previous = None;
    worker::exercise(&node, "origin", command, async |live| {
        present(&node, "origin", live).await?;
        if !live {
            return Ok(());
        }
        let api = node
            .kernel()
            .service::<HandlesService>(node.scope())
            .unwrap();
        let service = node
            .kernel()
            .service::<ReferencesService>(node.scope())
            .unwrap();
        let handles = HandlesService::bind(&api);
        let refs = ReferencesService::bind(&service);
        if let Some(old) = previous.take() {
            assert!(refs.invoke(old, Operation::Get("n".into())).await.is_err());
        }
        let callback = handles.callback("blue".into()).await?;
        assert!(
            refs.invoke(callback.clone(), Operation::Get("n".into()))
                .await
                .is_err()
        );
        let cancelled = refs.reserve(callback.clone()).await?;
        refs.release(cancelled.clone()).await?;
        assert!(refs.claim(cancelled).await.is_err());
        // Every fixture has four slots. A reservation consumes one slot
        // but cannot be invoked. Releasing its parent must free it.
        let independent = refs.reserve(callback.clone()).await?;
        let abandoned = refs.reserve(callback.clone()).await?;
        let spare = refs.retain(callback.clone()).await?;
        assert!(refs.reserve(callback.clone()).await.is_err());
        refs.release(spare).await?;
        assert!(
            refs.invoke(independent.clone(), Operation::Call(json!([])))
                .await
                .is_err()
        );
        refs.claim(independent.clone()).await?;
        refs.claim(independent.clone()).await?;
        refs.release(callback.clone()).await?;
        assert!(refs.claim(abandoned).await.is_err());
        assert!(
            refs.invoke(callback, Operation::Call(json!([])))
                .await
                .is_err()
        );
        assert_eq!(
            refs.invoke(independent.clone(), Operation::Call(json!([4, "a"])))
                .await?,
            json!(["blue", [4, "a"]])
        );
        for arg in [Value::Null, json!(false), json!(0)] {
            assert_eq!(
                refs.invoke(independent.clone(), Operation::Call(arg.clone()))
                    .await?,
                json!(["blue", arg])
            );
        }
        refs.release(independent).await?;

        let counter = handles.object().await?;
        let secondary = refs.retain(counter.clone()).await?;
        assert_eq!(
            refs.invoke(counter.clone(), Operation::Method("add".into(), json!([7])))
                .await?,
            json!(7)
        );
        assert_eq!(
            refs.invoke(secondary.clone(), Operation::Get("n".into()))
                .await?,
            json!(7)
        );
        assert!(
            refs.invoke(secondary.clone(), Operation::Get("denied".into()))
                .await
                .is_err()
        );
        let unused = refs.reserve(counter.clone()).await?;
        handles.revoke(counter).await?;
        assert!(refs.claim(unused).await.is_err());
        assert!(
            refs.invoke(secondary, Operation::Get("n".into()))
                .await
                .is_err()
        );

        let pending = handles.deferred().await?;
        let other = refs.retain(pending.clone()).await?;
        let (a, b) = tokio::try_join!(
            refs.invoke(pending.clone(), Operation::Await),
            refs.invoke(other.clone(), Operation::Await)
        )?;
        assert_eq!((a, b), (json!(42), json!(42)));
        refs.release(pending).await?;
        assert_eq!(
            refs.invoke(other.clone(), Operation::Await).await?,
            json!(42)
        );
        refs.release(other).await?;
        // Do not release this one: the activation itself must stop it.
        previous = Some(handles.object().await?);
        Ok(())
    })
    .await
}

#[cfg(all(unix, feature = "process"))]
mod languages {
    use super::*;
    use tokio::process::Command;

    async fn check_reader(command: Command) -> Result<()> {
        let node = build_origin("reader", Last::default(), true).await?;
        worker::exercise(&node, "reader", command, async |live| {
            let service = node.kernel().service::<CheckService>(node.scope());
            assert_eq!(service.is_some(), live);
            if let Some(check) = service {
                assert!(CheckService::bind(&check).verify().await?);
            }
            Ok(())
        })
        .await
    }

    async fn both_directions(make: impl Fn() -> Command) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut reader = make();
            reader.arg("reader");
            check_reader(reader).await?;
            let mut publisher = make();
            publisher.arg("origin");
            check_publisher(publisher).await
        })
        .await?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn python_references() -> Result<()> {
        both_directions(|| {
            let mut command = Command::new("/usr/bin/python3");
            command.args(["-ISB", "verification/python_references.py"]);
            command
        })
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "run sh bridge/verification/references.sh go"]
    async fn go_references() -> Result<()> {
        let bin = std::env::var_os("BRIDGE_GO_REFERENCES_BIN").ok_or("missing Go worker")?;
        both_directions(|| Command::new(&bin)).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "run sh bridge/verification/references.sh swift"]
    async fn swift_references() -> Result<()> {
        let bin = std::env::var_os("BRIDGE_SWIFT_REFERENCES_BIN").ok_or("missing Swift worker")?;
        both_directions(|| Command::new(&bin)).await
    }
}

#[cfg(all(unix, feature = "process", feature = "websocket"))]
#[path = "support/reference_network.rs"]
mod network;
