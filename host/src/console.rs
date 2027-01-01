//! Only the interactive executable owns a reader and writes replies.
use crate::process::send;
use plugin_host::{Host, Result};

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
                if line.trim() == "stop" {
                    let (reply, decision) = tokio::sync::oneshot::channel();
                    if tx.blocking_send((line, Some(reply))).is_err()
                        || decision.blocking_recv().unwrap_or(true)
                    {
                        break;
                    }
                } else if tx.blocking_send((line, None)).is_err() {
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
        let Some((cmd, stop_reply)) = cmd else {
            break;
        };
        if let Some(reply) = stop_reply {
            let result = host.prepare_planned_stop().await;
            let _ = reply.send(result.is_ok());
            match result {
                Ok(()) => break,
                Err(error) => send(crate::control::console_error(error.as_ref()))?,
            }
            continue;
        }
        match host.command(&cmd).await {
            Ok(data) => send(data)?,
            Err(e) => send(crate::control::console_error(e.as_ref()))?,
        }
    }
    reader.join().map_err(|_| "console reader panicked")??;
    Ok(())
}
