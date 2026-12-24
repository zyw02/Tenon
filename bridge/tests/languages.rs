#![cfg(all(unix, feature = "process"))]
//! All four guests run with a clean environment. No external host or
//! alternate plugin framework is needed by the AIOS service protocol.
use aios_bridge::{NodeConfig, ProductBuilder, Result};
use plugin_sdk::{host, prelude::*};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use tokio::time::timeout;

#[service(key = "lookup", version = "1.0", wire)]
trait Lookup {
    async fn label(&self, id: u64) -> Result<String>;
}
#[service(key = "render", version = "1.0", wire)]
trait Render {
    async fn format(&self, id: u64) -> Result<String>;
    async fn pid(&self) -> Result<u32>;
}
struct Store;
impl Lookup for Store {
    async fn label(&self, id: u64) -> Result<String> {
        Ok(format!("item-{id}"))
    }
}

async fn exercise(program: PathBuf, args: &[&str]) -> Result<()> {
    let worker = json!({"id":"edge","name":"aios-bridge/spawn","config":{"driver":{
        "program":program,"args":args
    }}});
    let config = |color: Value| {
        let mut rows = vec![worker.clone(), json!({"id":"local","name":"lookup"})];
        if !color.is_null() {
            rows.push(json!({"id":"paint","name":"edge:format","config":color}));
        }
        NodeConfig::parse(&json!({"id":"main","rows":rows}).to_string())
    };
    let mut b = ProductBuilder::new();
    host::register(
        b.kernel(),
        Manifest::new("lookup").provide::<LookupService>(0),
        |c| c.provide::<LookupService>(Store),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("consumer").inject::<RenderService>(0),
        |_| Ok(()),
    )?;
    let mut product = b.start(config(json!("blue"))?).await?;
    let status = timeout(Duration::from_secs(8), product.node().wait_ready("edge"))
        .await
        .map_err(|_| format!("worker failed: {:?}", product.node().status("edge")))??;
    assert!(
        status.ready && status.waiting.is_empty() && !status.rejected,
        "{status:?}"
    );
    let node = product.node().clone();
    let kernel = node.kernel();
    let get = || {
        kernel
            .service::<RenderService>("main")
            .expect("render proxy")
    };
    let h = get();
    let old = RenderService::bind(&h);
    let pid = old.pid().await?;
    assert_ne!(pid, std::process::id());
    assert_eq!(old.format(41).await?, "blue/item-41");
    assert!(
        product
            .apply(config(json!("pink"))?)
            .await?
            .errors
            .contains_key("edge")
    );
    assert_eq!(old.format(42).await?, "blue/item-42");
    assert!(
        product
            .apply(config(json!("green"))?)
            .await?
            .errors
            .is_empty()
    );
    assert!(old.format(43).await.is_err());
    let h = get();
    let green = RenderService::bind(&h);
    assert_eq!(green.pid().await?, pid);
    assert_eq!(green.format(43).await?, "green/item-43");

    // Force the owned subprocess to fail while the connection is idle.
    // Only signal the direct child recorded by the OS, never a peer-supplied PID.
    #[cfg(target_os = "linux")]
    {
        let proc = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        assert_eq!(
            proc.lines()
                .find_map(|l| l.strip_prefix("PPid:"))
                .unwrap()
                .trim(),
            std::process::id().to_string()
        );
        let mut watch = product.node().watch("edge")?;
        assert!(
            std::process::Command::new("/bin/kill")
                .args(["-KILL", &pid.to_string()])
                .status()?
                .success()
        );
        timeout(Duration::from_secs(10), async {
            watch
                .wait_for(|s| s.ready && s.epoch != status.epoch)
                .await
                .map(|_| ())
        })
        .await??;
        assert!(green.format(44).await.is_err());
        let h = get();
        let resumed = RenderService::bind(&h);
        assert_ne!(resumed.pid().await?, pid);
        assert_eq!(resumed.format(44).await?, "green/item-44");
    }
    let prior = get();
    let mut pause = config(json!("blue"))?;
    pause.rows[0].disabled = true;
    assert_eq!(product.apply(pause).await?.suspended, ["edge"]);
    assert!(kernel.service::<RenderService>("main").is_none());
    assert!(kernel.service::<LookupService>("main").is_some());
    product.apply(config(json!("blue"))?).await?;
    timeout(Duration::from_secs(8), node.wait_ready("edge")).await??;
    assert!(RenderService::bind(&prior).format(45).await.is_err());
    assert_eq!(
        RenderService::bind(&get()).format(45).await?,
        "blue/item-45"
    );
    assert!(product.apply(config(Value::Null)?).await?.errors.is_empty());
    assert!(kernel.service::<RenderService>("main").is_none());
    assert!(kernel.service::<LookupService>("main").is_some());
    product.close().await
}

#[tokio::test]
async fn python_service() -> Result<()> {
    exercise(
        "/usr/bin/python3".into(),
        &["-ISB", "examples/lang/worker.py"],
    )
    .await
}

#[tokio::test]
#[ignore = "run bridge/verification/languages.sh with the corresponding tools installed"]
async fn external_workers() -> Result<()> {
    let kind = std::env::var("AIOS_GUEST")?;
    let program = PathBuf::from(std::env::var_os("AIOS_PROGRAM").ok_or("missing program")?);
    let args: &[&str] = match kind.as_str() {
        "node" => &["examples/lang/worker.mjs"],
        "bun" => &["--no-env-file", "--no-install", "examples/lang/worker.mjs"],
        "go" | "swift" => &[],
        _ => return Err("unknown test guest".into()),
    };
    exercise(program, args).await
}
