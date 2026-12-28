#![cfg(all(unix, feature = "tls"))]

use bridge::{Node, NodeBuilder, NodeConfig, ProductBuilder, Result, Tls, sessions::SessionPlan};
use plugin_sdk::{host::Target, prelude::*};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};

#[service(key = "session.test-target", version = "1.0", wire)]
trait TargetView {
    async fn text(&self) -> Result<String>;
}
struct Text(String);
impl TargetView for Text {
    async fn text(&self) -> Result<String> {
        Ok(self.0.clone())
    }
}

#[service(key = "session.test-probe", version = "1.0", wire)]
trait Probe {
    async fn report(&self) -> Result<u64>;
    async fn rotate(&self) -> Result<u64>;
    async fn retry(&self) -> Result<u64>;
    async fn blocked(&self) -> Result<bool>;
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self> {
        let path =
            std::env::temp_dir().join(format!("bridge-approved-session-{}", std::process::id()));
        let output = Command::new("sh")
            .arg("verification/identities.sh")
            .arg(&path)
            .args(["edge", "control", "owner", "other"])
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildProcess(Child);
impl Drop for ChildProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn identity(dir: &Path, current: &str, peer: &str) -> Result<Tls> {
    let dir = dir.join(current);
    Tls::new(
        fs::read(dir.join("ca.der"))?,
        vec![fs::read(dir.join(format!("{current}.der")))?],
        fs::read(dir.join(format!("{current}.key.der")))?,
    )?
    .trust(peer, fs::read(dir.join(format!("{peer}.der")))?)
}

#[tokio::test]
#[ignore = "launch only as the test's child listener"]
async fn approved_session_target_process() -> Result<()> {
    let keys =
        PathBuf::from(std::env::var_os("APPROVED_SESSION_KEYS").ok_or("missing test identities")?);
    let mut builder = NodeBuilder::new("edge", "device");
    builder.kernel().register_configured::<String>(
        Manifest::new("text").provide::<TargetViewService>(0),
        |ctx, text| ctx.provide::<TargetViewService>(Text(text.clone()).into()),
    )?;
    builder
        .peer("control")
        .expect_scope("app")?
        .export::<TargetViewService>()?
        .allow_configured("show", "text", |value| match value.as_str() {
            Some("locally-approved") => Ok("locally-approved".to_owned()),
            _ => Err("target configuration was not approved".into()),
        })?;
    let target = builder.start(Target::default()).await?;
    let bind = std::env::var("APPROVED_SESSION_BIND").unwrap_or_else(|_| "127.0.0.1:0".into());
    let listener = TcpListener::bind(bind).await?;
    let address = listener.local_addr()?;
    let tls = identity(&keys, "edge", "control")?;
    let supervisor = match std::env::var("APPROVED_SESSION_SCHEME").as_deref() {
        #[cfg(feature = "websocket")]
        Ok("wss") => target.listen_wss(listener, tls)?,
        _ => target.listen_tls(listener, tls)?,
    };
    println!("SESSION_TARGET {address}");
    tokio::task::spawn_blocking(|| std::io::stdin().read_to_end(&mut Vec::new())).await??;
    supervisor.close().await
}

async fn target_process(
    keys: &Path,
    address: &str,
    scheme: &str,
) -> Result<(ChildProcess, String)> {
    let mut target = ChildProcess(
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "approved_session_target_process",
                "--ignored",
                "--nocapture",
            ])
            .env("APPROVED_SESSION_SCHEME", scheme)
            .env("APPROVED_SESSION_KEYS", keys)
            .env("APPROVED_SESSION_BIND", address)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let output = target.0.stdout.take().unwrap();
    let actual = timeout(
        Duration::from_secs(8),
        tokio::task::spawn_blocking(move || {
            BufReader::new(output).lines().find_map(|line| {
                line.ok()?
                    .strip_prefix("SESSION_TARGET ")
                    .map(str::to_owned)
            })
        }),
    )
    .await??
    .ok_or("target listener did not start")?;
    Ok((target, actual))
}

fn config(keys: &Path, address: &str, scheme: &str) -> Value {
    let cert = |name: &str| keys.join("control").join(format!("{name}.der"));
    let listen = |peer: &str, scope: &str| {
        json!({
            "id": peer,
            "name": "bridge/listen",
            "config": {
                "address":"tls://127.0.0.1:0", "scope": scope,
                "tls":{"ca":cert("ca"),"chain":[cert("control")],"key":cert("control.key"),"peer":cert(peer)}
            }
        })
    };
    json!({
        "id": "control", "scope": "app",
        "rows": [
            listen("owner", "client"),
            listen("other", "observer"),
            {"id":"edge","name":"bridge/dial","config":{
                "scope":"device","address": format!("{scheme}://{address}"),"deferred":true,
                "tls": {"ca":cert("ca"),"chain":[cert("control")],"key":cert("control.key"),
                        "peer":cert("edge"),"server":"edge.test"}
            }},
            {"id":"session-provider","name":"session-provider"},
            {"id":"requester-plugin","name":"owner:probe"},
        ]
    })
}

async fn observe<S: plugin_sdk::Contract>(node: &Node, present: bool) -> Result<()> {
    timeout(Duration::from_secs(8), async {
        while node.kernel().service::<S>(node.scope()).is_some() != present {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

async fn retired(node: &Node) -> Result<()> {
    observe::<TargetViewService>(node, false).await?;
    timeout(Duration::from_secs(8), async {
        while !node.remote_target("edge")?.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    assert!(!node.status("edge")?.connected);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "set AIOS_NODE to the Node.js executable and install locked Cordis dependencies"]
async fn approved_runtime_opens_runs_and_cleans_up_three_process_sessions() -> Result<()> {
    exercise("tls").await?;
    #[cfg(feature = "websocket")]
    exercise("wss").await?;
    Ok(())
}

async fn exercise(scheme: &str) -> Result<()> {
    let keys = Scratch::new()?;
    let (mut target, address) = target_process(&keys.0, "127.0.0.1:0", scheme).await?;

    let raw = config(&keys.0, &address, scheme);
    let original = NodeConfig::parse(&raw.to_string())?;
    let mut builder = ProductBuilder::new();
    builder.grant_sessions(
        "owner",
        "session-provider",
        "owner-session",
        BTreeMap::from([(
            "approved-target".into(),
            SessionPlan {
                peer: "edge".into(),
                deployments: BTreeMap::from([("show".into(), json!("locally-approved"))]),
            },
        )]),
    )?;
    let mut product = builder
        .start_with(original.clone(), |node, _| {
            node.contract::<ProbeService>(None)?
                .contract::<TargetViewService>(None)?;
            Ok(())
        })
        .await?;
    assert!(!product.node().status("edge")?.connected);
    let listen = product
        .listeners()
        .next()
        .ok_or("missing requester listener")?;

    let mut other = NodeBuilder::new("other", "observer");
    other.peer("control").expect_scope("app")?;
    let other = other.start(Target::default()).await?;
    let observer = other
        .connect_tls(
            "control",
            &listen.to_string(),
            "control.test",
            &identity(&keys.0, "other", "control")?,
        )
        .await?;
    assert!(
        observer
            .ready()
            .await?
            .services
            .iter()
            .all(|offer| offer.key != "bridge.sessions")
    );

    let _owner = ChildProcess(
        Command::new(std::env::var_os("AIOS_NODE").ok_or("missing AIOS_NODE")?)
            .arg("verification/approved-sessions.mjs")
            .arg(listen.port().to_string())
            .arg(keys.0.join("owner"))
            .spawn()?,
    );
    product.node().wait_ready("owner").await?;
    observe::<ProbeService>(product.node(), true).await?;
    observe::<TargetViewService>(product.node(), true).await?;
    let report = product
        .node()
        .kernel()
        .service::<ProbeService>("app")
        .unwrap();
    let probe = ProbeService::bind(&report);
    let first = probe.report().await?;
    assert_eq!(first, product.node().status("edge")?.epoch);
    let view = product
        .node()
        .kernel()
        .service::<TargetViewService>("app")
        .unwrap();
    assert_eq!(
        TargetViewService::bind(&view).text().await?,
        "locally-approved"
    );

    // A normal local reload cannot own the deferred target selection.
    product.apply(original.clone()).await?;
    assert_eq!(
        product.node().remote_target("edge")?.get("show"),
        Some(&json!("locally-approved"))
    );
    let mut overlay = raw.clone();
    overlay["rows"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"competing-row","name":"edge:show"}));
    assert!(
        product
            .apply(NodeConfig::parse(&overlay.to_string())?)
            .await
            .is_err()
    );
    let rotated = probe.rotate().await?;
    assert_ne!(first, rotated);
    assert_eq!(rotated, product.node().status("edge")?.epoch);

    let mut disabled = raw;
    disabled["rows"][2]["disabled"] = json!(true);
    product
        .apply(NodeConfig::parse(&disabled.to_string())?)
        .await?;
    assert!(probe.blocked().await?);
    assert!(product.node().status("edge")?.suspended);
    product.apply(original).await?;
    assert!(!product.node().status("edge")?.connected);
    let resumed = probe.retry().await?;
    assert_ne!(resumed, rotated);
    target.0.kill()?;
    target.0.wait()?;
    retired(product.node()).await?;
    assert!(probe.retry().await.is_err());
    let (_replacement, replacement_address) = target_process(&keys.0, &address, scheme).await?;
    assert_eq!(replacement_address, address);
    assert_ne!(probe.retry().await?, resumed);

    product.node().set_peer_enabled("owner", false).await?;
    retired(product.node()).await?;
    observer.close().await?;
    product.close().await?;
    Ok(())
}
