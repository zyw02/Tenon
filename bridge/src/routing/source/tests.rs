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
