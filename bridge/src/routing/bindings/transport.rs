//! One deadline per store operation, including all reads and conditional
//! writes. Run only in a managed blocking task. An interrupted POST is never
//! replayed: after an uncertain commit the caller must check binding state.
use crate::Result;
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_HEAD: u64 = 32 * 1024;
const MAX_PEM: u64 = 128 * 1024;

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub endpoint: String,
    pub server_name: Option<String>,
    pub ca_file: PathBuf,
    pub certificate_file: PathBuf,
    pub key_file: PathBuf,
    pub prefix: String,
    pub cluster_id: String,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
}

fn default_timeout() -> u64 {
    1500
}

impl Config {
    fn target(&self) -> Result<(SocketAddr, ServerName<'static>)> {
        // Connect to a fixed IP (often a service VIP), without an unbounded
        // DNS lookup. The optional name is used for TLS certificate checks.
        let addr = self
            .endpoint
            .strip_prefix("https://")
            .map(|s| s.strip_suffix('/').unwrap_or(s))
            .filter(|s| !s.contains('%'))
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .filter(|a| a.port() != 0 && !a.ip().is_unspecified() && !a.ip().is_multicast())
            .ok_or("expected an HTTPS etcd endpoint with explicit IP and port")?;
        let name = match &self.server_name {
            Some(s) => ServerName::try_from(s.clone()).map_err(|_| "invalid etcd TLS name")?,
            None => ServerName::from(addr.ip()),
        };
        Ok((addr, name))
    }

    pub fn validate(&self) -> Result<()> {
        self.target()?;
        if ![&self.ca_file, &self.certificate_file, &self.key_file]
            .iter()
            .all(|p| p.is_absolute() && p.file_name().is_some())
        {
            return Err("absolute etcd credential paths required".into());
        }
        if !self.prefix.starts_with('/')
            || self.prefix.len() > 256
            || self.prefix[1..].split('/').any(|part| {
                matches!(part, "" | "." | "..")
                    || !part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
            })
        {
            return Err("invalid etcd binding prefix".into());
        }
        if !(1..=60_000).contains(&self.timeout_ms)
            || !self
                .cluster_id
                .parse::<u64>()
                .is_ok_and(|v| v != 0 && v.to_string() == self.cluster_id)
        {
            return Err("invalid etcd timeout or cluster id".into());
        }
        Ok(())
    }
}

fn credential(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() || !(1..=MAX_PEM).contains(&meta.len()) {
        return Err("invalid etcd credential file".into());
    }
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(MAX_PEM + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_PEM {
        return Err("oversized etcd credential file".into());
    }
    Ok(data)
}

fn tls(config: &Config) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(&credential(&config.ca_file)?) {
        roots.add(cert.map_err(|_| "invalid etcd CA bundle")?)?;
    }
    if roots.is_empty() {
        return Err("missing etcd CA".into());
    }
    let chain = CertificateDer::pem_slice_iter(&credential(&config.certificate_file)?)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| "invalid etcd client certificate")?;
    let key = PrivateKeyDer::from_pem_slice(&credential(&config.key_file)?)
        .map_err(|_| "invalid etcd client key")?;
    #[allow(
        deprecated,
        reason = "same fallback as Bridge TLS when the host has no configured provider"
    )]
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_client_auth_cert(chain, key)?)
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

// rustls may perform multiple short reads/writes in a single method. Apply
// the remaining budget at the underlying socket, including the handshake.
struct Socket(TcpStream, Instant);
impl Read for Socket {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.set_read_timeout(Some(remaining(self.1)?))?;
        self.0.read(bytes)
    }
}
impl Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.set_write_timeout(Some(remaining(self.1)?))?;
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub struct Client {
    addr: SocketAddr,
    name: ServerName<'static>,
    tls: Arc<ClientConfig>,
    deadline: Instant,
}

impl Client {
    pub fn new(config: &Config, deadline: Instant) -> Result<Self> {
        remaining(deadline)?;
        config.validate()?;
        let (addr, name) = config.target()?;
        let tls = Arc::new(tls(config)?);
        remaining(deadline)?;
        Ok(Self {
            addr,
            name,
            tls,
            deadline,
        })
    }

    pub fn post(&self, path: &str, payload: &Value) -> Result<Value> {
        if !matches!(path, "/v3/kv/range" | "/v3/kv/txn") {
            return Err("invalid etcd method".into());
        }
        let body = serde_json::to_vec(payload)?;
        if body.len() > MAX_BODY {
            return Err("oversized etcd request".into());
        }
        let conn = ClientConnection::new(self.tls.clone(), self.name.clone())?;
        let sock = TcpStream::connect_timeout(&self.addr, remaining(self.deadline)?)?;
        let mut stream = StreamOwned::new(conn, Socket(sock, self.deadline));
        let header = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.addr,
            body.len()
        );
        stream.write_all(header.as_bytes())?;
        stream.write_all(&body)?;
        stream.flush()?;
        let result = response(stream)?;
        remaining(self.deadline)?;
        Ok(result)
    }
}

// Require a complete, unambiguous HTTP frame. Never include payloads or
// remote error messages in diagnostics.
fn response(stream: impl Read) -> Result<Value> {
    let mut reader = io::BufReader::new(stream.take(2 * MAX_BODY as u64));
    let mut head = Vec::new();
    let mut limit = reader.by_ref().take(MAX_HEAD);
    while !head.ends_with(b"\r\n\r\n") {
        if limit.read_until(b'\n', &mut head)? == 0 {
            return Err("incomplete etcd response headers".into());
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut reply = httparse::Response::new(&mut headers);
    if !reply.parse(&head)?.is_complete() || reply.code != Some(200) {
        return Err("etcd did not return HTTP 200".into());
    }
    let mut length = None;
    let mut chunked = false;
    for field in reply.headers.iter() {
        if field.name.eq_ignore_ascii_case("Content-Length") {
            let n = std::str::from_utf8(field.value)
                .ok()
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|n| (1..=MAX_BODY).contains(n))
                .ok_or("invalid etcd body size")?;
            if chunked || length.replace(n).is_some() {
                return Err("ambiguous etcd response framing".into());
            }
        } else if field.name.eq_ignore_ascii_case("Transfer-Encoding") {
            if length.is_some() || chunked || !field.value.eq_ignore_ascii_case(b"chunked") {
                return Err("invalid etcd transfer encoding".into());
            }
            chunked = true;
        } else if field.name.eq_ignore_ascii_case("Content-Encoding") {
            return Err("unexpected etcd content encoding".into());
        }
    }
    let mut bytes = Vec::new();
    if let Some(n) = length {
        bytes.resize(n, 0);
        reader.read_exact(&mut bytes)?;
    } else if chunked {
        let mut chunks = chunked_transfer::Decoder::new(reader);
        chunks
            .by_ref()
            .take(MAX_BODY as u64 + 1)
            .read_to_end(&mut bytes)?;
        if chunks.remaining_chunks_size().is_some() || bytes.len() > MAX_BODY {
            return Err("incomplete or oversized etcd response".into());
        }
    } else {
        return Err("unframed etcd response".into());
    }
    let result: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid etcd response")?;
    if !result.is_object() || result.get("error").is_some() || result.get("code").is_some() {
        return Err("etcd rejected the operation".into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_store_identity_and_transport_before_activation() -> Result<()> {
        let doc = json!({
            "endpoint":"https://[::1]:2379",
            "ca_file":"/etc/bindings/ca.pem", "certificate_file":"/etc/bindings/client.pem",
            "key_file":"/etc/bindings/key.pem", "cluster_id":"13083430910100337901",
            "prefix":"/org/example-v1"
        });
        let config: Config = serde_json::from_value(doc.clone())?;
        config.validate()?;
        assert_eq!(config.timeout_ms, 1500);
        assert!(Client::new(&config, Instant::now()).is_err());
        for (field, value) in [
            ("endpoint", json!("http://127.0.0.1:2379")),
            ("endpoint", json!("https://127.0.0.1:2379/extra")),
            ("endpoint", json!("https://127.0.0.1:0")),
            ("key_file", json!("relative.pem")),
            ("server_name", json!("not a host")),
            ("cluster_id", json!("0")),
            ("cluster_id", json!("+1")),
            ("prefix", json!("/")),
            ("prefix", json!("/shared/../scope")),
            ("prefix", json!("/shared/")),
            ("timeout_ms", json!(0)),
        ] {
            let mut changed = doc.clone();
            changed[field] = value;
            assert!(
                serde_json::from_value::<Config>(changed)?
                    .validate()
                    .is_err(),
                "{field}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_accept_complete_framed_gateway_responses() -> Result<()> {
        fn read(raw: &str) -> Result<Value> {
            response(raw.as_bytes())
        }
        for frame in [
            "Content-Length: 2\r\n\r\n{}",
            "Transfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        ] {
            assert_eq!(read(&format!("HTTP/1.1 200 OK\r\n{frame}"))?, json!({}));
        }
        for frame in [
            "Content-Length: 3\r\n\r\n{}",
            "Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
            "Content-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n{}",
            "Transfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n",
            "Transfer-Encoding: chunked\r\n\r\n8\r\n{}",
            "Content-Encoding: gzip\r\nContent-Length: 2\r\n\r\n{}",
            "Content-Type: application/json\r\n\r\n{}",
            "Content-Length: 12\r\n\r\n{\"code\":123}",
        ] {
            assert!(read(&format!("HTTP/1.1 200 OK\r\n{frame}")).is_err());
        }
        assert!(read("HTTP/1.1 307 Redirect\r\nContent-Length: 2\r\n\r\n{}").is_err());
        Ok(())
    }
}
