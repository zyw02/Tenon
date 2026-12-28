#![cfg(all(unix, feature = "websocket"))]

use bridge::{DialFailureKind, Node, NodeBuilder, Result, Status, Tls};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::{fs, path::PathBuf, time::Duration};
use tokio::{net::TcpListener, time::timeout};

struct Certs(PathBuf);

impl Certs {
    fn issue() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("bridge-wss-{}", std::process::id()));
        let output = std::process::Command::new("sh")
            .arg("verification/identities.sh")
            .arg(&dir)
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        Ok(Self(dir))
    }

    fn tls(&self, local: &str, peer: &str) -> Result<Tls> {
        let base = self.0.join(local);
        Tls::new(
            fs::read(base.join("ca.der"))?,
            vec![fs::read(base.join(format!("{local}.der")))?],
            fs::read(base.join(format!("{local}.key.der")))?,
        )?
        .trust(peer, fs::read(base.join(format!("{peer}.der")))?)
    }
}

impl Drop for Certs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[event(wire, topic = "wss.notice", version = "1.0", dispatch = "serial", payload = String, result = String)]
struct Notice;

#[service(key = "wss.echo", version = "1.0", wire)]
trait Echo {
    async fn echo(&self, data: String) -> Result<String>;
}

#[service(key = "wss.events", version = "1.0")]
trait Events {
    async fn announce(&self, ctx: &Ctx<'_, Call>, receiver: String) -> Result<Option<String>>;
}

struct Endpoint(&'static str);

impl Echo for Endpoint {
    async fn echo(&self, data: String) -> Result<String> {
        Ok(format!("{}:{data}", self.0))
    }
}

impl Events for Endpoint {
    async fn announce(&self, ctx: &Ctx<'_, Call>, receiver: String) -> Result<Option<String>> {
        Ok(ctx
            .filter(move |listener| listener.component() == receiver)
            .serial::<Notice>(&self.0.to_owned())
            .await?)
    }
}

async fn endpoint(id: &'static str, peer: &'static str) -> Result<Node> {
    let mut b = NodeBuilder::new(id, id);
    b.peer(peer)
        .expect_scope(peer)?
        .export::<EchoService>()?
        .import_as::<EchoService>("remote.echo", None, Some("remote"), &["echo"])?
        .send_serial::<Notice>()?
        .receive_serial::<Notice>()?;
    host::register(
        b.kernel(),
        Manifest::new("local")
            .provide::<EchoService>(0)
            .provide::<EventsService>(0)
            .emits::<Notice>()
            .observes::<Notice>(),
        move |ctx| {
            ctx.on::<Notice>(move |data| {
                Box::pin(async move { Ok(Some(format!("{data}->{id}"))) })
            })?;
            ctx.provide::<EchoService>(Endpoint(id))?;
            ctx.provide::<EventsService>(Endpoint(id))
        },
    )?;
    b.start(Target::from_ids(&["local"])).await
}

async fn ready(node: &Node, peer: &str) -> Result<Status> {
    let mut status = node.watch(peer)?;
    let snapshot = timeout(
        Duration::from_secs(10),
        status.wait_for(|s| {
            s.ready
                && s.services.iter().any(|service| service.key == "wss.echo")
                && s.listeners
                    .iter()
                    .any(|listener| listener.topic == "wss.notice")
        }),
    )
    .await??
    .clone();
    Ok(snapshot)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_wss_carries_bidirectional_services_and_events_then_withdraws() -> Result<()> {
    let certs = Certs::issue()?;
    let a = endpoint("control", "edge").await?;
    let b = endpoint("edge", "control").await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_tls = certs.tls("edge", "control")?;
    let client_tls = certs.tls("control", "edge")?;
    let server = b.listen_wss(listener, server_tls.clone())?;

    // A certificate from the same CA but without the pinned client identity
    // must not reach the native upgrade or produce a service proxy.
    assert!(
        a.connect_wss(
            "edge",
            &addr.to_string(),
            "edge.test",
            &certs.tls("other", "edge")?
        )
        .await
        .is_err()
    );
    let failure = a
        .connect_tls("edge", &addr.to_string(), "edge.test", &client_tls)
        .await
        .err()
        .unwrap();
    assert_eq!(
        DialFailureKind::classify(failure.as_ref()),
        DialFailureKind::Protocol,
    );
    assert!(!b.status("control")?.connected);
    assert!(
        a.kernel()
            .service_named::<EchoService>(a.scope(), "remote")
            .is_none()
    );

    let dialer = a.dial_wss("edge", addr.to_string(), "edge.test", client_tls)?;
    let (first, _) = tokio::try_join!(ready(&a, "edge"), ready(&b, "control"))?;
    let remote_a = a
        .kernel()
        .service_named::<EchoService>(a.scope(), "remote")
        .unwrap();
    let remote_b = b
        .kernel()
        .service_named::<EchoService>(b.scope(), "remote")
        .unwrap();
    // More than one transport chunk in each direction, including the return.
    let large = "abcd".repeat(10_000);
    let ca = EchoService::bind(&remote_a);
    let cb = EchoService::bind(&remote_b);
    let (from_b, from_a) = tokio::try_join!(ca.echo(large.clone()), cb.echo(large.clone()))?;
    assert_eq!(from_b, format!("edge:{large}"));
    assert_eq!(from_a, format!("control:{large}"));

    let host_a = a.kernel().service::<EventsService>(a.scope()).unwrap();
    let host_b = b.kernel().service::<EventsService>(b.scope()).unwrap();
    let local_a = EventsService::bind(&host_a);
    let local_b = EventsService::bind(&host_b);
    let target_a = a.event_component("edge")?.to_owned();
    let target_b = b.event_component("control")?.to_owned();
    let (heard_b, heard_a) = tokio::try_join!(
        local_a.announce(target_a.clone()),
        local_b.announce(target_b.clone())
    )?;
    assert_eq!(heard_b.as_deref(), Some("control->edge"));
    assert_eq!(heard_a.as_deref(), Some("edge->control"));

    server.close().await?;
    timeout(Duration::from_secs(10), async {
        while a
            .kernel()
            .service_named::<EchoService>(a.scope(), "remote")
            .is_some()
            || b.kernel()
                .service_named::<EchoService>(b.scope(), "remote")
                .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(local_a.announce(target_a).await?, None);
    assert_eq!(local_b.announce(target_b).await?, None);

    let server = b.listen_wss(TcpListener::bind(addr).await?, server_tls)?;
    let (second, _) = tokio::try_join!(ready(&a, "edge"), ready(&b, "control"))?;
    assert_ne!(first.epoch, second.epoch);
    assert!(ca.echo("stale".into()).await.is_err());
    let current = a
        .kernel()
        .service_named::<EchoService>(a.scope(), "remote")
        .unwrap();
    assert_eq!(
        EchoService::bind(&current).echo("new".into()).await?,
        "edge:new"
    );
    dialer.close().await?;
    server.close().await?;
    Ok(())
}
