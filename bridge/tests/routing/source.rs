//! Pure SDK source plugins. The host supplies only the trust policy and
//! transport. No plugin is given a Node, an address book of grants or a key.
use super::*;
use bridge::routing::{SourceState, Subscription};
use plugin_sdk::routing::{NodeRecord, NodeSnapshot, NodeSource, NodeSourceService};
use tokio::sync::{Mutex, mpsc};

const NAME: Id = "fabric";
const SOURCES: &[Id] = &["catalog", "replacement"];
type Update = Result<Option<NodeSnapshot>>;
type Sender = mpsc::UnboundedSender<Update>;

struct Feed {
    updates: Arc<Mutex<mpsc::UnboundedReceiver<Update>>>,
    cursors: mpsc::UnboundedSender<u64>,
}

impl NodeSource for Feed {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Update {
        assert_eq!(ctx.plugin_instance().scope(), "controllers");
        self.cursors.send(after)?;
        self.updates
            .lock()
            .await
            .recv()
            .await
            .ok_or("feed closed")?
    }
}

struct Input {
    send: Sender,
    cursors: mpsc::UnboundedReceiver<u64>,
}

impl Input {
    async fn cursor(&mut self, expected: u64) -> Result<()> {
        assert_eq!(
            timeout(Duration::from_secs(4), self.cursors.recv()).await?,
            Some(expected)
        );
        Ok(())
    }

    fn list(&self, revision: u64, nodes: Vec<NodeRecord>) {
        self.send
            .send(Ok(Some(NodeSnapshot { revision, nodes })))
            .unwrap();
    }
}

fn register(builder: &mut NodeBuilder, component: Id) -> Result<Input> {
    let (send, recv) = mpsc::unbounded_channel();
    let updates = Arc::new(Mutex::new(recv));
    let (tx, cursors) = mpsc::unbounded_channel();
    host::register(
        builder.kernel(),
        Manifest::new(component).provide_named::<NodeSourceService>(NAME, 0),
        move |ctx| {
            ctx.provide_named::<NodeSourceService>(
                NAME,
                Feed {
                    updates: updates.clone(),
                    cursors: tx.clone(),
                },
            )
        },
    )?;
    Ok(Input { send, cursors })
}

fn select(source: Option<Id>) -> Target {
    let mut roots = vec!["entry", "proxy"];
    roots.extend(source);
    Target::from_ids(&roots)
}

fn record() -> NodeRecord {
    NodeRecord::new("w1", "uid-1")
}

fn grant(n: &NodeRecord) -> Result<Option<Member>> {
    Ok((n.id == "w1").then(|| Member::new(&n.id, "workers", &n.incarnation).import("red")))
}

async fn fixture() -> Result<(Node, Input, Input, Input)> {
    let mut builder = NodeBuilder::new("c1", "controllers");
    builder.routing_capacity(2)?;
    profile("red", "red")?.consume(&mut builder, "proxy", &["entry"], &[])?;
    plugin(&mut builder, "entry", "red", "red")?;
    let primary = register(&mut builder, SOURCES[0])?;
    let second = register(&mut builder, SOURCES[1])?;
    let other = register(&mut builder, "unexpected")?;
    let node = builder.start(select(None)).await?;
    Ok((node, primary, second, other))
}

async fn wait(watcher: &Subscription, expected: SourceState) -> Result<()> {
    let mut rx = watcher.watch();
    timeout(Duration::from_secs(4), rx.wait_for(|s| *s == expected)).await??;
    Ok(())
}

#[tokio::test]
async fn replace_or_remove_the_source_without_replacing_the_business_plugin() -> Result<()> {
    let (node, mut first, mut second, mut other) = fixture().await?;
    let h = client(&node, "red");
    let api = ClientService::bind(&h);
    let sub = node.follow_members(NAME, SOURCES, grant)?;
    assert!(node.follow_members(NAME, SOURCES, grant).is_err());
    assert!(node.set_routing_members(99, vec![]).await.is_err());
    assert!(api.view().await?.candidates.is_empty());
    node.set_target(select(Some("unexpected"))).await?;
    wait(&sub, SourceState::Rejected).await?;
    assert!(other.cursors.try_recv().is_err());
    node.set_target(select(Some("catalog"))).await?;
    first.cursor(0).await?;
    first.list(17, vec![record(), NodeRecord::new("ignored", "uid-x")]);
    first.cursor(17).await?;
    wait(
        &sub,
        SourceState::Applied {
            provider: "catalog",
            revision: 17,
            applied: 1,
        },
    )
    .await?;
    assert!(node.status("ignored").is_err());
    let (worker, _) = worker("w1", Log::default()).await?;
    let _link = connect(&node, &worker).await?;
    let id = api.view().await?.candidates.remove(0).instance;
    assert_eq!(api.direct(id.clone(), "one".into()).await?, "w1:one");
    // The feed is blocked waiting for changes during replacement. A late
    // reply from the old sender must never update the next activation.
    node.set_target(select(Some("replacement"))).await?;
    assert!(node.routing_members().1.is_empty());
    first.list(99, vec![record()]);
    assert!(api.direct(id.clone(), "old".into()).await.is_err());
    second.cursor(0).await?;
    assert!(node.status("w1").is_err());
    second.list(1, vec![record()]);
    second.cursor(1).await?;
    wait(
        &sub,
        SourceState::Applied {
            provider: "replacement",
            revision: 1,
            applied: 3,
        },
    )
    .await?;
    let _next = connect(&node, &worker).await?;
    assert_eq!(api.direct(id.clone(), "two".into()).await?, "w1:two");
    node.set_target(select(None)).await?;
    assert!(node.routing_members().1.is_empty());
    assert!(api.direct(id, "revoked".into()).await.is_err());
    wait(&sub, SourceState::Waiting).await?;
    assert!(node.status("w1").is_err());
    sub.close().await?;
    node.set_routing_members(5, vec![]).await?;
    Ok(())
}

#[tokio::test]
async fn stale_incomplete_or_conflicting_reports_never_authorize_a_peer() -> Result<()> {
    let (node, mut first, _second, _other) = fixture().await?;
    node.set_target(select(Some("catalog"))).await?;
    let sub = node.follow_members(NAME, SOURCES, |n| {
        if n.id == "spoof" {
            return grant(&record());
        }
        grant(n)
    })?;
    first.cursor(0).await?;
    first.list(10, vec![record()]);
    first.cursor(10).await?;
    assert!(node.status("w1").is_ok());
    first.send.send(Ok(None)).unwrap();
    first.cursor(10).await?;
    assert_eq!(node.routing_members().0, 1);
    first.send.send(Err("list failed".into())).unwrap();
    first.cursor(0).await?;
    assert!(node.status("w1").is_err());
    for (revision, records) in [
        (9, vec![record()]),
        (10, vec![NodeRecord::new("w1", "different")]),
        (11, vec![record(), record()]),
        (
            11,
            vec![
                NodeRecord::new("ignored", "x"),
                NodeRecord::new("ignored", "y"),
            ],
        ),
        (12, vec![record(), NodeRecord::new("c1", "self")]),
        (
            13,
            vec![
                record(),
                NodeRecord::new("x", "x"),
                NodeRecord::new("y", "y"),
            ],
        ),
        (14, vec![NodeRecord::new("spoof", "uid-1")]),
    ] {
        first.list(revision, records);
        first.cursor(0).await?;
        assert_eq!(sub.state(), SourceState::Rejected);
        assert!(node.routing_members().1.is_empty());
    }
    first.list(10, vec![record()]);
    first.cursor(10).await?;
    assert!(node.status("w1").is_ok());
    let mut marked = record();
    marked.draining = true;
    first.list(11, vec![marked]);
    first.cursor(11).await?;
    assert!(node.routing_members().1[0].draining);
    first.list(12, vec![]);
    first.cursor(12).await?;
    assert!(node.status("w1").is_err());
    first.list(13, vec![record()]);
    first.cursor(13).await?;
    drop(sub);
    assert!(node.routing_members().1.is_empty());
    timeout(Duration::from_secs(4), async {
        while node.status("w1").is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn losing_a_heartbeat_closes_admission_and_requires_a_full_relist() -> Result<()> {
    let (node, mut first, _second, _other) = fixture().await?;
    node.set_target(select(Some("catalog"))).await?;
    let sub = node.follow_members(NAME, SOURCES, grant)?;
    first.cursor(0).await?;
    // Even an empty list must be explicit on a new binding.
    first.send.send(Ok(None)).unwrap();
    first.cursor(0).await?;
    assert_eq!(sub.state(), SourceState::Rejected);
    let ignored = NodeRecord::new("ignored", "uid-b");
    first.list(7, vec![record(), ignored.clone()]);
    first.cursor(7).await?;
    assert!(node.status("w1").is_ok());
    tokio::time::advance(node.limits().timeout + Duration::from_millis(1)).await;
    first.cursor(0).await?;
    assert_eq!(sub.state(), SourceState::Rejected);
    assert!(node.routing_members().1.is_empty());
    // Reordering identical records during a re-list is harmless.
    first.list(7, vec![ignored, record()]);
    first.cursor(7).await?;
    assert!(node.status("w1").is_ok());
    let status = sub.watch();
    sub.close().await?;
    assert_eq!(*status.borrow(), SourceState::Waiting);
    assert!(node.status("w1").is_err());
    Ok(())
}

#[tokio::test]
async fn approval_failure_rejects_the_entire_snapshot_and_releases_the_writer() -> Result<()> {
    let (node, mut first, _second, _other) = fixture().await?;
    node.set_target(select(Some("catalog"))).await?;
    let sub = node.follow_members(NAME, SOURCES, |record| {
        assert_ne!(record.id, "z", "policy failed");
        grant(record)
    })?;
    first.cursor(0).await?;
    first.list(1, vec![record()]);
    first.cursor(1).await?;
    first.list(2, vec![record(), NodeRecord::new("z", "z1")]);
    first.cursor(0).await?;
    assert_eq!(sub.state(), SourceState::Rejected);
    assert!(node.routing_members().1.is_empty());
    first.list(3, vec![record()]);
    first.cursor(3).await?;
    assert!(node.status("w1").is_ok());
    sub.close().await?;
    node.set_routing_members(5, vec![]).await?;
    Ok(())
}
