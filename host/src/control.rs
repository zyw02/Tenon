//! Local operator channel for an explicitly managed process. It is independent
//! of all plugin traffic. Only the host's existing command handler mutates state.
use plugin_host::Result;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::{
            fs::MetadataExt,
            net::{SocketAddr, UnixStream},
        },
    },
    path::Path,
    time::Duration,
};

mod server;
mod transport;
pub(crate) use server::Endpoint;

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

fn same_user(conn: &impl AsRawFd) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, thread};

    fn reply(bytes: &'static [u8]) -> Result<Value> {
        let (client, mut server) = UnixStream::pair()?;
        let line = "retire pool activation";
        let host = thread::spawn(move || {
            let mut request = String::new();
            server.read_to_string(&mut request).unwrap();
            assert_eq!(request, line);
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
