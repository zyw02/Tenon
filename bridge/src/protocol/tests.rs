use super::*;
use plugin_sdk::{
    envelope::{Body, Envelope, Outcome, PROTOCOL_VERSION},
    host,
    prelude::*,
};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::io::{DuplexStream, duplex};
const MTU: usize = 4096;
#[service(key = "audit", version = "1.1", wire)]
trait Audit {
    async fn append(&self, line: String) -> Result<()>;
    async fn erase(&self) -> Result<()>;
}
struct Trace(Arc<AtomicUsize>);
impl Audit for Trace {
    async fn append(&self, _: String) -> Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn erase(&self) -> Result<()> {
        panic!("ungranted method reached implementation")
    }
}
fn limits() -> Limits {
    Limits {
        max_frame: MTU,
        timeout: Duration::from_secs(2),
        heartbeat: Duration::from_secs(5),
        idle: Duration::from_secs(12),
        ..Limits::default()
    }
}
async fn open(b: NodeBuilder) -> Result<(Node, Connection, DuplexStream)> {
    let node = b.start(Target::from_ids(&["trace"])).await?;
    let (one, mut two) = duplex(MTU);
    let hello = Frame::control(
        Tag::Hello,
        0,
        &Hello {
            sender: "B".into(),
            recipient: "A".into(),
            scope: "remote".into(),
            protocol: VERSION.into(),
            epoch: 42,
            max_frame: MTU as u32,
        },
    )?;
    hello.write(&mut two, MTU).await?;
    let link = node.attach_authenticated("B", one).await?;
    assert_eq!(Frame::read(&mut two, MTU).await?.tag, Tag::Hello);
    Ok((node, link, two))
}
async fn setup() -> Result<(Node, Connection, DuplexStream, Arc<AtomicUsize>)> {
    let counter = Arc::new(AtomicUsize::default());
    let copy = counter.clone();
    let mut b = NodeBuilder::new("A", "local");
    b.limits(limits());
    host::register(
        b.kernel(),
        Manifest::new("trace").provide::<AuditService>(1),
        move |c| c.provide::<AuditService>(Trace(copy.clone())),
    )?;
    b.peer("B")
        .export_methods::<AuditService>(None, &["append"])?;
    let (node, link, mut peer) = open(b).await?;
    let initial: Catalog = Frame::read(&mut peer, MTU).await?.parse()?;
    assert_eq!(initial.services[0].lease, 1);
    sync(&link, &mut peer, &Catalog::default()).await?;
    Ok((node, link, peer, counter))
}
async fn sync(link: &Connection, peer: &mut DuplexStream, catalog: &Catalog) -> Result<()> {
    Frame::control(Tag::Catalog, 1, catalog)?
        .write(peer, MTU)
        .await?;
    let selection = Frame::read(peer, MTU).await?;
    assert_eq!(selection.tag, Tag::Desired);
    Frame::control(
        Tag::Ack,
        selection.serial,
        &Ack {
            accepted: true,
            waiting: vec![],
        },
    )?
    .write(peer, MTU)
    .await?;
    link.ready().await?;
    Ok(())
}
fn request(seq: u64, lease: u64, method: &str, parent: Option<String>) -> Result<Frame> {
    let msg = Envelope {
        source: "B".into(),
        scope_id: "remote".into(),
        revision: 42,
        protocol_version: PROTOCOL_VERSION.into(),
        version: "1.0".into(),
        body: Body::Request {
            key: "audit".into(),
            method: method.into(),
            request_id: format!("r-{seq}"),
            parent_request_id: parent,
            name: None,
            deadline: None,
            payload: Value::String("ok".into()),
        },
    };
    Ok(Frame::new(Tag::Request, seq, lease, msg.encode()?))
}
async fn rejection(peer: &mut DuplexStream, frame: Frame, code: &str) -> Result<()> {
    frame.write(peer, MTU).await?;
    let response = Frame::read(peer, MTU).await?;
    assert_eq!(response.serial, frame.serial);
    assert_eq!(response.lease, frame.lease);
    let msg = Envelope::decode(&response.data)?;
    assert!(matches!(msg.body,Body::Response(Outcome::Error{error,..})
        if error.code==code && error.started==Some(false)));
    Ok(())
}

#[tokio::test]
async fn stale_grant_unguarded_method_and_invented_callback_never_dispatch() -> Result<()> {
    let (_node, link, mut peer, count) = setup().await?;
    rejection(&mut peer, request(1, 2, "append", None)?, "revoked").await?;
    rejection(&mut peer, request(2, 1, "erase", None)?, "unsupported").await?;
    rejection(
        &mut peer,
        request(3, 1, "append", Some("no-live-parent".into()))?,
        "unknown_parent",
    )
    .await?;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let valid = request(4, 1, "append", None)?;
    valid.write(&mut peer, MTU).await?;
    let response = Frame::read(&mut peer, MTU).await?;
    assert!(matches!(
        Envelope::decode(&response.data)?.body,
        Body::Response(Outcome::Ok { .. })
    ));
    valid.write(&mut peer, MTU).await?;
    assert!(
        link.wait()
            .await
            .unwrap_err()
            .to_string()
            .contains("replayed")
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn frame_limits_are_checked_before_malloc_and_peer_epoch_is_not_a_claim() -> Result<()> {
    let (_node, link, mut peer, count) = setup().await?;
    let mut call = request(1, 1, "append", None)?;
    let mut msg = Envelope::decode(&call.data)?;
    msg.revision = 41;
    call.data = msg.encode()?;
    call.write(&mut peer, MTU).await?;
    assert!(link.wait().await.unwrap_err().to_string().contains("epoch"));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    for len in [0, 16, 4097, u32::MAX] {
        let mut input = &len.to_be_bytes()[..];
        assert!(
            Frame::read(&mut input, MTU)
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("length")
        );
    }
    Ok(())
}

fn catalog(lease: u64) -> Catalog {
    let key = Key {
        service: "audit".into(),
        major: 1,
        name: None,
    };
    Catalog {
        services: vec![Offer {
            key,
            lease,
            minor: 1,
            methods: BTreeMap::from([("append".to_string(), 1)]),
            path: vec!["upstream".into(), "B".into()],
        }],
        ..Catalog::default()
    }
}
#[tokio::test]
async fn revoked_lease_cannot_be_reused_by_fresher_catalog() -> Result<()> {
    let mut b = NodeBuilder::new("A", "local");
    host::register(b.kernel(), Manifest::new("trace"), |_| Ok(()))?;
    b.peer("B")
        .import_methods::<AuditService>("foreign", None, &["append"])?;
    let (node, link, mut peer) = open(b).await?;
    assert_eq!(Frame::read(&mut peer, MTU).await?.tag, Tag::Catalog);
    sync(&link, &mut peer, &catalog(1)).await?;
    let old = node.kernel().service::<AuditService>("local").unwrap();
    Frame::control(Tag::Catalog, 2, &Catalog::default())?
        .write(&mut peer, MTU)
        .await?;
    Frame::control(Tag::Catalog, 1, &catalog(1))?
        .write(&mut peer, MTU)
        .await?;
    Frame::control(Tag::Desired, 1, &Desired::default())?
        .write(&mut peer, MTU)
        .await?;
    assert_eq!(Frame::read(&mut peer, MTU).await?.tag, Tag::Ack);
    assert!(node.kernel().service::<AuditService>("local").is_none());
    assert!(
        AuditService::bind(&old)
            .append("expired".into())
            .await
            .is_err()
    );
    Frame::control(Tag::Catalog, 3, &catalog(1))?
        .write(&mut peer, MTU)
        .await?;
    assert!(link.wait().await.unwrap_err().to_string().contains("lease"));
    Ok(())
}
#[test]
fn advertisements_cannot_loop_duplicate_or_take_the_inbox_lease() {
    for lease in [0, events::INBOX] {
        assert!(catalog(lease).validate("B", "A").is_err())
    }
    let mut data = catalog(1);
    let origin = data.services[0].clone();
    data.services.push(origin);
    assert!(data.validate("B", "A").is_err());
    for path in [vec!["A", "B"], vec!["z", "z", "B"], vec!["other"], vec![]] {
        let mut bad = catalog(2);
        bad.services[0].path = path.into_iter().map(str::to_owned).collect();
        assert!(bad.validate("B", "A").is_err());
    }
}
#[test]
fn link_limits_keep_full_timer_precision_and_independent_deadlines() {
    let floor = Duration::from_millis(1);
    let ns = Duration::from_nanos(1);
    let day = Duration::from_secs(86_400);
    let mut policy = Limits {
        heartbeat: floor,
        idle: floor + ns,
        timeout: day,
        handshake: floor,
        ..limits()
    };
    assert!(policy.validate().is_ok());
    for (beat, idle) in [
        (floor - ns, day),
        (floor, floor),
        (day, floor),
        (floor, day + ns),
    ] {
        policy.heartbeat = beat;
        policy.idle = idle;
        assert!(policy.validate().is_err(), "{beat:?}, {idle:?}");
    }
    policy.heartbeat = floor;
    policy.idle = day;
    policy.timeout = floor;
    policy.handshake = day;
    assert!(policy.validate().is_ok());
    for invalid in [Duration::ZERO, floor - ns, day + ns, Duration::MAX] {
        assert!(
            Limits {
                timeout: invalid,
                ..policy
            }
            .validate()
            .is_err()
        );
        assert!(
            Limits {
                handshake: invalid,
                ..policy
            }
            .validate()
            .is_err()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn incomplete_input_and_local_pings_cannot_extend_the_read_deadline() -> Result<()> {
    use tokio::{
        io::AsyncWriteExt,
        time::{Instant, advance, timeout},
    };

    let mut b = NodeBuilder::new("A", "local");
    b.limits(Limits {
        heartbeat: Duration::from_millis(50),
        idle: Duration::from_millis(230),
        timeout: Duration::from_secs(12),
        ..limits()
    });
    host::register(b.kernel(), Manifest::new("trace"), |_| Ok(()))?;
    b.peer("B");
    let (node, link, mut peer) = open(b).await?;
    Frame::read(&mut peer, MTU).await?;
    sync(&link, &mut peer, &Catalog::default()).await?;
    // Keep the link healthy well beyond one idle window.
    for index in 1..=6 {
        let sent = timeout(Duration::from_millis(75), Frame::read(&mut peer, MTU)).await??;
        assert_eq!((sent.tag, sent.serial), (Tag::Ping, index));
        Frame::new(Tag::Pong, index, 0, vec![])
            .write(&mut peer, MTU)
            .await?;
        tokio::task::yield_now().await;
    }
    let start = Instant::now();
    advance(Duration::from_millis(150)).await;
    assert!(node.status("B")?.ready);
    // A partial header cannot start the frame's idle timer over again.
    peer.write_all(&[0, 0]).await?;
    let end = timeout(Duration::from_millis(160), link.wait()).await?;
    assert!(end.is_err());
    assert!(start.elapsed() >= Duration::from_millis(230));
    assert!(!node.status("B")?.connected);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn silent_peer_times_out_and_never_claims_a_ready_link() -> Result<()> {
    let mut b = NodeBuilder::new("A", "local");
    b.limits(limits());
    host::register(b.kernel(), Manifest::new("trace"), |_| Ok(()))?;
    b.peer("B");
    let (node, link, _peer) = open(b).await?;
    assert!(
        link.wait()
            .await
            .unwrap_err()
            .to_string()
            .contains("synchronization")
    );
    assert!(!node.status("B")?.connected);
    assert!(node.link_load("B")?.is_none());
    Ok(())
}

#[tokio::test]
async fn false_identity_or_lease_never_fulfils_an_actual_pending_call() -> Result<()> {
    for mutate in ["lease", "serial", "epoch", "version"] {
        let mut builder = NodeBuilder::new("A", "local");
        builder.limits(limits());
        host::register(builder.kernel(), Manifest::new("trace"), |_| Ok(()))?;
        builder
            .peer("B")
            .import_methods::<AuditService>("foreign", None, &["append"])?;
        let (node, link, mut peer) = open(builder).await?;
        assert_eq!(Frame::read(&mut peer, MTU).await?.tag, Tag::Catalog);
        sync(&link, &mut peer, &catalog(1)).await?;
        let remote = node.kernel().service::<AuditService>("local").unwrap();
        let task =
            tokio::spawn(
                async move { AuditService::bind(&remote).append("entry".to_owned()).await },
            );
        let req = Frame::read(&mut peer, MTU).await?;
        let message = Envelope::decode(&req.data)?;
        let Body::Request { request_id, .. } = message.body else {
            panic!("expected request")
        };
        let msg = Envelope {
            protocol_version: PROTOCOL_VERSION.into(),
            source: "B".into(),
            scope_id: "remote".into(),
            revision: if mutate == "epoch" { 43 } else { 42 },
            version: if mutate == "version" {
                "1.0".into()
            } else {
                message.version
            },
            body: Body::Response(Outcome::Ok {
                request_id,
                payload: Value::Null,
            }),
        };
        let wrong = Frame::new(
            Tag::Response,
            req.serial + u64::from(mutate == "serial"),
            req.lease + u64::from(mutate == "lease"),
            msg.encode()?,
        );
        wrong.write(&mut peer, MTU).await?;
        let reason = tokio::time::timeout(Duration::from_secs(3), link.wait())
            .await?
            .unwrap_err()
            .to_string();
        assert!(
            reason.contains("epoch") || reason.contains("binding"),
            "{reason}"
        );
        assert!(task.await?.unwrap_err().is::<OutcomeUnknown>());
        assert!(node.kernel().service::<AuditService>("local").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn ordered_notifications_cannot_enter_via_the_rpc_inbox() -> Result<()> {
    let (_node, link, mut peer, count) = setup().await?;
    let mut frame = request(1, events::INBOX, "deliver", None)?;
    let mut msg = Envelope::decode(&frame.data)?;
    let Body::Request { payload, .. } = &mut msg.body else {
        unreachable!()
    };
    *payload = serde_json::json!({"sequence":9});
    frame.data = msg.encode()?;
    rejection(&mut peer, frame, "unexpected_notification").await?;
    let reply = Frame::new(Tag::Notify, 3, 0, vec![]);
    reply.write(&mut peer, MTU).await?;
    assert!(link.wait().await.unwrap_err().to_string().contains("order"));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_missing_deployment_ack_expires_and_releases_the_connection() -> Result<()> {
    let mut b = NodeBuilder::new("A", "local");
    b.limits(limits());
    host::register(b.kernel(), Manifest::new("trace"), |_| Ok(()))?;
    b.peer("B");
    let (node, link, mut peer) = open(b).await?;
    Frame::read(&mut peer, MTU).await?;
    let catalog = Catalog {
        plugins: vec!["printer".into()],
        ..Default::default()
    };
    sync(&link, &mut peer, &catalog).await?;
    let mut watch = node.watch("B")?;
    let owner = node.clone();
    let edit = tokio::spawn(async move { owner.deploy("B", "printer", Value::Null).await });
    assert_eq!(Frame::read(&mut peer, MTU).await?.tag, Tag::Desired);
    assert!(
        link.wait()
            .await
            .unwrap_err()
            .to_string()
            .contains("synchronization")
    );
    assert!(edit.await?.unwrap_err().is::<OutcomeUnknown>());
    watch.changed().await?;
    assert!(!watch.borrow_and_update().connected);
    assert!(node.remote_target("B")?.is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn close_requires_both_markers_and_does_not_execute_trailing_requests() -> Result<()> {
    let (node, link, mut peer, count) = setup().await?;
    let mut closing = tokio::spawn(link.close());
    let marker = Frame::read(&mut peer, MTU).await?;
    assert_eq!((marker.tag, marker.serial), (Tag::Finish, 1));
    assert!(
        tokio::time::timeout(node.limits().handshake / 2, &mut closing)
            .await
            .is_err(),
        "flushing the local marker cannot complete close before the peer replies"
    );
    // A peer might have sent a heartbeat or a new invocation before seeing
    // Finish. Neither should start work or cause a write after the marker.
    Frame::new(Tag::Ping, 8, 0, vec![])
        .write(&mut peer, MTU)
        .await?;
    request(1, 1, "append", None)?.write(&mut peer, MTU).await?;
    Frame::new(Tag::Finish, 1, 0, vec![])
        .write(&mut peer, MTU)
        .await?;
    tokio::time::timeout(Duration::from_secs(2), closing).await???;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(!node.status("B")?.connected);
    assert!(Frame::read(&mut peer, MTU).await.is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn close_does_not_wait_forever_for_a_stalled_peer() -> Result<()> {
    let (node, link, mut peer, _) = setup().await?;
    let closing = tokio::spawn(link.close());
    let frame = Frame::read(&mut peer, MTU).await?;
    assert_eq!(frame.tag, Tag::Finish);
    tokio::time::advance(node.limits().handshake + Duration::from_millis(1)).await;
    let reason = closing.await?.unwrap_err();
    assert!(reason.to_string().contains("close handshake"), "{reason:?}");
    assert!(!node.status("B")?.connected);
    Ok(())
}

#[tokio::test]
async fn relay_rejects_bad_method_without_disrupting_other_calls() -> Result<()> {
    let mut b = NodeBuilder::new("A", "local");
    b.limits(limits());
    host::register(b.kernel(), Manifest::new("trace"), |_| Ok(()))?;
    b.peer("B").transit();
    b.peer("C").transit();
    let (router, link, mut peer) = open(b).await?;
    let initial: Catalog = Frame::read(&mut peer, MTU).await?.parse()?;
    assert!(initial.services.is_empty());
    sync(&link, &mut peer, &Catalog::default()).await?;
    let mut origin = NodeBuilder::new("C", "test");
    origin.limits(limits());
    origin
        .peer("A")
        .export_methods::<AuditService>(None, &["append"])?;
    let count = Arc::new(AtomicUsize::default());
    let seen = count.clone();
    host::register(
        origin.kernel(),
        Manifest::new("provider").provide::<AuditService>(1),
        move |c| c.provide::<AuditService>(Trace(seen.clone())),
    )?;
    let endpoint = origin.start(Target::from_ids(&["provider"])).await?;
    let (x, y) = duplex(MTU);
    let (ac, ca) = tokio::try_join!(
        router.attach_authenticated("C", x),
        endpoint.attach_authenticated("A", y)
    )?;
    tokio::try_join!(ac.ready(), ca.ready())?;
    let reply = tokio::time::timeout(Duration::from_secs(2), Frame::read(&mut peer, MTU)).await??;
    assert_eq!(reply.tag, Tag::Catalog);
    let offers: Catalog = reply.parse()?;
    assert_eq!(offers.services[0].path, ["C", "A"]);
    let lease = offers.services[0].lease;
    rejection(&mut peer, request(1, lease, "erase", None)?, "unsupported").await?;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    request(2, lease, "append", None)?
        .write(&mut peer, MTU)
        .await?;
    let response = Frame::read(&mut peer, MTU).await?;
    assert!(matches!(
        Envelope::decode(&response.data)?.body,
        Body::Response(Outcome::Ok { .. })
    ));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    Frame::new(Tag::Finish, 1, 0, vec![])
        .write(&mut peer, MTU)
        .await?;
    assert_eq!(Frame::read(&mut peer, MTU).await?.tag, Tag::Finish);
    link.wait().await?;
    tokio::try_join!(ac.close(), ca.wait())?;
    Ok(())
}

#[tokio::test]
async fn a_hello_from_before_suspend_cannot_publish_after_resume() -> Result<()> {
    let mut b = NodeBuilder::new("A", "main");
    b.peer("B").takeover();
    let n = b.start(plugin_sdk::host::Target::default()).await?;
    let (one, mut two) = duplex(MTU);
    let old = n.clone();
    let pending = tokio::spawn(async move { old.attach_authenticated("B", one).await });
    let sent = Frame::read(&mut two, MTU).await?;
    assert_eq!(sent.tag, Tag::Hello);
    n.set_peer_enabled("B", false).await?;
    let disabled = n.status("B")?;
    assert!(disabled.suspended && !disabled.connected);
    assert!(n.attach_authenticated("B", duplex(128).0).await.is_err());
    n.set_peer_enabled("B", true).await?;
    let hello = Frame::control(
        Tag::Hello,
        0,
        &Hello {
            sender: "B".into(),
            recipient: "A".into(),
            scope: "remote".into(),
            protocol: VERSION.into(),
            epoch: 1,
            max_frame: MTU as u32,
        },
    )?;
    hello.write(&mut two, MTU).await?;
    assert!(
        pending
            .await?
            .is_err_and(|e| e.to_string().contains("changed during handshake"))
    );
    assert!(!n.status("B")?.connected);
    assert_eq!(n.status("B")?.epoch, 0);
    Ok(())
}
