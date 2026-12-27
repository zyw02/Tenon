use bridge::{Node, Result};
use std::{process::Stdio, time::Duration};

/// Give a fresh Cordis process a pair of private pipes. Repeating activation
/// on one link checks that an earlier plugin did not retain its resources.
pub async fn twice(node: &Node, peer: &str, script: &str) -> Result<()> {
    exercise(node, peer, script, async |_| Ok(())).await
}

pub async fn exercise(
    node: &Node,
    peer: &str,
    script: &str,
    mut check: impl AsyncFnMut(bool) -> Result<()>,
) -> Result<()> {
    let mut child = tokio::process::Command::new(std::env::var("AIOS_NODE")?)
        .arg(script)
        .env_clear()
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
