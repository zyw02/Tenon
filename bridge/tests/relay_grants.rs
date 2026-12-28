#![cfg(all(feature = "references", unix))]
use bridge::{
    Connection, Limits, Node, NodeBuilder, Result,
    references::{Operation, Publisher, Reference, ReferencesService},
};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::UnixStream,
    sync::Notify,
    time::{sleep, timeout},
};

#[service(key = "relay-grant-test.echo", version = "1.0", wire)]
trait Echo {
    async fn echo(&self, payload: Value) -> Result<Value>;
}

struct EchoServiceImpl;
impl Echo for EchoServiceImpl {
    async fn echo(&self, payload: Value) -> Result<Value> {
        Ok(payload)
    }
}

#[service(key = "relay-grant-test.hold", version = "1.0", wire)]
trait Hold {
    async fn wait(&self) -> Result<()>;
}

#[derive(Default)]
struct HoldGate {
    entered: Notify,
    resume: Notify,
}
impl Hold for Arc<HoldGate> {
    async fn wait(&self) -> Result<()> {
        self.entered.notify_one();
        self.resume.notified().await;
        Ok(())
    }
}

async fn origin(
    peer: &str,
    capacity: usize,
    limits: Limits,
    gate: Arc<HoldGate>,
) -> Result<(Node, Publisher)> {
    let saved = Arc::new(Mutex::new(None::<Publisher>));
    let mut builder = NodeBuilder::new("origin", "source");
    builder.limits(limits);
    let scope = builder
        .peer(peer)
        .export::<EchoService>()?
        .export::<HoldService>()?
        .share_references(None, capacity)?;
    let owner = saved.clone();
    host::register(
        builder.kernel(),
        Manifest::new("owner")
            .provide::<ReferencesService>(0)
            .provide::<EchoService>(0)
            .provide::<HoldService>(0),
        move |ctx| {
            *owner.lock().unwrap() = Some(scope.provide(ctx)?);
            ctx.provide::<HoldService>(gate.clone())?;
            ctx.provide::<EchoService>(EchoServiceImpl)
        },
    )?;
    let origin = builder.start(Target::from_ids(&["owner"])).await?;
    let publisher = saved.lock().unwrap().clone().ok_or("missing publisher")?;
    Ok((origin, publisher))
}

async fn reader() -> Result<Node> {
    reader_as("reader").await
}

async fn reader_as(id: &str) -> Result<Node> {
    let mut builder = NodeBuilder::new(id, "consumer");
    builder
        .peer("relay")
        .import::<ReferencesService>("references")?
        .import::<EchoService>("echo")?;
    builder.start(Target::default()).await
}

async fn connect(left: &Node, right: &Node) -> Result<(Connection, Connection)> {
    let (a, b) = UnixStream::pair()?;
    let (left, right) = tokio::try_join!(
        left.attach_authenticated(right.id(), a),
        right.attach_authenticated(left.id(), b),
    )?;
    tokio::try_join!(left.ready(), right.ready())?;
    Ok((left, right))
}

// Pause the origin's writer after setup so a real reference receipt can
// be sent after the relay's downstream caller and lease have gone away.
#[derive(Default)]
struct WriteGate {
    state: Mutex<WriteState>,
    waiting: Notify,
}

#[derive(Default)]
enum WriteState {
    #[default]
    Open,
    Paused(Option<Waker>),
}

impl WriteGate {
    fn pause(&self) {
        *self.state.lock().unwrap() = WriteState::Paused(None);
    }

    fn resume(&self) {
        let previous = std::mem::take(&mut *self.state.lock().unwrap());
        if let WriteState::Paused(Some(writer)) = previous {
            writer.wake();
        }
    }
}

struct OriginSocket(UnixStream, Arc<WriteGate>);
impl AsyncRead for OriginSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}
impl AsyncWrite for OriginSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        {
            let mut state = self.1.state.lock().unwrap();
            if let WriteState::Paused(writer) = &mut *state {
                *writer = Some(cx.waker().clone());
                self.1.waiting.notify_one();
                return Poll::Pending;
            }
        }
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

struct Trial {
    origin: Node,
    relay: Node,
    reader: Node,
    publisher: Publisher,
    gate: Arc<WriteGate>,
    origin_link: Connection,
    relay_link: Connection,
}
impl Trial {
    async fn start(capacity: usize, relay_pending: usize) -> Result<Self> {
        Self::start_with_timeout(capacity, relay_pending, Limits::default().timeout).await
    }

    async fn start_with_timeout(
        capacity: usize,
        relay_pending: usize,
        timeout: Duration,
    ) -> Result<Self> {
        let (origin, publisher) = origin(
            "relay",
            capacity,
            Limits {
                pending: 16,
                timeout,
                ..Limits::default()
            },
            Arc::new(HoldGate::default()),
        )
        .await?;

        let mut builder = NodeBuilder::new("relay", "relay");
        builder.limits(Limits {
            pending: relay_pending,
            ..Limits::default()
        });
        builder.peer("origin").transit_references();
        builder.peer("reader").transit_references();
        builder.peer("sibling").transit_references();
        let relay = builder.start(Target::default()).await?;
        let reader = reader().await?;

        let gate = Arc::new(WriteGate::default());
        let (left, right) = UnixStream::pair()?;
        let (origin_link, relay_link) = tokio::try_join!(
            origin.attach_authenticated(relay.id(), OriginSocket(left, gate.clone())),
            relay.attach_authenticated(origin.id(), right),
        )?;
        tokio::try_join!(origin_link.ready(), relay_link.ready())?;
        Ok(Self {
            origin,
            relay,
            reader,
            publisher,
            origin_link,
            relay_link,
            gate,
        })
    }

    async fn connect_reader(&self) -> Result<(Connection, Connection)> {
        let (reader_link, relay_link) = connect(&self.reader, &self.relay).await?;
        let mut status = self.reader.watch("relay")?;
        timeout(
            Duration::from_secs(3),
            status.wait_for(|_| {
                self.reader
                    .kernel()
                    .service::<ReferencesService>(self.reader.scope())
                    .is_some()
                    && self
                        .reader
                        .kernel()
                        .service::<EchoService>(self.reader.scope())
                        .is_some()
            }),
        )
        .await??;
        Ok((reader_link, relay_link))
    }

    fn reference(&self, label: &'static str) -> Result<Reference> {
        self.publisher
            .function(move |_, value| Box::pin(async move { Ok(json!([label, value])) }))
    }

    async fn reader_idle(&self) -> Result<()> {
        timeout(Duration::from_secs(3), async {
            loop {
                let load = self
                    .relay
                    .link_load("reader")?
                    .ok_or("reader disconnected")?;
                if load.incoming == 0 {
                    return Ok(());
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await?
    }

    async fn close(self) -> Result<()> {
        tokio::try_join!(self.origin_link.close(), self.relay_link.wait())?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_retries_a_refused_release_across_two_relays() -> Result<()> {
    let hold = Arc::new(HoldGate::default());
    let (origin, publisher) = origin(
        "first",
        2,
        Limits {
            pending: 1,
            ..Limits::default()
        },
        hold.clone(),
    )
    .await?;
    let mut builder = NodeBuilder::new("first", "first");
    builder
        .peer("origin")
        .transit_references()
        .import::<HoldService>("hold")?;
    builder.peer("relay").transit_references();
    let first = builder.start(Target::default()).await?;
    let mut builder = NodeBuilder::new("relay", "relay");
    builder.peer("first").transit_references();
    builder.peer("reader").transit_references();
    let relay = builder.start(Target::default()).await?;
    let (origin_link, relay_link) = connect(&origin, &first).await?;
    let (first_link, second_link) = connect(&first, &relay).await?;
    let t = Trial {
        origin,
        relay,
        reader: reader().await?,
        publisher,
        origin_link,
        relay_link,
        gate: Arc::new(WriteGate::default()),
    };

    let (reader, relay) = t.connect_reader().await?;
    let parent = t.reference("parent")?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let child = ReferencesService::bind(&service)
        .retain(parent.clone())
        .await?;
    timeout(Duration::from_secs(3), async {
        while t.origin.link_load("first").unwrap().unwrap().incoming != 0 {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    let service = first
        .kernel()
        .service::<HoldService>(first.scope())
        .unwrap();
    let busy = tokio::spawn(async move { HoldService::bind(&service).wait().await });
    timeout(Duration::from_secs(3), hold.entered.notified()).await?;
    let before = first.link_load("origin")?.unwrap().sent;
    tokio::try_join!(reader.close(), relay.wait())?;
    // The origin's only inbound slot is occupied. The release has to be
    // attempted twice through the exact same upstream service lease.
    timeout(Duration::from_secs(3), async {
        while first.link_load("origin").unwrap().unwrap().sent < before + 2 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    hold.resume.notify_one();
    busy.await??;

    let (reader, relay) = t.connect_reader().await?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let refs = ReferencesService::bind(&service);
    let fresh = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(grant) = refs.retain(parent.clone()).await {
                break grant;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    assert_ne!(fresh, child);
    assert!(
        refs.invoke(child, Operation::Call(Value::Null))
            .await
            .is_err()
    );
    timeout(Duration::from_secs(3), async {
        while t.origin.link_load("first").unwrap().unwrap().incoming != 0 {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    assert_eq!(
        refs.invoke(parent, Operation::Call(Value::Null)).await?,
        json!(["parent", null])
    );
    tokio::try_join!(
        reader.close(),
        relay.wait(),
        first_link.close(),
        second_link.wait()
    )?;
    t.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reader_disconnect_reclaims_exact_grants_while_upstream_and_originals_survive() -> Result<()>
{
    let t = Trial::start(4, 8).await?;
    let (reader, relay) = t.connect_reader().await?;
    let epoch = t.relay.status("origin")?.epoch;
    let parent = t.reference("parent")?;
    let sibling = t.reference("sibling")?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let refs = ReferencesService::bind(&service);
    let echo = t
        .reader
        .kernel()
        .service::<EchoService>(t.reader.scope())
        .unwrap();
    let ordinary_json = serde_json::to_value(&sibling)?;
    assert_eq!(
        EchoService::bind(&echo).echo(ordinary_json.clone()).await?,
        ordinary_json
    );

    let retained = refs.retain(parent.clone()).await?;
    let claimed = refs.reserve(parent.clone()).await?;
    refs.claim(claimed.clone()).await?;
    assert!(refs.claim(claimed.clone()).await.is_ok());
    assert_eq!(
        refs.invoke(claimed.clone(), Operation::Call(json!(1)))
            .await?,
        json!(["parent", 1])
    );
    assert!(refs.retain(parent.clone()).await.is_err());
    refs.release(retained.clone()).await?;
    let reserved = refs.reserve(sibling.clone()).await?;
    assert!(
        refs.invoke(reserved.clone(), Operation::Call(json!(1)))
            .await
            .is_err()
    );

    tokio::try_join!(reader.close(), relay.wait())?;
    assert_eq!(t.relay.status("origin")?.epoch, epoch);
    let (reader, relay) = t.connect_reader().await?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let refs = ReferencesService::bind(&service);
    let fresh = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(grant) = refs.retain(parent.clone()).await {
                break grant;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    let second = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(grant) = refs.retain(sibling.clone()).await {
                break grant;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    assert_ne!(fresh, retained);
    assert_ne!(fresh, claimed);
    assert!(
        refs.invoke(claimed, Operation::Call(json!(2)))
            .await
            .is_err()
    );
    assert!(refs.claim(reserved).await.is_err());
    assert_eq!(
        refs.invoke(parent, Operation::Call(json!(3))).await?,
        json!(["parent", 3])
    );
    assert_eq!(
        refs.invoke(sibling, Operation::Call(json!(4))).await?,
        json!(["sibling", 4])
    );
    assert_eq!(
        refs.invoke(fresh, Operation::Call(json!(5))).await?,
        json!(["parent", 5])
    );
    assert_eq!(
        refs.invoke(second, Operation::Call(json!(6))).await?,
        json!(["sibling", 6])
    );
    assert!(t.origin.status("relay")?.connected);
    tokio::try_join!(reader.close(), relay.wait())?;
    t.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retain_receipt_after_reader_loss_is_reclaimed_from_the_original_wire() -> Result<()> {
    let t = Trial::start(2, 1).await?;
    let (reader, relay) = t.connect_reader().await?;
    let epoch = t.relay.status("origin")?.epoch;
    let parent = t.reference("parent")?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    assert_eq!(
        ReferencesService::bind(&service)
            .invoke(parent.clone(), Operation::Call(Value::Null))
            .await?,
        json!(["parent", null]),
    );
    t.reader_idle().await?;
    t.gate.pause();
    let source = parent.clone();
    let pending =
        tokio::spawn(async move { ReferencesService::bind(&service).retain(source).await });
    timeout(Duration::from_secs(3), t.gate.waiting.notified()).await?;
    assert!(t.reference("temporarily full").is_err());
    drop(reader);
    let _ = timeout(Duration::from_secs(3), relay.wait()).await?;
    assert!(pending.await?.is_err());
    assert_eq!(t.relay.link_load("origin")?.unwrap().outgoing, 0);
    t.gate.resume();

    let (reader, relay) = t.connect_reader().await?;
    assert_eq!(t.relay.status("origin")?.epoch, epoch);
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let refs = ReferencesService::bind(&service);
    let successor = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(grant) = refs.retain(parent.clone()).await {
                break grant;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    t.reader_idle().await?;
    assert_eq!(
        refs.invoke(parent, Operation::Call(Value::Null)).await?,
        json!(["parent", null])
    );
    t.reader_idle().await?;
    assert_eq!(
        refs.invoke(successor, Operation::Call(Value::Null)).await?,
        json!(["parent", null])
    );
    tokio::try_join!(reader.close(), relay.wait())?;
    t.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_keeps_the_only_ordinary_request_slot_available() -> Result<()> {
    let t = Trial::start(2, 1).await?;
    let (reader, relay) = t.connect_reader().await?;
    let parent = t.reference("parent")?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let child = ReferencesService::bind(&service)
        .retain(parent.clone())
        .await?;
    t.reader_idle().await?;
    t.gate.pause();
    tokio::try_join!(reader.close(), relay.wait())?;
    timeout(Duration::from_secs(3), t.gate.waiting.notified()).await?;
    assert_eq!(t.relay.link_load("origin")?.unwrap().outgoing, 1);

    let (reader, relay) = t.connect_reader().await?;
    let echo = t
        .reader
        .kernel()
        .service::<EchoService>(t.reader.scope())
        .unwrap();
    let ordinary = tokio::spawn(async move { EchoService::bind(&echo).echo(json!(42)).await });
    timeout(Duration::from_secs(3), async {
        while t.relay.link_load("origin").unwrap().unwrap().outgoing != 2 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    t.gate.resume();
    assert_eq!(ordinary.await??, json!(42));
    t.reader_idle().await?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let refs = ReferencesService::bind(&service);
    assert!(
        refs.invoke(child, Operation::Call(Value::Null))
            .await
            .is_err()
    );
    t.reader_idle().await?;
    assert_eq!(
        refs.invoke(parent, Operation::Call(Value::Null)).await?,
        json!(["parent", null])
    );
    tokio::try_join!(reader.close(), relay.wait())?;
    t.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pressure_reuses_an_expired_reservation_without_reconnecting() -> Result<()> {
    let ttl = Duration::from_millis(500);
    let t = Trial::start_with_timeout(2, 1, ttl).await?;
    let (reader, relay) = t.connect_reader().await?;
    let downstream = t.relay.status("reader")?.epoch;
    let upstream = t.relay.status("origin")?.epoch;
    let parent = t.reference("parent")?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let refs = ReferencesService::bind(&service);
    let expired = refs.reserve(parent.clone()).await?;
    t.reader_idle().await?;
    let before = t.relay.link_load("origin")?.unwrap().sent;
    sleep(ttl + Duration::from_millis(30)).await;
    assert_eq!(t.relay.link_load("origin")?.unwrap().sent, before);

    // Force the issuer to reuse the expired slot before the relay has
    // received any maintenance evidence for the original reservation.
    let probe = t.reference("issuer")?;
    t.publisher.revoke(&probe)?;
    let fresh = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(grant) = refs.retain(parent.clone()).await {
                break grant;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_ne!(fresh, expired);
    assert_eq!(t.relay.status("reader")?.epoch, downstream);
    assert_eq!(t.relay.status("origin")?.epoch, upstream);
    t.reader_idle().await?;
    assert!(refs.claim(expired).await.is_err());
    t.reader_idle().await?;
    assert_eq!(
        refs.invoke(fresh, Operation::Call(Value::Null)).await?,
        json!(["parent", null])
    );
    tokio::try_join!(reader.close(), relay.wait())?;
    t.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pressure_from_another_branch_preserves_a_claimed_grant() -> Result<()> {
    let ttl = Duration::from_millis(500);
    let t = Trial::start_with_timeout(2, 1, ttl).await?;
    let (reader, relay) = t.connect_reader().await?;
    let sibling = reader_as("sibling").await?;
    let (sibling_link, relay_sibling) = connect(&sibling, &t.relay).await?;
    let mut status = sibling.watch("relay")?;
    timeout(
        Duration::from_secs(3),
        status.wait_for(|_| {
            sibling
                .kernel()
                .service::<ReferencesService>(sibling.scope())
                .is_some()
        }),
    )
    .await??;
    let parent = t.reference("parent")?;
    let service = t
        .reader
        .kernel()
        .service::<ReferencesService>(t.reader.scope())
        .unwrap();
    let other = sibling
        .kernel()
        .service::<ReferencesService>(sibling.scope())
        .unwrap();
    let original = ReferencesService::bind(&service);
    let refs = ReferencesService::bind(&other);
    let pending = original.reserve(parent.clone()).await?;
    refs.claim(pending.clone()).await?;
    sleep(ttl + Duration::from_millis(30)).await;

    let before = t.relay.link_load("origin")?.unwrap().sent;
    assert!(refs.retain(parent.clone()).await.is_err());
    timeout(Duration::from_secs(3), async {
        loop {
            let load = t.relay.link_load("origin").unwrap().unwrap();
            if load.sent > before && load.outgoing == 0 {
                break;
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    assert_eq!(
        refs.invoke(pending.clone(), Operation::Call(Value::Null))
            .await?,
        json!(["parent", null])
    );

    timeout(Duration::from_secs(3), async {
        while t.relay.link_load("sibling").unwrap().unwrap().incoming != 0 {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    refs.release(pending.clone()).await?;
    let fresh = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(grant) = refs.retain(parent.clone()).await {
                break grant;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_ne!(fresh, pending);
    tokio::try_join!(
        sibling_link.close(),
        relay_sibling.wait(),
        reader.close(),
        relay.wait()
    )?;
    t.close().await
}
