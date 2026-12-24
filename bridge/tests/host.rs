#![cfg(all(feature = "cli", unix))]
//! A Rust consumer, a CLI node with no business contracts, a Python
//! formatter, and a second provider in an independent runtime.
use aios_bridge::{NodeBuilder, Result};
use plugin_sdk::{host::Target, prelude::*};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::timeout,
};

#[service(key = "render", version = "1.0", wire)]
trait Render {
    async fn format(&self, item: u64) -> Result<String>;
}
struct Layout(PathBuf);
impl Drop for Layout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn exercise(js: Option<PathBuf>) -> Result<()> {
    let root = Layout(std::env::temp_dir().join(format!(
        "aios-host-test-{}-{}",
        std::process::id(),
        js.is_some()
    )));
    fs::DirBuilder::new().mode(0o700).create(&root.0)?;
    let plan = root.0.join("aios.json");
    let sock = root.0.join("control.sock");
    let uid = fs::metadata(&root.0)?.uid();
    let lang = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/lang");
    let python = |file: &str| json!({"program":"/usr/bin/python3","args":["-ISB",lang.join(file)]});
    let database = match js {
        Some(program) => json!({"program":program,"args":[lang.join("lookup.mjs")]}),
        None => python("lookup.py"),
    };
    let write = |prefix: Option<&str>| {
        let mut rows = vec![
            json!({"id":"control","name":"aios-bridge/listen","config":{"address":"unix:control.sock","uid":uid,"transit":true}}),
            json!({"id":"frontend","name":"aios-bridge/spawn","config":{"transit":true,"driver":python("worker.py")}}),
            json!({"id":"database","name":"aios-bridge/spawn","config":{"transit":true,"driver":database}}),
            json!({"id":"card","name":"frontend:format","config":"blue"}),
        ];
        if let Some(value) = prefix {
            rows.push(json!({"id":"items","name":"database:store","config":value}));
        }
        fs::write(&plan, json!({"id":"router","rows":rows}).to_string())
    };
    write(None)?;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_aios-node"))
        .env_clear()
        .kill_on_drop(true)
        .args(["run", plan.to_str().unwrap(), "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut send = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let status: Value = serde_json::from_str(&lines.next_line().await?.ok_or("no node status")?)?;
    assert_eq!(status["id"], "router");
    let mut builder = NodeBuilder::new("control", "control");
    builder
        .peer("router")
        .import::<RenderService>("render-proxy")?;
    let client = builder.start(Target::default()).await?;
    let link = client.dial_local("router", &sock, uid)?;
    client.wait_ready("router").await?;
    let mut view = client.watch("router")?;
    let get = || client.kernel().service::<RenderService>("control");
    loop {
        send.write_all(b"status\n").await?;
        let state: Value =
            serde_json::from_str(&lines.next_line().await?.ok_or("status missing")?)?;
        if state["peers"]["frontend"]["waiting"] == json!(["format"])
            && state["peers"]["database"]["ready"] == true
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await
    }
    assert!(get().is_none());
    for label in [Some("item"), None, Some("asset")] {
        write(label)?;
        send.write_all(b"reload\n").await?;
        let answer: Value =
            serde_json::from_str(&lines.next_line().await?.ok_or("no reload response")?)?;
        assert_eq!(answer["reloaded"], true, "{answer}");
        assert_eq!(answer["errors"], json!({}));
        view.wait_for(|s| {
            s.services
                .iter()
                .any(|o| o.key == "render" && o.path == ["frontend", "router"])
                == label.is_some()
        })
        .await?;
        if let Some(label) = label {
            let h = get().ok_or("formatter suspended")?;
            assert_eq!(
                RenderService::bind(&h).format(42).await?,
                format!("blue/{label}-42")
            );
        } else {
            assert!(get().is_none());
        }
    }
    fs::write(&plan, "{}")?;
    send.write_all(b"reload\n").await?;
    let error: Value = serde_json::from_str(&lines.next_line().await?.unwrap())?;
    assert_eq!(error["reloaded"], false);
    let h = get().unwrap();
    assert_eq!(RenderService::bind(&h).format(43).await?, "blue/asset-43");
    send.write_all(b"stop\n").await?;
    assert!(child.wait().await?.success());
    view.wait_for(|s| !s.connected).await?;
    link.close().await?;
    assert!(!sock.exists() && RenderService::bind(&h).format(44).await.is_err());
    println!(
        "PASS native node: dependency waiting, activation, reverse call, removal, restoration and shutdown"
    );
    Ok(())
}
#[tokio::test]
async fn no_business_contracts_on_relay() -> Result<()> {
    timeout(Duration::from_secs(18), exercise(None)).await?
}
#[tokio::test]
#[ignore = "set AIOS_NODE to the absolute Node.js executable path"]
async fn python_calls_cordis_through_native_host() -> Result<()> {
    timeout(
        Duration::from_secs(18),
        exercise(Some(
            std::env::var_os("AIOS_NODE")
                .ok_or("missing node path")?
                .into(),
        )),
    )
    .await?
}

#[service(key = "check", version = "1.0", wire)]
trait Check {
    async fn run(&self, n: u64) -> Result<Value>;
}

#[tokio::test]
#[ignore = "set AIOS_NODE to the absolute Node.js executable path"]
async fn cordis_events_cross_untyped_relay_both_ways() -> Result<()> {
    use aios_bridge::{NodeConfig, ProductBuilder};
    let program = PathBuf::from(std::env::var_os("AIOS_NODE").ok_or("missing node path")?);
    let worker = |id: &str| {
        json!({"id":id,"name":"aios-bridge/spawn","config":{"transit":true,
        "driver":{"program":program,"args":["verification/mesh-peer.mjs"]}}})
    };
    let config = |color: &str| {
        NodeConfig::parse(
            &json!({"id":"router","rows":[
                worker("source"),worker("sink"),
                {"id":"listener","name":"sink:sink","config":color},
                {"id":"publisher","name":"source:source"},
            ]})
            .to_string(),
        )
    };
    let mut b = ProductBuilder::new();
    plugin_sdk::host::register(
        b.kernel(),
        Manifest::new("client").inject::<CheckService>(0),
        |_| Ok(()),
    )?;
    let mut app = b.start(config("blue")?).await?;
    let node = app.node().clone();
    let mut state = node.watch("source")?;
    let get = || node.kernel().service::<CheckService>("router");
    let wait = |s: &aios_bridge::Status, lease| {
        s.services
            .iter()
            .any(|o| o.key == "check" && o.lease > lease)
            && get().is_some()
    };
    let mut lease = 0;
    for color in ["blue", "green"] {
        if color == "green" {
            let report = app.apply(config(color)?).await?;
            assert!(report.errors.is_empty(), "{report:?}");
        }
        let seen = timeout(Duration::from_secs(6), state.wait_for(|s| wait(s, lease)))
            .await
            .map_err(|_| {
                format!(
                    "event endpoints not ready: {:?} {:?}",
                    node.status("sink"),
                    node.status("source")
                )
            })??;
        lease = seen
            .services
            .iter()
            .find(|s| s.key == "check")
            .unwrap()
            .lease;
        drop(seen);
        let handle = get().unwrap();
        let client = CheckService::bind(&handle);
        assert_eq!(
            client.run(5).await?,
            json!([color, 11, format!("{color}(terminal)")])
        );
        assert_eq!(client.run(0).await?, json!([color, 12, "veto"]));
    }
    app.close().await?;
    println!(
        "PASS Cordis → AIOS → Cordis: emit, parallel, serial, async waterfall, veto and update"
    );
    Ok(())
}
