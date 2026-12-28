//! One native Worker on each side of a Rust relay. Only the language
//! processes implement the example handles. The relay routes calls and tracks reference grants.
use super::*;
use bridge::{Tls, Worker};
use std::{fs, path::Path};
use tokio::time::timeout;

async fn endpoint(dir: &Path, id: &str, language: &str, scheme: &str) -> Result<Worker> {
    let driver = match language {
        "python" => json!({"program":"/usr/bin/python3","args":["-ISB",
            fs::canonicalize("verification/python_references.py")?,id]}),
        "go" => json!({"program":std::env::var("BRIDGE_GO_REFERENCES_BIN")?,"args":[id]}),
        "swift" => json!({"program":std::env::var("BRIDGE_SWIFT_REFERENCES_BIN")?,"args":[id]}),
        _ => return Err("unknown reference worker".into()),
    };
    let path = dir.join(id).join("worker.json");
    fs::write(
        &path,
        serde_json::to_vec(&json!({
            "id":id, "peer":"relay", "address":format!("{scheme}://127.0.0.1:0"),
            "tls":{"ca":"ca.der", "chain":[format!("{id}.der")],
                   "key":format!("{id}.key.der"), "peer":"relay.der"},
            "driver":driver,
        }))?,
    )?;
    Worker::open(path).await
}

async fn pair(dir: &Path, publisher: &str, consumer: &str) -> Result<()> {
    let mut builder = NodeBuilder::new("relay", "relay");
    builder.peer("origin").transit_references();
    builder
        .peer("reader")
        .transit_references()
        .import::<CheckService>("check")?;
    let relay = builder.start(Target::default()).await?;
    let origin = endpoint(dir, "origin", publisher, "tls").await?;
    let reader = endpoint(dir, "reader", consumer, "wss").await?;
    let read = |f: &str| fs::read(dir.join("relay").join(f));
    let tls = Tls::new(
        read("ca.der")?,
        vec![read("relay.der")?],
        read("relay.key.der")?,
    )?
    .trust("reader", read("reader.der")?)?
    .trust("origin", read("origin.der")?)?;
    let run = async {
        let a = relay
            .connect_tls(
                "origin",
                &origin.local_addr()?.unwrap().to_string(),
                "origin.test",
                &tls,
            )
            .await?;
        let b = relay
            .connect_wss(
                "reader",
                &reader.local_addr()?.unwrap().to_string(),
                "reader.test",
                &tls,
            )
            .await?;
        tokio::try_join!(a.ready(), b.ready())?;
        let get = || relay.kernel().service::<CheckService>(relay.scope());
        let mut changes = relay.watch("reader")?;
        for _ in 0..2 {
            relay.deploy("origin", "probe", Value::Null).await?;
            relay.deploy("reader", "probe", Value::Null).await?;
            changes.wait_for(|_| get().is_some()).await?;
            let service = get().ok_or("missing reference reader")?;
            let check = CheckService::bind(&service);
            assert!(check.verify().await?);
            // Withdraw the publisher first. The reader's injected dependencies
            // must vanish before a replacement can be selected.
            relay.unmount("origin", "probe").await?;
            changes.wait_for(|_| get().is_none()).await?;
            assert!(check.verify().await.is_err());
            relay.unmount("reader", "probe").await?;
        }
        tokio::try_join!(a.close(), b.close())?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    tokio::try_join!(origin.once(), reader.once(), run)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "run sh bridge/verification/references.sh with all three toolchains"]
async fn references_across_language_pairs() -> Result<()> {
    let root = std::env::var("BRIDGE_REFERENCE_CERTS")?;
    let languages = ["python", "go", "swift"];
    for publisher in languages {
        for consumer in languages {
            if publisher != consumer {
                eprintln!("checking {publisher} publisher over TLS and {consumer} reader over WSS");
                timeout(
                    Duration::from_secs(20),
                    pair(Path::new(&root), publisher, consumer),
                )
                .await??;
            }
        }
    }
    Ok(())
}
