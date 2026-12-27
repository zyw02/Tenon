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
        let saved = Arc::new(Mutex::new(None::<Publisher>));
        let mut builder = NodeBuilder::new("origin", "source");
        let scope = builder
            .peer("relay")
            .export::<EchoService>()?
            .share_references(None, capacity)?;
        let owner = saved.clone();
        host::register(
            builder.kernel(),
            Manifest::new("owner")
                .provide::<ReferencesService>(0)
                .provide::<EchoService>(0),
            move |ctx| {
                *owner.lock().unwrap() = Some(scope.provide(ctx)?);
                ctx.provide::<EchoService>(EchoServiceImpl)
            },
        )?;
        let origin = builder.start(Target::from_ids(&["owner"])).await?;
        let publisher = saved.lock().unwrap().clone().ok_or("missing publisher")?;

        let mut builder = NodeBuilder::new("relay", "relay");
        builder.limits(Limits {
            pending: relay_pending,
            ..Limits::default()
        });
        builder.peer("origin").transit_references();
        builder.peer("reader").transit_references();
        let relay = builder.start(Target::default()).await?;
        let mut builder = NodeBuilder::new("reader", "consumer");
        builder
            .peer("relay")
            .import::<ReferencesService>("references")?
            .import::<EchoService>("echo")?;
        let reader = builder.start(Target::default()).await?;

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
        let (left, right) = UnixStream::pair()?;
        let (reader_link, relay_link) = tokio::try_join!(
            self.reader.attach_authenticated(self.relay.id(), left),
            self.relay.attach_authenticated(self.reader.id(), right),
        )?;
        tokio::try_join!(reader_link.ready(), relay_link.ready())?;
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

    async fn close(self) -> Result<()> {
        tokio::try_join!(self.origin_link.close(), self.relay_link.wait())?;
        Ok(())
    }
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
    assert!(
        refs.invoke(parent, Operation::Call(Value::Null))
            .await
            .is_ok()
    );
    assert!(
        refs.invoke(successor, Operation::Call(Value::Null))
            .await
            .is_ok()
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
    assert_eq!(
        refs.invoke(parent, Operation::Call(Value::Null)).await?,
        json!(["parent", null])
    );
    tokio::try_join!(reader.close(), relay.wait())?;
    t.close().await
}
