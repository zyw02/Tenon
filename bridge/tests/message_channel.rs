//! A pre-authorized in-memory transport with room for only one packet.
//! Exercise the public carrier API without starting a socket or a pump task.
use bridge::{
    NodeBuilder, Result,
    messages::{Bytes, MAX_MESSAGE, MessageChannel, MessageStream},
};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_util::sync::PollSender;

struct Pipe {
    tx: PollSender<Bytes>,
    rx: mpsc::Receiver<Bytes>,
    closes: Arc<AtomicUsize>,
}

impl MessageChannel for Pipe {
    fn poll_receive(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Bytes>>> {
        self.rx.poll_recv(cx).map(Ok)
    }

    fn poll_send(&mut self, cx: &mut Context<'_>, packet: &[u8]) -> Poll<io::Result<()>> {
        assert!((1..=MAX_MESSAGE).contains(&packet.len()));
        ready!(self.tx.poll_reserve(cx)).map_err(|_| io::ErrorKind::BrokenPipe)?;
        self.tx
            .send_item(Bytes::copy_from_slice(packet))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Poll::Ready(Ok(()))
    }

    fn poll_flush(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.closes.fetch_add(1, SeqCst);
        self.tx.close();
        Poll::Ready(Ok(()))
    }
}

fn pair() -> (Pipe, Pipe) {
    let (a, b) = mpsc::channel(1);
    let (x, y) = mpsc::channel(1);
    let pipe = |tx, rx| Pipe {
        tx: PollSender::new(tx),
        rx,
        closes: Arc::default(),
    };
    (pipe(a, y), pipe(x, b))
}

#[tokio::test]
async fn packet_boundaries_preserve_backpressure_and_close_once() -> Result<()> {
    let (left, right) = pair();
    let closes = left.closes.clone();
    let (mut a, mut b) = (MessageStream::new(left), MessageStream::new(right));
    let payload = vec![13u8; MAX_MESSAGE * 2 + 1];
    assert_eq!(a.write(&payload).await?, MAX_MESSAGE);
    let mut write = Box::pin(a.write_all(&payload[MAX_MESSAGE..]));
    assert!(futures_util::poll!(write.as_mut()).is_pending());
    let mut prefix = [0; 3];
    b.read_exact(&mut prefix).await?;
    assert_eq!(prefix, [13; 3]);
    let mut suffix = vec![0; payload.len() - prefix.len()];
    tokio::try_join!(write, b.read_exact(&mut suffix))?;
    assert_eq!(suffix, payload[prefix.len()..]);
    a.shutdown().await?;
    a.shutdown().await?;
    assert_eq!(closes.load(SeqCst), 1);
    assert!(a.write_all(b"x").await.is_err());
    assert_eq!(b.read(&mut prefix).await?, 0);
    Ok(())
}

#[tokio::test]
async fn invalid_packet_lengths_do_not_become_clean_eof() -> Result<()> {
    for n in [0, MAX_MESSAGE + 1] {
        let (a, b) = pair();
        a.tx.get_ref().unwrap().try_send(Bytes::from(vec![0; n]))?;
        let error = MessageStream::new(b).read_u8().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
    Ok(())
}

#[service(key = "text", version = "1.0", wire)]
trait Text {
    async fn echo(&self, text: String) -> Result<String>;
}
struct Label;
impl Text for Label {
    async fn echo(&self, text: String) -> Result<String> {
        Ok(format!("east:{text}"))
    }
}

#[tokio::test]
async fn supervised_channel_discards_late_opens_and_revokes_old_handles() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let mut west = NodeBuilder::new("west", "app");
        west.peer("east").import::<TextService>("over-east")?;
        let west = west.start(Target::default()).await?;
        let mut east = NodeBuilder::new("east", "app");
        host::register(
            east.kernel(),
            Manifest::new("label").provide::<TextService>(0),
            |ctx| ctx.provide::<TextService>(Label),
        )?;
        east.peer("west").export::<TextService>()?;
        let east = east.start(Target::from_ids(&["label"])).await?;
        let (tx, mut rx) = mpsc::channel::<oneshot::Sender<Pipe>>(1);
        let dialer = west.dial_authenticated("east", move || {
            let tx = tx.clone();
            async move {
                let (reply, attempt) = oneshot::channel();
                tx.send(reply).await.map_err(|_| "stopped")?;
                Ok(MessageStream::new(attempt.await?))
            }
        })?;
        let mut cancelled = rx.recv().await.unwrap();
        west.set_peer_enabled("east", false).await?;
        cancelled.closed().await;
        let (late, _) = pair();
        assert!(cancelled.send(late).is_err());
        assert!(!west.status("east")?.connected);
        west.set_peer_enabled("east", true).await?;
        let mut old = None;
        for i in 0..2 {
            let (a, b) = pair();
            rx.recv()
                .await
                .unwrap()
                .send(a)
                .map_err(|_| "attempt disappeared")?;
            let link = east
                .attach_authenticated("west", MessageStream::new(b))
                .await?;
            tokio::try_join!(link.ready(), west.wait_ready("east"))?;
            let text = west.kernel().service::<TextService>("app").unwrap();
            let payload = "一".repeat(MAX_MESSAGE + i);
            assert_eq!(
                TextService::bind(&text).echo(payload.clone()).await?,
                format!("east:{payload}")
            );
            if let Some(previous) = old.replace(text) {
                assert!(
                    TextService::bind(&previous)
                        .echo("stale".into())
                        .await
                        .is_err()
                );
            }
            link.close().await?;
        }
        dialer.close().await?;
        assert!(
            TextService::bind(&old.unwrap())
                .echo("closed".into())
                .await
                .is_err()
        );
        Ok::<_, plugin_sdk::ComponentError>(())
    })
    .await?
}
