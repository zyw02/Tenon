//! Local operator channel for an explicitly managed process. It is independent
//! of all plugin traffic. Only the host's existing command handler mutates state.
use plugin_host::{Host, Result};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::{
            fs::MetadataExt,
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    path::Path,
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

const MAX_REQUEST: usize = 1024 * 1024;
const CLIENT_WAIT: Duration = Duration::from_secs(3);

fn uid() -> libc::uid_t {
    // SAFETY: geteuid has no pointer arguments or preconditions.
    unsafe { libc::geteuid() }
}

fn address(directory: &Path, profile: &str) -> Result<SocketAddr> {
    // Kernel-managed lifetime, no stale socket file on crash. Directory
    // identity works with symlinks and long checkout paths.
    let meta = fs::metadata(directory)?;
    let id = format!("{}:{}:{}:{profile}", uid(), meta.dev(), meta.ino());
    let key = crate::cli::files::hash(id.as_bytes());
    Ok(SocketAddr::from_abstract_name(format!(
        "plugin-runtime-{key}"
    ))?)
}

fn same_user(conn: &UnixStream) -> Result<()> {
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let mut len = size;
    // SAFETY: the fd is live, and both output buffers have the specified sizes.
    let rc = unsafe {
        libc::getsockopt(
            conn.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &mut len,
        )
    };
    // SAFETY: short-circuit evaluation first checks a full, successful write.
    if rc != 0 || len != size || unsafe { cred.assume_init() }.uid != uid() {
        return Err("operator channel requires the same local user".into());
    }
    Ok(())
}

pub(crate) fn request(dir: &Path, profile: &str, line: &str) -> Result<Value> {
    if line.len() > MAX_REQUEST {
        return Err("control request too large".into());
    }
    let conn = UnixStream::connect_addr(&address(dir, profile)?).map_err(|e| {
        format!(
            "no running {} serve for profile {profile} in {}: {e}",
            env!("CARGO_BIN_NAME"),
            dir.display()
        )
    })?;
    same_user(&conn)?;
    conn.set_write_timeout(Some(CLIENT_WAIT))?;
    exchange(conn, line)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlError {
    code: String,
    message: String,
    #[serde(default)]
    details: Option<Value>,
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ControlError {}

pub(crate) fn error_code<'a>(e: &'a (dyn std::error::Error + 'static)) -> Option<&'a str> {
    e.downcast_ref::<ControlError>()
        .map(|err| err.code.as_str())
}

pub(crate) fn error_details<'a>(e: &'a (dyn std::error::Error + 'static)) -> Option<&'a Value> {
    e.downcast_ref::<ControlError>()
        .and_then(|err| err.details.as_ref())
}

// Classify only host-owned errors. Never interpret plugin-provided text
// as a publication receipt, a timeout stage or a request to retry.
fn classification<'a>(
    e: &'a (dyn std::error::Error + 'static),
) -> Option<(&'static str, Option<&'a Value>)> {
    if e.is::<plugin_host::StalePlan>() {
        Some(("stale_plan", None))
    } else if let Some(change) = e.downcast_ref::<plugin_host::PublishedLoadError>() {
        Some(("published_with_error", Some(&change.details)))
    } else if let Some(update) = e.downcast_ref::<plugin_host::RejectedUpdate>() {
        Some(("command_failed", Some(&update.details)))
    } else if let Some(restart) = e.downcast_ref::<plugin_host::RestartRequired>() {
        Some(("restart_required", Some(&restart.details)))
    } else {
        None
    }
}

fn rejection(e: &(dyn std::error::Error + 'static)) -> Value {
    match classification(e) {
        Some((code, details)) => {
            let mut err = json!({"code":code, "message":e.to_string()});
            if let Some(info) = details {
                err["details"] = info.clone();
            }
            json!({"rejected":err})
        }
        None => json!({"error":e.to_string()}),
    }
}

pub(crate) fn console_error(e: &(dyn std::error::Error + 'static)) -> Value {
    let mut row = json!({"error":e.to_string()});
    if let Some((code, details)) = classification(e) {
        row["code"] = code.into();
        row["message"] = row["error"].clone();
        if let Some(info) = details {
            row["details"] = info.clone();
        }
    }
    row
}

/// The server can complete a retirement or a plugin write and then exit
/// before delivering the receipt. Once sending begins, a broken exchange
/// cannot establish whether it ran. Never reconnect or replay here.
fn exchange(mut conn: UnixStream, line: &str) -> Result<Value> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Response {
        Ok(Value),
        Error(String),
        Rejected(ControlError),
    }
    let unknown = |why: String| ControlError {
        code: "outcome_unknown".into(),
        message: format!("control command outcome unknown: {why}"),
        details: None,
    };
    conn.write_all(line.as_bytes())
        .and_then(|()| conn.shutdown(Shutdown::Write))
        .map_err(|e| unknown(e.to_string()))?;
    match serde_json::from_reader(io::BufReader::new(conn))
        .map_err(|_| unknown("missing or invalid reply".into()))?
    {
        Response::Ok(value) => Ok(value),
        Response::Error(message) => Err(message.into()),
        Response::Rejected(error) => Err(error.into()),
    }
}

type Reply = oneshot::Sender<Value>;

fn read(conn: &mut UnixStream) -> Result<String> {
    let deadline = Instant::now() + CLIENT_WAIT;
    let mut data = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("control request timed out".into());
        }
        conn.set_read_timeout(Some(remaining))?;
        let mut buf = [0u8; 8192];
        let size = conn.read(&mut buf)?;
        if size == 0 {
            break;
        }
        if data.len() + size > MAX_REQUEST {
            return Err("control request too large".into());
        }
        data.extend_from_slice(&buf[..size]);
    }
    Ok(String::from_utf8(data)?)
}

fn accept(listener: UnixListener, tx: mpsc::Sender<(String, Reply)>) -> io::Result<()> {
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(_) if tx.is_closed() => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if same_user(&stream).is_err() || stream.set_write_timeout(Some(CLIENT_WAIT)).is_err() {
            continue;
        }
        let Ok(line) = read(&mut stream) else {
            continue;
        };
        let stop = line == "stop";
        let (reply, rx) = oneshot::channel();
        if tx.blocking_send((line, reply)).is_err() {
            break;
        }
        let Ok(response) = rx.blocking_recv() else {
            break;
        };
        let _ = stream.write_all(response.to_string().as_bytes());
        if stop && response.get("ok").is_some() {
            break;
        }
    }
    Ok(())
}

pub(crate) struct Endpoint {
    listener: UnixListener,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
    stop: Option<Reply>,
}

impl Endpoint {
    pub fn bind(dir: &Path, profile: &str) -> Result<Self> {
        let listener = UnixListener::bind_addr(&address(dir, profile)?)
            .map_err(|e| format!("cannot serve profile {profile} in {}: {e}", dir.display()))?;
        Ok(Self {
            listener,
            worker: None,
            stop: None,
        })
    }

    pub async fn serve(&mut self, host: &mut Host, signal: impl Future<Output = ()>) -> Result<()> {
        let (tx, mut requests) = mpsc::channel(1);
        let listener = self.listener.try_clone()?;
        self.worker = Some(
            thread::Builder::new()
                .name("local-control".into())
                .spawn(move || accept(listener, tx))?,
        );
        tokio::pin!(signal);
        loop {
            let (line, reply) = tokio::select! {
                biased;
                _=&mut signal=>return Ok(()),
                req=requests.recv()=>req.ok_or("local control channel closed")?,
            };
            if line == "stop" {
                if let Err(error) = host.prepare_planned_stop().await {
                    let _ = reply.send(rejection(error.as_ref()));
                    continue;
                }
                self.stop = Some(reply);
                return Ok(());
            }
            // Never interrupt a transaction. Losing the management client
            // cannot cancel a half-published replacement.
            let response = match host.command(&line).await {
                Ok(value) => json!({"ok":value}),
                Err(e) => rejection(e.as_ref()),
            };
            let _ = reply.send(response);
        }
    }

    pub fn finish(self, shutdown: &Result<()>, status: Value) -> Result<()> {
        if let Some(reply) = self.stop {
            let _ = reply.send(match shutdown {
                Ok(()) => json!({"ok":status}),
                Err(e) => rejection(e.as_ref()),
            });
        }
        if let Some(worker) = self.worker {
            // SAFETY: stop accepting on this still-owned descriptor. This
            // wakes the clone on SIGINT/TERM without polling the runtime.
            unsafe {
                libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR);
            }
            worker
                .join()
                .map_err(|_| "local control reader panicked")??;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(bytes: &'static [u8]) -> Result<Value> {
        let (client, mut server) = UnixStream::pair()?;
        let line = "retire pool activation";
        let host = thread::spawn(move || {
            assert_eq!(read(&mut server).unwrap(), line);
            server.write_all(bytes).unwrap();
        });
        let result = exchange(client, line);
        host.join().unwrap();
        result
    }

    #[test]
    fn lost_update_reply_never_requests_a_replay() -> Result<()> {
        for line in ["load b", "load b --if-plan token", "remove greeting"] {
            let (client, mut server) = UnixStream::pair()?;
            let host = thread::spawn(move || {
                // Consume exactly one submitted command and lose its reply.
                let mut request = String::new();
                server.read_to_string(&mut request).unwrap();
                assert_eq!(request, line);
            });
            let error = exchange(client, line).unwrap_err();
            host.join().unwrap();
            assert_eq!(error_code(error.as_ref()), Some("outcome_unknown"));
        }
        Ok(())
    }

    #[test]
    fn control_requires_one_complete_receipt_after_submission() {
        assert_eq!(reply(br#"{"ok":null}"#).unwrap(), Value::Null);
        assert_eq!(
            reply(br#"{"ok":{"active":2}}"#).unwrap(),
            json!({"active":2})
        );
        assert_eq!(
            reply(br#"{"error":"affinity: Stale"}"#)
                .unwrap_err()
                .to_string(),
            "affinity: Stale"
        );
        for data in [
            b"".as_slice(),
            br#"{"ok":"#,
            br#"{"error":42}"#,
            br#"{"ok":true,"error":"rejected"}"#,
            br#"{"ok":true}{}"#,
        ] {
            let error = reply(data).unwrap_err();
            assert_eq!(error_code(error.as_ref()), Some("outcome_unknown"));
            assert_eq!(
                error.to_string(),
                "control command outcome unknown: missing or invalid reply"
            );
        }
        let err = reply(br#"{"error":"stale_plan"}"#).unwrap_err();
        assert_eq!(error_code(err.as_ref()), None);
        let err = reply(br#"{"rejected":{"code":"stale_plan","message":"recheck"}}"#).unwrap_err();
        assert_eq!(error_code(err.as_ref()), Some("stale_plan"));
    }
}
