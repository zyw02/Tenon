#![cfg(all(unix, feature = "tls"))]
use bridge::{DialFailureKind, Node, NodeBuilder, Result, Tls};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};

struct Certs(PathBuf);
impl Certs {
    fn issue() -> Result<Self> {
        static N: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "certs-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        );
        let tmp = std::env::temp_dir().join(name);
        let output = std::process::Command::new("sh")
            .arg("verification/identities.sh")
            .arg(&tmp)
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).to_string().into());
        }
        Ok(Self(tmp))
    }
    fn identity(&self, id: &str, peer: &'static str, leaf: &str) -> Result<Tls> {
        let base = self.0.join(id);
        let read = |s: &str| fs::read(base.join(s));
        Tls::new(
            read("ca.der")?,
            vec![read(&format!("{id}.der"))?],
            read(&format!("{id}.key.der"))?,
        )?
        .trust(peer, read(&format!("{leaf}.der"))?)
    }
}
impl Drop for Certs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[service(key = "writer", version = "1.0", wire)]
trait Writer {
    async fn apply(&self, gate: bool) -> Result<usize>;
}
struct Write(Arc<AtomicUsize>, Arc<Semaphore>);
impl Writer for Write {
    async fn apply(&self, gate: bool) -> Result<usize> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        if gate {
            self.1.add_permits(1);
            std::future::pending::<()>().await
        }
        Ok(n)
    }
}
async fn control() -> Result<Node> {
    let mut b = NodeBuilder::new("control", "account");
    b.peer("edge")
        .import::<WriterService>("remote.writer")?
        .request("run", Value::Null)?;
    b.start(Target::default()).await
}
async fn device(calls: Arc<AtomicUsize>, signal: Arc<Semaphore>) -> Result<Node> {
    let mut b = NodeBuilder::new("edge", "edge");
    host::register(
        b.kernel(),
        Manifest::new("impl").provide::<WriterService>(0),
        move |ctx| ctx.provide::<WriterService>(Write(calls.clone(), signal.clone())),
    )?;
    b.peer("control")
        .allow_plugin("run", "impl")?
        .export::<WriterService>()?;
    b.start(Target::default()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_disconnect_revokes_both_ends_replays_only_selection_not_inflight_calls() -> Result<()>
{
    let cert = Certs::issue()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Semaphore::new(0));
    let c = control().await?;
    let e = device(calls.clone(), entered.clone()).await?;
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let address = tcp.local_addr()?;
    let tls = cert.identity("edge", "control", "control")?;
    let server = e.listen_tls(tcp, tls.clone())?;
    let client = c.dial_tls(
        "edge",
        address.to_string(),
        "edge.test",
        cert.identity("control", "edge", "edge")?,
    )?;
    let first = c.wait_ready("edge").await?;
    let old = c.kernel().service::<WriterService>("account").unwrap();
    let original = WriterService::bind(&old);
    let work = original.apply(true);
    tokio::pin!(work);
    tokio::select! {
        _=entered.acquire()=>{},
        value=&mut work=>panic!("pending write unexpectedly completed {value:?}"),
        _=tokio::time::sleep(Duration::from_secs(8))=>panic!("missing write")
    }
    server.close().await?;
    let err = timeout(Duration::from_secs(5), &mut work)
        .await?
        .expect_err("disconnected");
    assert!(err.is::<bridge::OutcomeUnknown>(), "{err:?}");
    timeout(Duration::from_secs(5), async {
        while c.kernel().service::<WriterService>("account").is_some() {
            tokio::task::yield_now().await
        }
    })
    .await?;
    assert!(e.kernel().service::<WriterService>("edge").is_none());
    let server = e.listen_tls(TcpListener::bind(address).await?, tls)?;
    let next = c.wait_ready("edge").await?;
    assert_ne!(first.epoch, next.epoch);
    assert!(original.apply(false).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let h = c.kernel().service::<WriterService>("account").unwrap();
    assert_eq!(WriterService::bind(&h).apply(false).await?, 2);
    client.close().await?;
    server.close().await?;
    assert!(e.kernel().service::<WriterService>("edge").is_none());
    Ok(())
}

#[tokio::test]
async fn a_valid_ca_does_not_replace_host_or_peer_identity_checks() -> Result<()> {
    let cert = Certs::issue()?;
    let c = control().await?;
    let e = device(Default::default(), Arc::new(Semaphore::new(0))).await?;
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let address = tcp.local_addr()?.to_string();
    let server = e.listen_tls(tcp, cert.identity("edge", "control", "control")?)?;
    for (id, name, pin) in [
        ("control", "wrong.test", "edge"),
        ("control", "edge.test", "other"),
        ("other", "edge.test", "edge"),
    ] {
        let bad = cert.identity(id, "edge", pin)?;
        let failure = c
            .connect_tls("edge", &address, name, &bad)
            .await
            .err()
            .unwrap();
        // A server can close after TLS when its local pin lookup rejects the
        // client leaf. In that case the client only has transport EOF.
        if id == "control" {
            assert_eq!(
                DialFailureKind::classify(failure.as_ref()),
                DialFailureKind::Authentication
            );
        }
        assert!(!c.status("edge")?.connected);
        assert!(e.kernel().service::<WriterService>("edge").is_none());
    }
    let valid = cert.identity("control", "edge", "edge")?;
    let link = c.connect_tls("edge", &address, "edge.test", &valid).await?;
    link.ready().await?;
    assert!(e.kernel().service::<WriterService>("edge").is_some());
    assert!(
        c.connect_tls("edge", &address, "edge.test", &valid)
            .await
            .is_err()
    );
    assert_eq!(c.status("edge")?.epoch, link.epoch());
    let h = c.kernel().service::<WriterService>("account").unwrap();
    assert_eq!(WriterService::bind(&h).apply(false).await?, 1);
    link.close().await?;
    server.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_peers_share_one_listener_and_only_replace_their_own_generation() -> Result<()> {
    use bridge::{NodeConfig, ProductBuilder};
    use serde_json::json;
    let certs = Certs::issue()?;
    let root = certs.0.join("edge");
    let row = |id: &str, leaf: &str| {
        json!({
            "id":id,"name":"bridge/listen",
            "config":{"address":"tls://127.0.0.1:0","scope":id,"takeover":true,
                "tls":{"ca":root.join("ca.der"),"chain":[root.join("edge.der")],"key":root.join("edge.key.der"),"peer":root.join(format!("{leaf}.der"))}}
        })
    };
    let config = |leaf: &str| {
        NodeConfig::parse(
            &json!({"id":"edge","rows":[row("control","control"),row("other",leaf)]}).to_string(),
        )
    };
    assert!(
        ProductBuilder::new()
            .start(config("control")?)
            .await
            .is_err()
    );
    let mut edge = ProductBuilder::new().start(config("other")?).await?;
    let listeners = edge.listeners().collect::<Vec<_>>();
    assert_eq!(listeners.len(), 1);
    let address = listeners[0].to_string();
    let connect = |name: &'static str, scope: &'static str| {
        let server = address.clone();
        let tls = certs.identity(name, "edge", "edge");
        async move {
            let mut b = NodeBuilder::new(name, scope);
            b.peer("edge").discover();
            let node = b.start(Target::default()).await?;
            let link = node
                .connect_tls("edge", &server, "edge.test", &tls?)
                .await?;
            link.ready().await?;
            Result::<_>::Ok((node, link))
        }
    };
    let (_a, first) = connect("control", "control").await?;
    let (_b, independent) = connect("other", "other").await?;
    let original = edge.node().wait_ready("control").await?.epoch;
    let other = edge.node().wait_ready("other").await?.epoch;
    assert!(connect("control", "bad").await.is_err());
    assert_eq!(edge.node().status("control")?.epoch, original);
    let (_replacement, second) = connect("control", "control").await?;
    let _ = timeout(Duration::from_secs(4), first.wait()).await?;
    assert_ne!(edge.node().wait_ready("control").await?.epoch, original);
    assert_eq!(edge.node().status("other")?.epoch, other);
    assert!(edge.node().status("other")?.ready);
    let mut suspended = config("other")?;
    suspended.rows[0].disabled = true;
    assert_eq!(edge.apply(suspended).await?.suspended, ["control"]);
    timeout(Duration::from_secs(3), second.wait()).await??;
    assert!(connect("control", "control").await.is_err());
    assert_eq!(edge.node().status("other")?.epoch, other);
    assert!(edge.node().status("other")?.ready);
    edge.apply(config("other")?).await?;
    let (_next, third) = connect("control", "control").await?;
    assert_eq!(edge.node().status("other")?.epoch, other);
    tokio::try_join!(third.close(), independent.close())?;
    edge.close().await
}

#[test]
fn peer_pins_are_one_to_one_and_snapshot_local() -> Result<()> {
    let certs = Certs::issue()?;
    let initial = certs.identity("control", "edge", "edge")?;
    let leaf = fs::read(certs.0.join("control/edge.der"))?;
    let other = fs::read(certs.0.join("control/control.der"))?;
    assert!(initial.clone().trust("duplicate", leaf).is_err());
    assert!(initial.clone().trust("edge", other.clone()).is_err());
    assert!(initial.clone().trust("empty", vec![]).is_err());
    let changed = initial.clone().trust("second", other.clone())?;
    assert!(changed.trust("another", other.clone()).is_err());
    initial.trust("another", other)?;
    Ok(())
}

#[test]
#[ignore = "measure a large pin table, excluding handshakes"]
fn measure_pin_index() -> Result<()> {
    // Synthetic public pin bytes with a shared prefix. No connection or
    // certificate validation is being timed here.
    let certs = Certs::issue()?;
    let base = certs.identity("control", "edge", "edge")?;
    let start = std::time::Instant::now();
    let mut tls = base;
    for i in 0u32..4096 {
        let mut pin = vec![0; 512];
        pin[64..68].copy_from_slice(&i.to_be_bytes());
        tls = tls.trust(&format!("peer-{i}"), pin)?;
    }
    println!("4096 pins registration-us={}", start.elapsed().as_micros());
    assert!(tls.trust("other", vec![0; 512]).is_err());
    Ok(())
}
