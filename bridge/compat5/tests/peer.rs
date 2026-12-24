//! The normal test uses two independently configured AIOS endpoints and
//! temporary credentials. No external host, package, or network is needed.
use aios_bridge::{Node, NodeConfig, Product, ProductBuilder, Result};
use aios_bridge_compat5::{DIAL, LISTEN, register};
use plugin_sdk::{host, prelude::*};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::timeout;

#[service(key = "lookup", version = "1.0", wire)]
trait Lookup {
    async fn label(&self, n: u64) -> Result<String>;
}
#[service(key = "render", version = "1.0", wire)]
trait Render {
    async fn format(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<String>;
}
struct Color(String);
impl Lookup for Color {
    async fn label(&self, n: u64) -> Result<String> {
        Ok(format!("item-{n}"))
    }
}
impl Render for Color {
    async fn format(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<String> {
        Ok(format!("{}/{}", self.0, ctx.lookup().label(n).await?))
    }
}

async fn edge(config: NodeConfig) -> Result<Product> {
    let mut b = ProductBuilder::new();
    register(&mut b)?;
    host::register_with::<String>(
        b.kernel(),
        Manifest::new("paint")
            .inject::<LookupService>(0)
            .provide::<RenderService>(0),
        |ctx, color| {
            if !["blue", "green"].contains(&color.as_str()) {
                return Err("unknown color".into());
            }
            ctx.provide::<RenderService>(Color(color.clone()))
        },
    )?;
    b.configured("paint", |v| {
        v.as_str()
            .map(str::to_owned)
            .ok_or_else(|| "expected a color".into())
    })?;
    b.start(config).await
}

async fn exercise(driver: Value, kind: &str, bad_config: bool) -> Result<()> {
    let mut b = ProductBuilder::new();
    register(&mut b)?;
    host::register(
        b.kernel(),
        Manifest::new("store").provide::<LookupService>(0),
        |ctx| ctx.provide::<LookupService>(Color(String::new())),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("client").inject::<RenderService>(0),
        |_| Ok(()),
    )?;
    let config = NodeConfig::parse(
        &json!({"id":"control","rows":[
            {"id":"edge","name":kind,"config":{"driver":driver}},
            {"id":"store","name":"store"},
            {"id":"client","name":"client"},
            {"id":"remote","name":"edge:format","config":"blue"}
        ]})
        .to_string(),
    )?;
    let app = b.start(config).await?;
    let n = app.node();
    let status = timeout(Duration::from_secs(7), n.wait_ready("edge"))
        .await
        .map_err(|_| format!("negotiation failed {:?}", n.status("edge")))??;
    assert!(status.ready && !status.rejected, "{status:?}");
    run(n, bad_config).await?;
    app.close().await
}
async fn run(n: &Node, bad_config: bool) -> Result<()> {
    let service = || n.kernel().service::<RenderService>("control");
    let call = |i: u64| async move {
        let h = service().ok_or("missing remote service")?;
        RenderService::bind(&h).format(i).await
    };
    let mut status = n.watch("edge")?;
    timeout(
        Duration::from_secs(4),
        status.wait_for(|_| service().is_some()),
    )
    .await
    .map_err(|_| format!("missing service {:?}", n.status("edge")))??;
    let previous = service().unwrap();
    assert_eq!(call(42).await?, "blue/item-42");
    assert!(
        n.deploy("edge", "local-file", json!("invalid"))
            .await
            .is_err()
    );
    if bad_config {
        assert!(n.deploy("edge", "format", json!("invalid")).await.is_err());
        // A node can acknowledge a row before its runtime has registered
        // a service. A watch avoids issuing speculative application calls.
        timeout(
            Duration::from_secs(4),
            status.wait_for(|_| service().is_some()),
        )
        .await??;
        assert_eq!(call(41).await?, "blue/item-41");
    }
    let generation = |s: &aios_bridge::Status| {
        s.services
            .iter()
            .find(|o| o.key == "render")
            .map(|o| (s.epoch, o.lease))
    };
    let before = generation(&n.status("edge")?).ok_or("lost binding")?;
    n.deploy("edge", "format", json!("green")).await?;
    timeout(
        Duration::from_secs(4),
        status.wait_for(|s| {
            generation(s).is_some_and(|lease| lease.0 == before.0 && lease.1 > before.1)
                && service().is_some()
        }),
    )
    .await??;
    assert_eq!(call(43).await?, "green/item-43");
    assert!(RenderService::bind(&previous).format(44).await.is_err());
    assert_eq!(call(44).await?, "green/item-44");
    n.unmount("edge", "format").await?;
    timeout(
        Duration::from_secs(4),
        status.wait_for(|_| service().is_none()),
    )
    .await??;
    assert!(n.status("edge")?.connected);
    println!("PASS control → edge → control, blue → green, stale handle rejected, unloaded");
    Ok(())
}

struct Secret(PathBuf);
impl Drop for Secret {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn temporary() -> Result<Secret> {
    use std::io::Write;
    let mut bytes = [0u8; 32];
    #[allow(deprecated)]
    tokio_rustls::rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| "no random")?;
    let path = std::env::temp_dir().join(format!(
        "aios-compat5-{}-{:x}",
        std::process::id(),
        u64::from_ne_bytes(bytes[..8].try_into()?)
    ));
    let mut opts = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.write(true).create_new(true).open(&path)?;
    for b in bytes {
        write!(file, "{b:02x}")?;
    }
    Ok(Secret(path))
}
fn options(address: &str, file: &Path) -> Value {
    json!({"address":address,"token_file":file,"plugins":{"format":"paint"}})
}
#[tokio::test]
async fn two_independent_nodes_reconcile_component_and_callback() -> Result<()> {
    let key = temporary()?;
    let address = format!(
        "ws://{}/link",
        std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?
    );
    let listener = json!({"id":"edge","rows":[{"id":"control","name":LISTEN,
        "config":{"allow":["paint"],"driver":{"address":address,"token_file":key.0}}
    }]});
    let host = edge(NodeConfig::parse(&listener.to_string())?).await?;
    exercise(options(&address, &key.0), DIAL, true).await?;
    host.close().await
}

#[tokio::test]
#[ignore = "requires a separately provisioned protocol-5 test endpoint"]
async fn external_endpoint() -> Result<()> {
    let file = std::env::var("AIOS_TEST_TOKEN_FILE")?;
    let address = std::env::var("AIOS_TEST_WS")?;
    let mut driver = options(&address, Path::new(&file));
    if let Ok(entry) = std::env::var("AIOS_TEST_PLUGIN") {
        driver["plugins"]["format"] = json!(entry);
    }
    if let Ok(ca) = std::env::var("AIOS_TEST_CA") {
        driver["ca"] = json!(ca);
    }
    let mode = if std::env::var_os("AIOS_TEST_LISTEN").is_some() {
        LISTEN
    } else {
        DIAL
    };
    exercise(
        driver,
        mode,
        std::env::var_os("AIOS_TEST_ROLLBACK").is_some(),
    )
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn encrypted_peer_checks_identity_and_allows_repeated_connections() -> Result<()> {
    struct Credentials(PathBuf);
    impl Drop for Credentials {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let key = temporary()?;
    let path = key.0.with_extension("certs");
    let output = std::process::Command::new("sh")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../verification/identities.sh"
        ))
        .arg(&path)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dir = Credentials(path);
    let root = dir.0.join("edge");
    let address = format!(
        "wss://{}/link",
        std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?
    );
    let listener = json!({"id":"edge","rows":[{"id":"control","name":LISTEN,
        "config":{"allow":["paint"],"driver":{"address":address,"token_file":key.0,
            "chain":[root.join("edge.der")],"key":root.join("edge.key.der")}}
    }]});
    let host = edge(NodeConfig::parse(&listener.to_string())?).await?;
    let mut client = options(&address, &key.0);
    client["ca"] = json!(root.join("ca.der"));
    client["server"] = json!("edge.test");
    exercise(client.clone(), DIAL, true).await?;
    exercise(client, DIAL, true).await?;
    host.close().await
}
