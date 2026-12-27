use super::*;
use plugin_sdk::host::Target;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use tokio::{sync::Notify, time};

struct Feed(Arc<Notify>);

impl NodeSource for Feed {
    async fn next(&self, _: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        if after == 0 {
            return Ok(Some(NodeSnapshot {
                revision: 1,
                nodes: vec![NodeRecord::new("worker", "uid")],
            }));
        }
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn blocked_pin_refresh_cannot_extend_a_pending_source_deadline() -> Result<()> {
    let mut builder = NodeBuilder::new("reader", "readers");
    builder.routing_capacity(1)?;
    let waiting = Arc::new(Notify::new());
    let ready = waiting.clone();
    host::register(
        builder.kernel(),
        Manifest::new("catalog").provide::<NodeSourceService>(0),
        move |ctx| ctx.provide::<NodeSourceService>(Feed(ready.clone())),
    )?;
    let node = builder.start(Target::from_ids(&["catalog"])).await?;
    let timeout = node.limits().timeout;
    let (release, blocked) = mpsc::channel();
    let blocked = Mutex::new(blocked);
    let (started, mut running) = tokio::sync::mpsc::unbounded_channel();
    let checks = Arc::new(AtomicUsize::new(0));
    let count = checks.clone();
    let sub = Sink::Custom(node).follow(None, &["catalog"], Some(timeout * 2 / 3), move |_| {
        if count.fetch_add(1, Ordering::SeqCst) > 0 {
            started.send(())?;
            blocked
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))?;
        }
        Ok(None)
    })?;
    time::timeout(Duration::from_secs(2), waiting.notified()).await?;
    assert!(matches!(sub.state(), SourceState::Applied { .. }));
    // The approval worker stays blocked while the source call exhausts
    // its original budget. A fresh timeout here would keep stale grants.
    time::pause();
    time::advance(timeout * 3 / 4).await;
    assert_eq!(time::timeout(timeout / 5, running.recv()).await?, Some(()));
    time::advance(timeout / 3).await;
    time::resume();
    let mut state = sub.watch();
    time::timeout(
        Duration::from_secs(1),
        state.wait_for(|s| *s == SourceState::Rejected),
    )
    .await??;
    assert_eq!(checks.load(Ordering::SeqCst), 2);
    release.send(())?;
    sub.close().await
}

#[plugin_sdk::event(topic="feed/notice",version="1.0",dispatch="emit",payload=u64)]
struct Notice;

#[tokio::test]
async fn source_loss_fences_a_ready_event_socket_before_background_cleanup() -> Result<()> {
    use plugin_sdk::channel::events::NamedEventCodec;
    let mut builder = NodeBuilder::new("reader", "lab");
    let topic = <Notice as kernel::Topic>::ID;
    builder.routing_capacity(1)?.routing_event(
        None,
        topic.name,
        NamedEventCodec::at::<Notice>(topic, 0),
        false,
    )?;
    let waiting = Arc::new(Notify::new());
    let ready = waiting.clone();
    host::register(
        builder.kernel(),
        Manifest::new("catalog")
            .provide::<NodeSourceService>(0)
            .observes::<Notice>(),
        move |ctx| {
            ctx.on::<Notice>(|_| Ok(()))?;
            ctx.provide::<NodeSourceService>(Feed(ready.clone()))
        },
    )?;
    let reader = builder.start(Target::from_ids(&["catalog"])).await?;
    let sub = Sink::Custom(reader.clone()).follow(None, &["catalog"], None, |record| {
        Ok(Some(Member::new(&record.id, "lab", &record.incarnation)))
    })?;
    time::timeout(Duration::from_secs(3), waiting.notified()).await?;
    let mut host = NodeBuilder::new("worker", "lab");
    host.peer("reader").send_event::<Notice>()?;
    let worker = host.start(Target::default()).await?;
    let (a, b) = tokio::io::duplex(4096);
    let (x, y) = tokio::try_join!(
        reader.attach_authenticated("worker", a),
        worker.attach_authenticated("reader", b)
    )?;
    tokio::try_join!(x.ready(), y.ready())?;
    let wire = reader
        .0
        .port("worker")?
        .route_wire()
        .ok_or("missing event wire")?;
    assert!(wire.admitting());
    // No yield on this current-thread runtime. The table and its wire
    // still exist. Only the source binding has become ineligible.
    drop(sub);
    assert!(!wire.stop.is_cancelled());
    assert!(!wire.admitting());
    let _ = time::timeout(Duration::from_secs(3), async {
        tokio::join!(x.wait(), y.wait())
    })
    .await?;
    Ok(())
}
