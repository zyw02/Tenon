//! Synchronous, deadline-bound HTTPS, run only in a ctx task. The HTTP
//! framing and TLS validation belong to maintained libraries.
use super::selection::{Cluster, SERVICE_LABEL, Settings, complete};
use k8s_openapi::{List, api::discovery::v1::EndpointSlice};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use plugin_sdk::{prelude::Result, routing::NodeRecord};
use rustls::{
    ClientConfig, RootCertStore,
    client::UnbufferedClientConnection,
    pki_types::{ServerName, UnixTime},
    time_provider::TimeProvider,
    unbuffered::ConnectionState,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufRead, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const PAGE: u32 = 32;
const MAX_SLICES: usize = 256;
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CA_BYTES: u64 = 128 * 1024;
const MAX_TOKEN_BYTES: u64 = 64 * 1024;

pub(crate) fn check_endpoint(uri: &str) -> Result<SocketAddr> {
    let address = uri
        .strip_prefix("https://")
        .map(|s| s.strip_suffix('/').unwrap_or(s))
        .filter(|s| !s.contains('%'))
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|s| s.port() != 0 && !s.ip().is_unspecified() && !s.ip().is_multicast())
        .ok_or("expected HTTPS Kubernetes API origin with explicit IP and port")?;
    Ok(address)
}

fn regular(path: &Path, bound: u64) -> Result<()> {
    if !path.is_absolute() {
        return Err("Kubernetes credential paths must be absolute".into());
    }
    let info = fs::metadata(path).map_err(|_| "could not open mounted Kubernetes credentials")?;
    if !info.is_file() || !(1..=bound).contains(&info.len()) {
        return Err("invalid mounted Kubernetes credential file".into());
    }
    Ok(())
}

pub(crate) struct Endpoint {
    authority: String,
    address: SocketAddr,
    name: ServerName<'static>,
    ca_file: PathBuf,
    token_file: PathBuf,
}

pub(crate) fn endpoint(settings: &Settings) -> Result<Endpoint> {
    let (origin, name, ca_file, token_file) = match &settings.cluster {
        Cluster::InCluster => {
            let ip = std::env::var("KUBERNETES_SERVICE_HOST")
                .ok()
                .and_then(|s| s.parse::<IpAddr>().ok())
                .ok_or("missing Kubernetes service host")?;
            let port = std::env::var("KUBERNETES_SERVICE_PORT_HTTPS")
                .or_else(|_| std::env::var("KUBERNETES_SERVICE_PORT"))
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or("missing Kubernetes service port")?;
            let root = Path::new("/var/run/secrets/kubernetes.io/serviceaccount");
            (
                format!("https://{}", SocketAddr::new(ip, port)),
                None,
                root.join("ca.crt"),
                root.join("token"),
            )
        }
        Cluster::Explicit {
            server,
            server_name,
            ca_file,
            token_file,
        } => (
            server.clone(),
            server_name.clone(),
            ca_file.clone(),
            token_file.clone(),
        ),
    };
    let address = check_endpoint(&origin)?;
    let authority = address.to_string();
    regular(&ca_file, MAX_CA_BYTES)?;
    regular(&token_file, MAX_TOKEN_BYTES)?;
    let name = ServerName::try_from(name.unwrap_or_else(|| address.ip().to_string()))
        .map_err(|_| "invalid API name")?;
    Ok(Endpoint {
        authority,
        address,
        name,
        ca_file,
        token_file,
    })
}

fn read_file(path: &Path, bound: u64) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    fs::File::open(path)
        .map_err(|_| "could not open mounted Kubernetes file")?
        .take(bound + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "could not read mounted Kubernetes file")?;
    if !(1..=bound).contains(&(bytes.len() as u64)) {
        return Err("invalid mounted Kubernetes file size".into());
    }
    Ok(bytes)
}

struct Budget<'a> {
    deadline: Instant,
    cancelled: &'a dyn Fn() -> bool,
}

impl Budget<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero() && !(self.cancelled)())
            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
    }
}

// Check the original deadline before *each* operation. Slow partial replies
// must never restart the timeout or keep a retired activation alive forever.
struct Socket<'a> {
    stream: TcpStream,
    budget: &'a Budget<'a>,
}
impl Read for Socket<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(self.budget.remaining()?))?;
        self.stream.read(out)
    }
}
impl Write for Socket<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(self.budget.remaining()?))?;
        self.stream.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

// The SDK unloads images on shared worker threads. The no_std build of
// rustls avoids a process-local session cache. It still performs the full
// handshake, certificate-chain validation and server-name check itself.
#[derive(Debug)]
struct Clock;

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(UnixTime::since_unix_epoch)
    }
}

struct Https<'a> {
    socket: Socket<'a>,
    conn: UnbufferedClientConnection,
    request: Option<Vec<u8>>,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    pending: io::Cursor<Vec<u8>>,
    len: usize,
    encoded: usize,
}

impl<'a> Https<'a> {
    fn new(socket: Socket<'a>, conn: UnbufferedClientConnection, request: Vec<u8>) -> Self {
        Self {
            socket,
            conn,
            request: Some(request),
            incoming: vec![0; 128 * 1024],
            outgoing: vec![0; 128 * 1024],
            pending: io::Cursor::default(),
            len: 0,
            encoded: 0,
        }
    }

    fn fill(&mut self) -> io::Result<()> {
        use ConnectionState::*;
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let unavailable = || io::Error::from(io::ErrorKind::UnexpectedEof);
        loop {
            self.socket.budget.remaining()?;
            let status = self
                .conn
                .process_tls_records(&mut self.incoming[..self.len]);
            let mut consumed = status.discard;
            let mut more = false;
            match status.state.map_err(|_| invalid())? {
                EncodeTlsData(mut data) => {
                    self.encoded += data
                        .encode(&mut self.outgoing[self.encoded..])
                        .map_err(|_| invalid())?;
                }
                TransmitTlsData(data) => {
                    self.socket.write_all(&self.outgoing[..self.encoded])?;
                    self.encoded = 0;
                    data.done();
                }
                BlockedHandshake => more = true,
                WriteTraffic(mut w) => {
                    if let Some(request) = self.request.take() {
                        let n = w
                            .encrypt(&request, &mut self.outgoing)
                            .map_err(|_| invalid())?;
                        self.socket.write_all(&self.outgoing[..n])?;
                    }
                    more = true;
                }
                ReadTraffic(mut r) if self.request.is_none() => {
                    let record = r
                        .next_record()
                        .ok_or_else(invalid)?
                        .map_err(|_| invalid())?;
                    consumed += record.discard;
                    self.pending = io::Cursor::new(record.payload.to_vec());
                }
                PeerClosed | Closed => return Err(unavailable()),
                _ => return Err(invalid()),
            }
            self.incoming.copy_within(consumed..self.len, 0);
            self.len -= consumed;
            if self.pending.position() < self.pending.get_ref().len() as u64 {
                return Ok(());
            }
            if more {
                if self.len == self.incoming.len() {
                    return Err(invalid());
                }
                let n = self.socket.read(&mut self.incoming[self.len..])?;
                if n == 0 {
                    return Err(unavailable());
                }
                self.len += n;
            }
        }
    }
}

impl Read for Https<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if !out.is_empty() && self.pending.position() == self.pending.get_ref().len() as u64 {
            self.fill()?;
        }
        self.pending.read(out)
    }
}

// The Kubernetes API returns a length or chunked body. Never treat EOF as
// proof that a page was complete. Follow no redirect and accept no encoding.
pub(crate) fn response(stream: impl Read) -> Result<Vec<u8>> {
    const MAX_HEAD: u64 = 64 * 1024;
    let mut reader = io::BufReader::new(stream.take((MAX_PAGE_BYTES * 2) as u64));
    let mut input = Vec::new();
    let mut head = reader.by_ref().take(MAX_HEAD);
    while !input.ends_with(b"\r\n\r\n") {
        let n = head
            .read_until(b'\n', &mut input)
            .map_err(|_| "Kubernetes API read failed")?;
        if n == 0 {
            return Err("invalid or oversized Kubernetes API response".into());
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 128];
    let mut reply = httparse::Response::new(&mut headers);
    if !reply
        .parse(&input)
        .map_err(|_| "invalid API headers")?
        .is_complete()
    {
        return Err("incomplete API headers".into());
    }
    if reply.code != Some(200) {
        return Err(format!(
            "Kubernetes EndpointSlice list returned HTTP {}",
            reply.code.unwrap_or(0)
        )
        .into());
    }
    let mut chunked = false;
    let mut length = None;
    for header in reply.headers.iter() {
        if header.name.eq_ignore_ascii_case("Content-Length") {
            let n = std::str::from_utf8(header.value)
                .ok()
                .filter(|text| text.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|text| text.parse::<usize>().ok())
                .filter(|n| (1..=MAX_PAGE_BYTES).contains(n))
                .ok_or("invalid API content length")?;
            if chunked || length.replace(n).is_some() {
                return Err("ambiguous API length".into());
            }
        }
        if header.name.eq_ignore_ascii_case("Transfer-Encoding") {
            if chunked || length.is_some() || !header.value.eq_ignore_ascii_case(b"chunked") {
                return Err("invalid API transfer encoding".into());
            }
            chunked = true;
        }
        if header.name.eq_ignore_ascii_case("Content-Encoding") {
            return Err("encoded API response".into());
        }
    }
    if let Some(n) = length {
        let mut page = vec![0; n];
        reader
            .read_exact(&mut page)
            .map_err(|_| "incomplete API page")?;
        return Ok(page);
    }
    if !chunked {
        return Err("unframed Kubernetes API response".into());
    }
    let mut page = Vec::new();
    let mut body = chunked_transfer::Decoder::new(reader);
    body.by_ref()
        .take((MAX_PAGE_BYTES + 1) as u64)
        .read_to_end(&mut page)
        .map_err(|_| "invalid API chunks")?;
    if page.len() > MAX_PAGE_BYTES || body.remaining_chunks_size().is_some() {
        return Err("incomplete or oversized API page".into());
    }
    Ok(page)
}
impl Endpoint {
    fn get(&self, path: &str, budget: &Budget<'_>) -> Result<Vec<u8>> {
        // Reload the projected files on every request, including after token rotation.
        let mut roots = RootCertStore::empty();
        for cert in pem::parse_many(read_file(&self.ca_file, MAX_CA_BYTES)?)
            .map_err(|_| "invalid Kubernetes CA PEM")?
        {
            if cert.tag() != "CERTIFICATE" {
                return Err("invalid Kubernetes CA certificate bundle".into());
            }
            roots
                .add(cert.into_contents().into())
                .map_err(|_| "invalid Kubernetes CA")?;
        }
        if roots.is_empty() {
            return Err("empty Kubernetes CA".into());
        }
        // Use the same rustls provider as the native Bridge links.
        #[allow(deprecated)]
        let config = ClientConfig::builder_with_details(
            rustls::crypto::ring::default_provider().into(),
            std::sync::Arc::new(Clock),
        )
        .with_safe_default_protocol_versions()
        .map_err(|_| "invalid TLS versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let conn = UnbufferedClientConnection::new(config.into(), self.name.clone())
            .map_err(|_| "Kubernetes API TLS configuration failed")?;
        let socket = Socket {
            stream: TcpStream::connect_timeout(
                &self.address,
                budget.remaining().map_err(|_| "read deadline exceeded")?,
            )
            .map_err(|_| "Kubernetes API connection failed")?,
            budget,
        };
        let token = read_file(&self.token_file, MAX_TOKEN_BYTES)?;
        let token = std::str::from_utf8(&token)
            .map_err(|_| "invalid Kubernetes token")?
            .trim();
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("invalid Kubernetes token".into());
        }
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
            self.authority
        );
        response(Https::new(socket, conn, request.into_bytes()))
    }
}

pub(crate) fn list(
    settings: &Settings,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<NodeRecord>> {
    let api = endpoint(settings)?;
    let budget = Budget {
        deadline,
        cancelled,
    };
    let selector = format!("{SERVICE_LABEL}={}", settings.service);
    let path = format!(
        "/apis/discovery.k8s.io/v1/namespaces/{}/endpointslices?limit={PAGE}&labelSelector={}",
        settings.namespace,
        utf8_percent_encode(&selector, NON_ALPHANUMERIC)
    );
    collect(settings, |token| {
        let query = match token {
            Some(value) => format!(
                "{path}&continue={}",
                utf8_percent_encode(value, NON_ALPHANUMERIC)
            ),
            None => path.clone(),
        };
        api.get(&query, &budget)
    })
}

pub(crate) fn collect(
    settings: &Settings,
    mut get: impl FnMut(Option<&str>) -> Result<Vec<u8>>,
) -> Result<Vec<NodeRecord>> {
    let mut nodes = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut count = 0;
    let mut resource_version = None;
    let mut continuation: Option<String> = None;
    for _ in 0..=MAX_SLICES {
        let bytes = get(continuation.as_deref())?;
        let page: List<EndpointSlice> = serde_json::from_slice(&bytes)
            .map_err(|_| "invalid Kubernetes EndpointSlice list page")?;

        let page_version = page
            .metadata
            .resource_version
            .filter(|version| !version.is_empty() && version.len() <= 256)
            .ok_or("missing Kubernetes EndpointSlice list resource version")?;
        match &resource_version {
            Some(version) if version != &page_version => {
                return Err("inconsistent Kubernetes EndpointSlice list resource version".into());
            }
            Some(_) => {}
            None => resource_version = Some(page_version),
        }
        count += page.items.len();
        if count > MAX_SLICES || page.items.len() > PAGE as usize {
            return Err("too many Kubernetes EndpointSlices".into());
        }
        for slice in page.items {
            settings.merge(slice, &mut nodes)?;
        }
        match page.metadata.continue_.filter(|token| !token.is_empty()) {
            None => return complete(nodes),
            Some(token) if token.len() <= 8192 && seen.insert(token.clone()) => {
                continuation = Some(token);
            }
            Some(_) => return Err("invalid Kubernetes EndpointSlice continuation".into()),
        }
    }
    Err("too many Kubernetes EndpointSlice pages".into())
}
