use bridge::{Node, Result};
use std::{process::Stdio, time::Duration};
use tokio::process::Command;

/// Give a fresh Cordis process a pair of private pipes. Repeating activation
/// on one link checks that an earlier plugin did not retain its resources.
pub async fn twice(node: &Node, peer: &str, script: &str) -> Result<()> {
    exercise(node, peer, cordis(script)?, async |_| Ok(())).await
}

pub fn cordis(script: &str) -> Result<Command> {
    let mut cmd = Command::new(std::env::var("AIOS_NODE")?);
    cmd.arg(script);
    Ok(cmd)
}

pub async fn exercise(
    node: &Node,
    peer: &str,
    mut cmd: Command,
    mut check: impl AsyncFnMut(bool) -> Result<()>,
) -> Result<()> {
    let mut child = cmd
        .env_clear()
        .env("BRIDGE_ID", peer)
        .env("BRIDGE_PEER", node.id())
        .env(
            "BRIDGE_SCOPE",
            if peer == "origin" {
                "source"
            } else {
                "consumer"
            },
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stream = tokio::io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    let link = node.attach_authenticated(peer, stream).await?;
    link.ready().await?;
    for _ in 0..2 {
        node.deploy(peer, "probe", serde_json::Value::Null).await?;
        check(true).await?;
        node.unmount(peer, "probe").await?;
        check(false).await?;
    }
    link.close().await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await??
            .success()
    );
    Ok(())
}
