//! Standalone transport and assembly host. The application catalogs belong
//! to the endpoint processes. This executable has no business contracts.
use aios_bridge::{NodeConfig, Product, ProductBuilder, Result};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
};
use tokio::io::{AsyncBufReadExt, BufReader};

fn status(p: &Product) -> Result<Value> {
    let node = p.node();
    let mut peers = BTreeMap::new();
    for id in node.peers() {
        let s = node.status(id)?;
        let services = s
            .services
            .iter()
            .map(|o| {
                json!({
                "key":o.key, "name":o.name, "lease":o.lease, "version":format!("{}.{}",o.major,o.minor),
                    "path":o.path,"methods":o.methods
                })
            })
            .collect::<Vec<_>>();
        let listeners = s
            .listeners
            .iter()
            .map(|l| json!({"topic":l.topic,"mode":l.mode,"path":l.path}))
            .collect::<Vec<_>>();
        peers.insert(
            id,
            json!({
                "connected":s.connected,"epoch":s.epoch,"ready":s.ready,"scope":s.scope,
                "suspended":s.suspended,"activation":s.activation,
                "revision":s.revision,"waiting":s.waiting,"unavailable":s.unavailable,
                "rejected":s.rejected,"declined":s.declined,
                "services":services,"listeners":listeners,"plugins":s.plugins,
                "error":s.error
            }),
        );
    }
    let mut reply = json!({"id":node.id(),"peers":peers});
    #[cfg(feature = "tls")]
    {
        reply["listeners"] = json!(p.listeners().collect::<Vec<_>>());
    }
    #[cfg(not(feature = "tls"))]
    {
        reply["listeners"] = json!([]);
    }
    Ok(reply)
}
fn print_line(value: &Value) -> Result<()> {
    let mut stream = std::io::stdout().lock();
    writeln!(stream, "{value}")?;
    stream.flush()?;
    Ok(())
}
async fn reload(p: &mut Product, path: &Path) -> Result<()> {
    let reply = match p.reload(path).await {
        Ok(r) => {
            json!({"reloaded":true,"ready":r.ready,"deferred":r.deferred,"suspended":r.suspended,"errors":r.errors})
        }
        Err(e) => json!({"reloaded":false,"error":e.to_string()}),
    };
    print_line(&reply)
}
async fn run(p: &mut Product, path: &Path, stdio: bool) -> Result<()> {
    print_line(&status(p)?)?;
    if stdio {
        // The local supervisor owns this private pipe. Remote nodes cannot
        // submit commands or replace the local configuration path.
        let mut input = BufReader::new(tokio::io::stdin()).lines();
        while let Some(line) = input.next_line().await? {
            match line.trim() {
                "status" => print_line(&status(p)?)?,
                "reload" => reload(p, path).await?,
                "stop" => break,
                _ => print_line(&json!({"error":"expected status, reload or stop"}))?,
            }
        }
    } else {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut reloads = signal(SignalKind::hangup())?;
            let mut term = signal(SignalKind::terminate())?;
            loop {
                tokio::select! {
                    _=term.recv()=>break,
                    result=tokio::signal::ctrl_c()=>{result?;break},
                    _=reloads.recv()=>reload(p,path).await?,
                }
            }
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await?;
    }
    Ok(())
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    const USAGE: &str = "usage: aios-node run <local-plan.json> [--stdio]";
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some("run".as_ref()) {
        return Err(USAGE.into());
    }
    let path = PathBuf::from(args.next().ok_or(USAGE)?);
    let stdio = match args.next() {
        Some(s) if s == "--stdio" && args.next().is_none() => true,
        None => false,
        _ => return Err(USAGE.into()),
    };
    let mut app = ProductBuilder::new()
        .start(NodeConfig::read(&path)?)
        .await?;
    let done = run(&mut app, &path, stdio).await;
    let closed = app.close().await;
    done.and(closed)
}
