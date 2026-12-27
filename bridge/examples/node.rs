//! Two processes, two separate kernels. Each compiles its own implementation
//! and shares only the wire service definitions. See bridge/README.md.
use bridge::{Node, NodeBuilder, Result};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::json;
use std::time::Duration;
#[path = "node/burst.rs"]
mod burst;
#[path = "node/events.rs"]
mod events;

#[service(key = "lookup", version = "1.0", wire)]
trait Lookup {
    async fn label(&self, id: u64) -> Result<String>;
}
#[service(key = "render", version = "1.0", wire)]
trait Render {
    async fn format(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String>;
}
// Optional contract exposed by the Cordis interoperability fixture.
#[service(key = "skills", version = "1.0", wire)]
trait Skills {
    async fn get(&self, name: String) -> Result<serde_json::Value>;
}
#[service(key = "report", version = "1.0")]
trait Report {
    async fn read(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String>;
}

struct LocalLookup;
impl Lookup for LocalLookup {
    async fn label(&self, id: u64) -> Result<String> {
        burst::rendezvous(id).await?;
        Ok(format!("item-{id}"))
    }
}
struct LocalReport;
impl Report for LocalReport {
    async fn read(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        ctx.render().format(id).await
    }
}

struct RemoteRenderer;
struct Formatter(String);
impl Plugin for RemoteRenderer {
    type Config = String;
    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, config: &String) -> StartResult {
        ctx.provide::<RenderService>(Formatter(config.clone()))
    }
}
impl Render for Formatter {
    async fn format(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
        // An ordinary dependency. The same plugin also works when Lookup is local.
        Ok(format!("{}/{}", self.0, ctx.lookup().label(id).await?))
    }
}

async fn controller() -> Result<Node> {
    let mut b = NodeBuilder::new("control", "control-app");
    host::register(
        b.kernel(),
        burst::manifest(Manifest::new("lookup"))?.provide::<LookupService>(0),
        |c| c.provide::<LookupService>(LocalLookup),
    )?;
    host::register(
        b.kernel(),
        burst::manifest(Manifest::new("report"))?
            .provide::<ReportService>(0)
            .inject::<RenderService>(0),
        |c| c.provide::<ReportService>(LocalReport),
    )?;
    b.peer("edge")
        .export::<LookupService>()?
        .import::<RenderService>("edge.render")?
        .import::<SkillsService>("edge.skills")?;
    let base = events::prepare(&mut b, Target::from_ids(&["report", "lookup"]))?;
    b.start(base).await
}
async fn edge() -> Result<Node> {
    let mut b = NodeBuilder::new("edge", "device");
    host::register_configured(
        b.kernel(),
        burst::manifest(Manifest::new("formatter"))?
            .inject::<LookupService>(0)
            .provide::<RenderService>(0),
        || RemoteRenderer,
    )?;
    b.peer("control")
        .import::<LookupService>("control.lookup")?
        .export::<RenderService>()?
        .allow_configured("format", "formatter", |v| match v.as_str() {
            Some("blue" | "green") => Ok(v.as_str().unwrap().to_string()),
            _ => Err("invalid format".into()),
        })?;
    b.start(Target::default()).await
}

async fn exercise(node: &Node) -> Result<()> {
    let status = node.wait_ready("edge").await?;
    println!(
        "controller pid={} connected epoch={}",
        std::process::id(),
        status.epoch
    );
    assert!(
        node.kernel()
            .service::<ReportService>(node.scope())
            .is_none()
    );
    assert!(
        node.deploy("edge", "format", json!("blue"))
            .await?
            .waiting
            .is_empty()
    );
    let skills = node.kernel().service::<SkillsService>(node.scope());
    if std::env::var_os("BRIDGE_REQUIRE_SKILLS").is_some() {
        let service = skills.as_ref().ok_or("DSH service not assembled")?;
        let data = SkillsService::bind(service).get("item-42".into()).await?;
        assert_eq!(data["content"], "blue");
        assert_eq!(data["name"], "item-42");
        println!("DSH skills.get(item-42) -> blue");
    }
    let original = node
        .kernel()
        .service::<ReportService>(node.scope())
        .ok_or("missing report service")?;
    let before = ReportService::bind(&original).read(42).await?;
    assert_eq!(before, "blue/item-42");
    events::check(node, "blue").await?;
    println!("controller -> edge -> controller: {before}");
    assert!(
        node.deploy("edge", "format", json!("invalid"))
            .await
            .is_err()
    );
    assert_eq!(ReportService::bind(&original).read(42).await?, before);
    node.deploy("edge", "format", json!("green")).await?;
    assert!(ReportService::bind(&original).read(42).await.is_err());
    let updated = node
        .kernel()
        .service::<ReportService>(node.scope())
        .ok_or("missing replacement")?;
    let after = ReportService::bind(&updated).read(42).await?;
    assert_eq!(after, "green/item-42");
    events::check(node, "green").await?;
    if let Some(prior) = skills {
        assert!(
            SkillsService::bind(&prior)
                .get("item-42".into())
                .await
                .is_err()
        );
        let now = node
            .kernel()
            .service::<SkillsService>(node.scope())
            .ok_or("DSH service missing")?;
        let info = SkillsService::bind(&now).get("item-42".into()).await?;
        assert_eq!(info["content"], "green");
        println!("DSH skills.get(item-42) -> green");
    }
    println!("hot replacement: {after}; invalid config rejected; old handle revoked");
    burst::check(node).await?;
    node.unmount("edge", "format").await?;
    assert!(
        node.kernel()
            .service::<ReportService>(node.scope())
            .is_none()
    );
    assert!(ReportService::bind(&updated).read(42).await.is_err());
    assert!(
        node.kernel()
            .service::<SkillsService>(node.scope())
            .is_none()
    );
    println!("unmounted: dependent suspended");
    // Leave an active selection to verify cleanup when this connection goes away.
    node.deploy("edge", "format", json!("blue")).await?;
    Ok(())
}

#[cfg(feature = "tls")]
fn identity(dir: &str, id: &str, peer: &'static str) -> Result<bridge::Tls> {
    let read = |s: &str| std::fs::read(std::path::Path::new(dir).join(s));
    bridge::Tls::new(
        read("ca.der")?,
        vec![read(&format!("{id}.der"))?],
        read(&format!("{id}.key.der"))?,
    )?
    .trust(peer, read(&format!("{peer}.der"))?)
}

async fn session(role: &str, kind: &str, addr: &str, credential: &str) -> Result<()> {
    let (node, link) = match role {
        "edge" => {
            let node = edge().await?;
            let link = match kind {
                #[cfg(unix)]
                "local" => {
                    let listener = tokio::net::UnixListener::bind(addr)?;
                    println!("edge listening pid={} transport=local", std::process::id());
                    node.attach_local("control", listener.accept().await?.0, credential.parse()?)
                        .await?
                }
                #[cfg(feature = "tls")]
                "tls" => {
                    let tls = identity(credential, "edge", "control")?;
                    let listener = tokio::net::TcpListener::bind(addr).await?;
                    println!(
                        "edge listening pid={} transport=tls address={}",
                        std::process::id(),
                        listener.local_addr()?
                    );
                    node.accept_tls(listener.accept().await?.0, &tls).await?
                }
                _ => return Err("unsupported transport".into()),
            };
            (node, link)
        }
        "control" => {
            let node = controller().await?;
            let link = match kind {
                #[cfg(unix)]
                "local" => node.dial_local("edge", addr, credential.parse()?)?,
                #[cfg(feature = "tls")]
                "tls" => node.dial_tls(
                    "edge",
                    addr,
                    "edge.test",
                    identity(credential, "control", "edge")?,
                )?,
                #[cfg(feature = "websocket")]
                "wss" => node.dial_wss(
                    "edge",
                    addr,
                    "edge.test",
                    identity(credential, "control", "edge")?,
                )?,
                #[cfg(feature = "websocket")]
                "listen-wss" => {
                    let tls = identity(credential, "control", "edge")?;
                    let tcp = tokio::net::TcpListener::bind(addr).await?;
                    println!("listening on {}", tcp.local_addr()?);
                    node.listen_wss(tcp, tls)?
                }
                #[cfg(feature = "tls")]
                "listen" => {
                    let tls = identity(credential, "control", "edge")?;
                    let tcp = tokio::net::TcpListener::bind(addr).await?;
                    println!("listening on {}", tcp.local_addr()?);
                    node.listen_tls(tcp, tls)?
                }
                _ => return Err("unsupported transport".into()),
            };
            exercise(&node).await?;
            link.close().await?;
            assert!(
                node.kernel()
                    .service::<ReportService>(node.scope())
                    .is_none()
            );
            println!("PASS control");
            return Ok(());
        }
        _ => return Err("unknown role".into()),
    };
    link.wait().await?;
    assert!(!node.status("control")?.connected);
    assert!(
        node.kernel()
            .service::<RenderService>(node.scope())
            .is_none()
    );
    assert!(
        node.kernel()
            .service::<LookupService>(node.scope())
            .is_none()
    );
    println!("PASS edge: all session grants withdrawn");
    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 1)]
async fn main() -> Result<()> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() != 5 {
        return Err(
            "usage: node <edge|control> <local|tls|listen|wss|listen-wss> <socket-path|host:port> <uid|cert-dir>".into(),
        );
    }
    tokio::time::timeout(
        Duration::from_secs(60),
        session(&args[1], &args[2], &args[3], &args[4]),
    )
    .await?
}
