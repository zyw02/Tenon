//! Only the interactive executable owns a reader and writes replies.
use crate::process::send;
use plugin_host::{Host, Result};
use serde_json::json;

pub(crate) async fn serve(host: &mut Host, stop: impl Future<Output = ()>) -> Result<()> {
    send(host.diagnostics()?)?;
    // A single console stream needs one reader for its lifetime. Per-read
    // blocking jobs can overlap in Tokio's pool as a worker returns to idle.
    // Keep one line of read-ahead and stop reading even if the pipe stays open.
    let (tx, mut commands) = tokio::sync::mpsc::channel(1);
    let reader = std::thread::Builder::new()
        .name("plugin-stdin".into())
        .spawn(move || -> std::io::Result<()> {
            for line in std::io::stdin().lines() {
                let line = line?;
                if line.trim() == "stop" || tx.blocking_send(line).is_err() {
                    break;
                }
            }
            Ok(())
        })?;
    tokio::pin!(stop);
    loop {
        // Never interrupt a commit. A signal stops admission between commands.
        let cmd = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            cmd = commands.recv() => cmd,
        };
        let Some(cmd) = cmd else {
            break;
        };
        match host.command(&cmd).await {
            Ok(data) => send(data)?,
            Err(e) => send(json!({"error":e.to_string()}))?,
        }
    }
    reader.join().map_err(|_| "console reader panicked")??;
    Ok(())
}
