//! A stream is usable only after external authentication. The supplied
//! transports check a local OS credential or a CA chain plus a pinned leaf.
pub mod messages;
use super::*;
use crate::link::Port;
use kernel::ComponentError;
use std::{
    error::Error,
    fmt,
    future::Future,
    hash::{BuildHasher, RandomState},
    time::Duration,
};
use tokio::{
    task::JoinHandle,
    time::{sleep, timeout},
};

/// Classification of an outbound Bridge handshake or connection failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DialFailureKind {
    Transport,
    Authentication,
    Protocol,
}

impl DialFailureKind {
    /// Classify an error returned by a Bridge transport operation.
    pub fn classify(error: &(dyn Error + 'static)) -> Self {
        error
            .downcast_ref::<HandshakeError>()
            .map_or(Self::Transport, |error| error.kind)
    }

    pub(crate) fn handshake(self, cause: impl Into<ComponentError>) -> ComponentError {
        Box::new(HandshakeError {
            kind: self,
            cause: cause.into(),
        })
    }
}

#[derive(Debug)]
struct HandshakeError {
    kind: DialFailureKind,
    cause: ComponentError,
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.cause, f)
    }
}

impl Error for HandshakeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Host-side policy for redialing a transport. Calls are never replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    backoff: Option<(Duration, Duration)>,
}

impl ReconnectPolicy {
    /// One attempt for the current enabled activation. The supervisor
    /// completes when that attempt fails or its connection closes.
    pub const ONCE: Self = Self { backoff: None };

    /// Retry transport failures with a doubling cap and jitter between
    /// half and all of each cap. Authentication and protocol rejections
    /// are probed every 30–35 seconds. An activation change resets the wait.
    /// A link alive for one heartbeat resets the transport cap.
    pub fn persistent(initial_cap: Duration, maximum_cap: Duration) -> Result<Self> {
        if !(Duration::from_millis(2)..=Duration::from_secs(86_400)).contains(&initial_cap)
            || !(initial_cap..=Duration::from_secs(86_400)).contains(&maximum_cap)
        {
            return Err("invalid reconnect backoff bounds".into());
        }
        Ok(Self {
            backoff: Some((initial_cap, maximum_cap)),
        })
    }
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            backoff: Some((Duration::from_millis(100), Duration::from_secs(5))),
        }
    }
}

struct Backoff {
    initial_cap: Duration,
    maximum_cap: Duration,
    cap: Duration,
    salt: RandomState,
    sample: u64,
}

impl Backoff {
    fn new((initial_cap, maximum_cap): (Duration, Duration)) -> Self {
        Self {
            initial_cap,
            maximum_cap,
            cap: initial_cap,
            salt: RandomState::new(),
            sample: 0,
        }
    }

    fn reset(&mut self) {
        self.cap = self.initial_cap;
    }

    fn next_delay(&mut self, failure: Option<DialFailureKind>) -> Duration {
        let (floor, ceiling) = match failure {
            Some(DialFailureKind::Authentication | DialFailureKind::Protocol) => {
                (Duration::from_secs(30), Duration::from_secs(35))
            }
            _ => {
                let cap = self.cap;
                self.cap = (self.cap * 2).min(self.maximum_cap);
                (cap / 2, cap)
            }
        };
        // All delay bounds fit in u64 nanoseconds.
        let floor = floor.as_nanos() as u64;
        let ceiling = ceiling.as_nanos() as u64;
        let delay = floor + self.salt.hash_one(self.sample) % (ceiling - floor + 1);
        self.sample = self.sample.wrapping_add(1);
        Duration::from_nanos(delay)
    }
}

#[must_use = "keep the supervisor alive while links are needed"]
pub struct Supervisor {
    stop: CancellationToken,
    task: Option<JoinHandle<Result<()>>>,
}
impl Supervisor {
    pub fn start<F: Future<Output = Result<()>> + Send + 'static>(
        make: impl FnOnce(CancellationToken) -> F,
    ) -> Self {
        let stop = CancellationToken::new();
        let task = tokio::spawn(make(stop.clone()));
        Self {
            stop,
            task: Some(task),
        }
    }
    pub async fn close(mut self) -> Result<()> {
        self.stop.cancel();
        self.task.take().expect("owned supervisor").await?
    }
    pub async fn wait(mut self) -> Result<()> {
        self.task.take().expect("owned supervisor").await?
    }
}
impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop.cancel()
    }
}
async fn maintain(link: Connection, shutdown: &CancellationToken) -> Result<()> {
    let finish = link.finish.clone();
    let wait = link.wait();
    tokio::pin!(wait);
    tokio::select! {
        result=&mut wait=>result,
        _=shutdown.cancelled()=>{finish.cancel();wait.await}
    }
}

#[cfg(unix)]
fn verify_local_uid(stream: &tokio::net::UnixStream, expected_uid: u32) -> Result<()> {
    if stream.peer_cred()?.uid() != expected_uid {
        return Err(DialFailureKind::Authentication.handshake("unexpected local process owner"));
    }
    Ok(())
}

/// Serving a link must not prevent accepting a replacement. Limit incomplete
/// handshakes separately from the configured number of active peer slots.
#[cfg(any(unix, feature = "tls"))]
pub(crate) async fn serve_listener<S, Addr, A, F>(
    stop: CancellationToken,
    bound: usize,
    accept: impl Fn() -> A,
    attach: impl Fn(S) -> F,
) -> Result<()>
where
    A: Future<Output = std::io::Result<(S, Addr)>>,
    F: Future<Output = Result<Connection>> + Send + 'static,
{
    let mut jobs = tokio::task::JoinSet::new();
    loop {
        tokio::select! {biased;
            _=stop.cancelled()=>break,
            Some(outcome)=jobs.join_next(),if !jobs.is_empty()=>{outcome?;}
            accepted=accept(),if jobs.len()<bound=>{
                let (stream,_)=accepted?;
                let handshake=attach(stream);
                let stop=stop.clone();
                jobs.spawn(async move{
                    // Only an authenticated hello can displace a live session.
                    tokio::select! {
                        _=stop.cancelled()=>{},
                        result=handshake=>{
                            if let Ok(link)=result { let _=maintain(link,&stop).await; }
                        }
                    }
                });
            }
        }
    }
    while let Some(result) = jobs.join_next().await {
        result?;
    }
    Ok(())
}

impl Node {
    fn is_dial_port_current(&self, port: &Arc<Port>) -> bool {
        self.0
            .port(&port.policy.id)
            .is_ok_and(|current| Arc::ptr_eq(&current, port))
    }

    /// Manual TLS and WSS opens share the managed dialers' budget. Keep
    /// their wait bounded even when every slot is occupied.
    #[cfg(feature = "tls")]
    async fn connect_once(
        &self,
        port: &Arc<Port>,
        activation: u64,
        attempt: impl Future<Output = Result<Connection>>,
    ) -> Result<Connection> {
        let mut control = port.watch();
        tokio::select! { biased;
            _=control.wait_for(|s|s.activation!=activation)=>Err("peer changed while dialing".into()),
            r=timeout(self.limits().handshake*3,async {
                let _slot = self.0.dial_slots.acquire().await?;
                if !self.is_dial_port_current(port) {
                    return Err("peer withdrawn while waiting to dial".into());
                }
                attempt.await
            })=>r?,
        }
    }

    pub(crate) fn reconnect<F: Future<Output = Result<Connection>> + Send + 'static>(
        &self,
        port: Arc<Port>,
        connect: impl Fn(Arc<Port>, u64) -> F + Send + Sync + 'static,
    ) -> Supervisor {
        let node = self.clone();
        Supervisor::start(move |stop| async move {
            let mut backoff = port.policy.reconnect.backoff.map(Backoff::new);
            let mut control = port.watch();
            let mut previous_activation = control.borrow().activation;
            loop {
                let activation = tokio::select! {biased;
                    _=stop.cancelled()=>return Ok(()),
                    active=control.wait_for(|s|!s.suspended)=>active?.activation,
                };
                // Queue outside the per-attempt handshake timer. Pausing or
                // stopping drops the queued ticket without starting I/O.
                let slot = tokio::select! {biased;
                    _=stop.cancelled()=>return Ok(()),
                    _=control.wait_for(|s|s.activation!=activation)=>continue,
                    slot=node.0.dial_slots.acquire()=>slot?,
                };
                if !node.is_dial_port_current(&port) {
                    return Ok(());
                }
                if previous_activation != activation {
                    previous_activation = activation;
                    if let Some(backoff) = &mut backoff {
                        backoff.reset();
                    }
                }
                let outcome = tokio::select! {biased;
                    _=stop.cancelled()=>return Ok(()),
                    _=control.wait_for(|s|s.activation!=activation)=>continue,
                    r=timeout(node.limits().handshake*3,async {connect(port.clone(),activation).await})=>r.map_err(Into::into).and_then(|v|v)
                };
                drop(slot);
                let (result, stable) = match outcome {
                    Ok(link) => {
                        let start = tokio::time::Instant::now();
                        let r = maintain(link, &stop).await;
                        (r, start.elapsed() >= node.limits().heartbeat)
                    }
                    Err(e) => (Err(e), false),
                };
                if stop.is_cancelled() {
                    return Ok(());
                }
                if control.borrow().activation != activation {
                    continue;
                }
                let failure = result.as_ref().err().map(|error| {
                    let kind = DialFailureKind::classify(error.as_ref());
                    port.failure_at(activation, error.to_string(), kind);
                    kind
                });
                let Some(backoff) = &mut backoff else {
                    return result;
                };
                if stable {
                    backoff.reset();
                }
                tokio::select! {biased;
                    _=stop.cancelled()=>return Ok(()),
                    _=control.wait_for(|s|s.activation!=activation)=>{},
                    _=sleep(backoff.next_delay(failure))=>{}
                }
            }
        })
    }
    #[cfg(unix)]
    pub async fn attach_local(
        &self,
        id: &str,
        stream: tokio::net::UnixStream,
        expected_uid: u32,
    ) -> Result<Connection> {
        verify_local_uid(&stream, expected_uid)?;
        self.attach_authenticated(id, stream).await
    }
    /// Use a private listener path. The owner is responsible for its permissions
    /// and unlinking it after shutdown. One trusted OS identity per listener.
    #[cfg(unix)]
    pub fn listen_local(
        &self,
        id: &str,
        listener: tokio::net::UnixListener,
        uid: u32,
    ) -> Result<Supervisor> {
        let node = self.clone();
        let id = self.0.port(id)?.policy.id.clone();
        let bound = 1 + node.limits().pending.min(32);
        Ok(Supervisor::start(move |stop| async move {
            serve_listener(
                stop,
                bound,
                || listener.accept(),
                |stream| {
                    let (node, id) = (node.clone(), id.clone());
                    async move {
                        let port = node.0.port(&id)?;
                        node.attach_local(&id, stream, uid)
                            .await
                            .inspect_err(|e| port.failure(e.to_string()))
                    }
                },
            )
            .await
        }))
    }
    #[cfg(unix)]
    pub fn dial_local(
        &self,
        id: &str,
        path: impl Into<std::path::PathBuf>,
        uid: u32,
    ) -> Result<Supervisor> {
        let path = path.into();
        self.dial_authenticated(id, move || {
            let path = path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path).await?;
                verify_local_uid(&stream, uid)?;
                Ok(stream)
            }
        })
    }

    /// Supervise an application transport for a fixed, locally approved peer.
    /// Each attempt must return a fresh stream authenticated as exactly `id`.
    /// The Bridge handshake cannot establish that identity on its own.
    /// A dropped attempt must release the transport and cancel pending work.
    /// The same dial budget, activation checks, timeout and reconnect policy
    /// apply as for the built-in dialers. Calls are never replayed.
    pub fn dial_authenticated<T, F>(
        &self,
        id: &str,
        open: impl Fn() -> F + Send + Sync + 'static,
    ) -> Result<Supervisor>
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let node = self.clone();
        let port = self
            .0
            .peers
            .get(id)
            .ok_or("unknown fixed bridge peer")?
            .clone();
        Ok(self.reconnect(port, move |port, activation| {
            let (node, attempt) = (node.clone(), open());
            async move {
                let stream = attempt.await?;
                node.attach_port_at(port, stream, Some(activation)).await
            }
        }))
    }
}

#[cfg(feature = "tls")]
pub use network::Tls;
#[cfg(feature = "websocket")]
pub(crate) mod websocket;
#[cfg(feature = "tls")]
mod network {
    use super::*;
    use std::io;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{
        TlsAcceptor, TlsConnector,
        rustls::{
            self, AlertDescription, ClientConfig, RootCertStore, ServerConfig,
            pki_types::{CertificateDer, PrivateKeyDer, ServerName},
            server::WebPkiClientVerifier,
        },
    };

    fn tls_handshake_failure(error: io::Error) -> ComponentError {
        use AlertDescription as Alert;
        use rustls::Error as TlsError;

        let kind = error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<TlsError>());
        match kind {
            Some(
                TlsError::InvalidCertificate(_)
                | TlsError::NoCertificatesPresented
                | TlsError::AlertReceived(
                    Alert::AccessDenied
                    | Alert::BadCertificate
                    | Alert::CertificateRequired
                    | Alert::CertificateRevoked
                    | Alert::CertificateExpired
                    | Alert::CertificateUnknown
                    | Alert::NoCertificate
                    | Alert::UnknownCA
                    | Alert::UnsupportedCertificate,
                ),
            ) => DialFailureKind::Authentication.handshake(error),
            Some(
                TlsError::NoApplicationProtocol
                | TlsError::PeerIncompatible(_)
                | TlsError::AlertReceived(Alert::NoApplicationProtocol | Alert::ProtocolVersion),
            ) => DialFailureKind::Protocol.handshake(error),
            _ => error.into(),
        }
    }

    // Both indexes belong to one copy-on-write snapshot. Check the exact
    // public DER bytes, including when multiple peers share a CA.
    #[derive(Clone, Default)]
    struct Pins {
        names: BTreeSet<Arc<str>>,
        by_leaf: BTreeMap<Arc<[u8]>, Arc<str>>,
    }

    /// Dedicated TLS 1.3 client and server configurations. Anonymous clients
    /// are never accepted. Every allowed leaf maps to a single node name.
    #[derive(Clone)]
    pub struct Tls {
        server: TlsAcceptor,
        client: TlsConnector,
        peers: Arc<Pins>,
        application_protocol: &'static [u8],
    }
    impl Tls {
        /// A DER trust anchor, a leaf-first DER certificate chain and a private
        /// key encoded as unencrypted PKCS#8, SEC1 or PKCS#1 DER.
        pub fn new(ca: Vec<u8>, chain: Vec<Vec<u8>>, key: Vec<u8>) -> Result<Self> {
            // Honor the host's rustls provider. For standalone small hosts
            // keep the optional TLS feature free of a native CMake dependency.
            #[allow(
                deprecated,
                reason = "ring fallback for hosts without a configured rustls provider"
            )]
            let provider = rustls::crypto::CryptoProvider::get_default()
                .cloned()
                .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
            let mut roots = RootCertStore::empty();
            roots.add(CertificateDer::from(ca))?;
            let roots = Arc::new(roots);
            let certs = chain
                .into_iter()
                .map(CertificateDer::from)
                .collect::<Vec<_>>();
            let key = PrivateKeyDer::try_from(key)?;
            let verifier =
                WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
                    .build()?;
            let mut server = ServerConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs.clone(), key.clone_key())?;
            let mut client = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(roots)
                .with_client_auth_cert(certs, key)?;
            server.alpn_protocols = vec![protocol::VERSION.as_bytes().to_vec()];
            client.alpn_protocols = server.alpn_protocols.clone();
            Ok(Self {
                server: TlsAcceptor::from(Arc::new(server)),
                client: TlsConnector::from(Arc::new(client)),
                peers: Default::default(),
                application_protocol: protocol::VERSION.as_bytes(),
            })
        }
        #[cfg(feature = "websocket")]
        pub(crate) fn for_websocket(&self) -> Self {
            let application_protocol = b"http/1.1";
            let mut server = self.server.config().as_ref().clone();
            server.alpn_protocols = vec![application_protocol.to_vec()];
            let mut client = self.client.config().as_ref().clone();
            client.alpn_protocols = server.alpn_protocols.clone();
            Self {
                server: TlsAcceptor::from(Arc::new(server)),
                client: TlsConnector::from(Arc::new(client)),
                peers: self.peers.clone(),
                application_protocol,
            }
        }
        #[cfg(feature = "routing")]
        pub(crate) fn without_peers(&self) -> Self {
            Self {
                peers: Default::default(),
                ..self.clone()
            }
        }
        pub fn trust(self, id: &str, leaf: Vec<u8>) -> Result<Self> {
            self.trust_pin(id, leaf.into())
        }
        pub(crate) fn trust_pin(mut self, id: &str, leaf: Arc<[u8]>) -> Result<Self> {
            if !valid(id)
                || leaf.is_empty()
                || self.peers.names.contains(id)
                || self.peers.by_leaf.contains_key(&leaf)
            {
                return Err("invalid or duplicate TLS peer".into());
            }
            let pins = Arc::make_mut(&mut self.peers);
            let id: Arc<str> = id.into();
            pins.names.insert(id.clone());
            pins.by_leaf.insert(leaf, id);
            Ok(self)
        }
        fn identify(
            &self,
            certs: Option<&[CertificateDer<'_>]>,
            protocol: Option<&[u8]>,
        ) -> Result<&str> {
            if protocol != Some(self.application_protocol) {
                return Err(
                    DialFailureKind::Protocol.handshake("unexpected TLS application protocol")
                );
            }
            let peer = certs.and_then(|v| v.first()).ok_or_else(|| {
                DialFailureKind::Authentication.handshake("peer certificate missing")
            })?;
            self.peers
                .by_leaf
                .get(peer.as_ref())
                .map(AsRef::as_ref)
                .ok_or_else(|| {
                    DialFailureKind::Authentication.handshake("unrecognized peer certificate")
                })
        }
        pub(crate) async fn accept(
            &self,
            stream: TcpStream,
            wait: Duration,
        ) -> Result<(&str, tokio_rustls::server::TlsStream<TcpStream>)> {
            stream.set_nodelay(true)?;
            let stream = timeout(wait, self.server.accept(stream))
                .await?
                .map_err(tls_handshake_failure)?;
            let session = stream.get_ref().1;
            let id = self.identify(session.peer_certificates(), session.alpn_protocol())?;
            Ok((id, stream))
        }
        pub(crate) async fn connect(
            &self,
            id: &str,
            addr: &str,
            server: &str,
            wait: Duration,
        ) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
            if !self.peers.names.contains(id) {
                return Err("missing peer certificate".into());
            }
            let name = ServerName::try_from(server.to_owned())?;
            let stream = timeout(wait, TcpStream::connect(addr)).await??;
            stream.set_nodelay(true)?;
            let stream = timeout(wait, self.client.connect(name, stream))
                .await?
                .map_err(tls_handshake_failure)?;
            let session = stream.get_ref().1;
            if self.identify(session.peer_certificates(), session.alpn_protocol())? != id {
                return Err(DialFailureKind::Authentication.handshake("wrong TLS peer"));
            }
            Ok(stream)
        }
    }
    impl Node {
        pub(super) fn tls_dial_peer(&self, id: &str, server: &str, tls: &Tls) -> Result<Arc<Port>> {
            let port = self.0.port(id)?;
            if !tls.peers.names.contains(port.policy.id.as_str()) {
                return Err("missing peer certificate".into());
            }
            ServerName::try_from(server.to_owned())?;
            Ok(port)
        }

        pub(super) fn tls_listener_bound(&self, tls: &Tls) -> Result<usize> {
            if tls.peers.names.is_empty()
                || tls.peers.names.iter().any(|id| self.0.port(id).is_err())
            {
                return Err("TLS pins need corresponding configured peers".into());
            }
            Ok(tls.peers.names.len() + self.limits().pending.min(32))
        }

        pub async fn accept_tls(&self, stream: TcpStream, tls: &Tls) -> Result<Connection> {
            let (id, stream) = tls.accept(stream, self.limits().handshake).await?;
            self.attach_authenticated(id, stream).await
        }
        pub async fn connect_tls(
            &self,
            id: &str,
            addr: &str,
            server: &str,
            tls: &Tls,
        ) -> Result<Connection> {
            let port = self.0.port(id)?;
            let activation = port.begin()?;
            self.connect_once(
                &port,
                activation,
                self.connect_tls_attempt(port.clone(), addr, server, tls, activation),
            )
            .await
        }
        pub(crate) async fn connect_tls_attempt(
            &self,
            port: Arc<Port>,
            addr: &str,
            server: &str,
            tls: &Tls,
            activation: u64,
        ) -> Result<Connection> {
            let stream = tls
                .connect(&port.policy.id, addr, server, self.limits().handshake)
                .await?;
            self.attach_port_at(port, stream, Some(activation)).await
        }
        pub fn dial_tls(
            &self,
            id: &str,
            addr: impl Into<String>,
            server: &str,
            tls: Tls,
        ) -> Result<Supervisor> {
            let port = self.tls_dial_peer(id, server, &tls)?;
            let addr = addr.into();
            let node = self.clone();
            let server = server.to_owned();
            Ok(self.reconnect(port, move |port, activation| {
                let (node, addr, server, tls) =
                    (node.clone(), addr.clone(), server.clone(), tls.clone());
                async move {
                    node.connect_tls_attempt(port, &addr, &server, &tls, activation)
                        .await
                }
            }))
        }
        pub fn listen_tls(&self, listener: TcpListener, tls: Tls) -> Result<Supervisor> {
            let bound = self.tls_listener_bound(&tls)?;
            let node = self.clone();
            Ok(Supervisor::start(move |stop| async move {
                serve_listener(
                    stop,
                    bound,
                    || listener.accept(),
                    |stream| {
                        let (node, tls) = (node.clone(), tls.clone());
                        async move { node.accept_tls(stream, &tls).await }
                    },
                )
                .await
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        sync::mpsc,
        time::{Instant, advance},
    };

    async fn node(id: &str, peer: &str, policy: ReconnectPolicy) -> Result<Node> {
        let mut builder = NodeBuilder::new(id, id);
        builder.dial_concurrency(1)?;
        builder.peer(peer).reconnect_policy(policy);
        builder.start(Target::default()).await
    }

    #[tokio::test]
    async fn simultaneous_dials_share_budget_and_remove_cancelled_waiters() -> Result<()> {
        const PEERS: usize = 64;
        const LIMIT: usize = 3;
        let peers = (0..PEERS).map(|i| format!("peer-{i}")).collect::<Vec<_>>();
        let mut builder = NodeBuilder::new("local", "app");
        assert!(builder.dial_concurrency(0).is_err());
        builder.dial_concurrency(LIMIT)?;
        for peer in &peers {
            builder.peer(peer).reconnect_policy(ReconnectPolicy::ONCE);
        }
        let node = builder.start(Target::default()).await?;
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let (started, mut attempts) = mpsc::unbounded_channel();
        let dial = |peer: &str| -> Result<_> {
            let (active, peak, release, started) = (
                active.clone(),
                peak.clone(),
                release.clone(),
                started.clone(),
            );
            Ok(node.reconnect(node.0.port(peer)?, move |port, _| {
                let (active, peak, release, started) = (
                    active.clone(),
                    peak.clone(),
                    release.clone(),
                    started.clone(),
                );
                async move {
                    let count = active.fetch_add(1, Ordering::Relaxed) + 1;
                    peak.fetch_max(count, Ordering::Relaxed);
                    started.send(port.policy.id.clone()).unwrap();
                    release.acquire().await?.forget();
                    active.fetch_sub(1, Ordering::Relaxed);
                    Err("probe complete".into())
                }
            }))
        };
        let mut tasks = peers[..LIMIT]
            .iter()
            .map(|p| dial(p))
            .collect::<Result<Vec<_>>>()?;
        let mut observed = BTreeSet::new();
        for _ in 0..LIMIT {
            observed.insert(
                timeout(Duration::from_secs(2), attempts.recv())
                    .await?
                    .unwrap(),
            );
        }
        let paused_peer = &peers[LIMIT];
        let cancelled_peer = &peers[LIMIT + 1];
        let paused = dial(paused_peer)?;
        let cancelled = dial(cancelled_peer)?;
        for peer in &peers[LIMIT + 2..] {
            tasks.push(dial(peer)?);
        }
        tokio::task::yield_now().await;
        node.set_peer_enabled(paused_peer, false).await?;
        cancelled.close().await?;
        assert!(attempts.try_recv().is_err());
        assert_eq!(peak.load(Ordering::Relaxed), LIMIT);

        release.add_permits(PEERS);
        for task in tasks {
            assert_eq!(task.wait().await.unwrap_err().to_string(), "probe complete");
        }
        paused.close().await?;
        while let Ok(peer) = attempts.try_recv() {
            assert!(observed.insert(peer));
        }
        assert_eq!(observed.len(), PEERS - 2);
        assert!(!observed.contains(paused_peer));
        assert!(!observed.contains(cancelled_peer));
        assert_eq!(node.0.dial_slots.available_permits(), LIMIT);
        Ok(())
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn manual_dial_shares_the_budget_and_releases_its_queue_ticket_on_pause() -> Result<()> {
        let mut builder = NodeBuilder::new("local", "app");
        builder.dial_concurrency(1)?;
        builder.peer("remote");
        let node = builder.start(Target::default()).await?;
        let occupied = node.0.dial_slots.acquire().await?;
        let port = node.0.port("remote")?;
        let pending = node.connect_once(&port, port.begin()?, async {
            panic!("manual attempt began without a dial permit")
        });
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("queued manual dial completed: {:?}", result.err()),
            _ = tokio::task::yield_now() => {},
        }
        node.set_peer_enabled("remote", false).await?;
        let error = timeout(Duration::from_secs(2), pending)
            .await?
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "peer changed while dialing");
        drop(occupied);
        assert_eq!(node.0.dial_slots.available_permits(), 1);
        Ok(())
    }

    #[test]
    fn backoff_bounds_cover_doubling_saturation_and_reset() -> Result<()> {
        let initial = Duration::from_millis(40);
        let limit = Duration::from_millis(100);
        assert!(ReconnectPolicy::persistent(Duration::ZERO, limit).is_err());
        assert!(ReconnectPolicy::persistent(limit, initial).is_err());
        assert!(ReconnectPolicy::persistent(initial, Duration::MAX).is_err());
        let policy = ReconnectPolicy::persistent(initial, limit)?;
        let mut backoff = Backoff::new(policy.backoff.unwrap());
        assert!((initial / 2..=initial).contains(&backoff.next_delay(None)));
        assert!((initial..=initial * 2).contains(&backoff.next_delay(None)));
        for _ in 0..16 {
            assert!((limit / 2..=limit).contains(&backoff.next_delay(None)));
        }
        backoff.reset();
        assert!((initial / 2..=initial).contains(&backoff.next_delay(None)));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn pause_retires_pending_attempt_and_resume_uses_new_activation() -> Result<()> {
        let node = node("local", "remote", ReconnectPolicy::default()).await?;
        let port = node.0.port("remote")?;
        let (started, mut attempts) = mpsc::unbounded_channel();
        let supervisor = node.reconnect(port.clone(), move |_, activation| {
            started.send(activation).unwrap();
            std::future::pending()
        });
        let initial = attempts.recv().await.unwrap();
        node.set_peer_enabled("remote", false).await?;
        advance(Duration::from_secs(60)).await;
        assert!(attempts.try_recv().is_err());

        node.set_peer_enabled("remote", true).await?;
        let resumed = attempts.recv().await.unwrap();
        assert_eq!(resumed, initial + 2);
        let (stale, _peer) = tokio::io::duplex(4_096);
        let error = node
            .attach_port_at(port.clone(), stale, Some(initial))
            .await
            .err();
        assert_eq!(error.unwrap().to_string(), "peer changed during handshake");
        port.failure_at(
            initial,
            "obsolete attempt".into(),
            DialFailureKind::Protocol,
        );
        assert!(node.status("remote")?.error.is_none());
        supervisor.close().await
    }

    #[tokio::test(start_paused = true)]
    async fn one_attempt_reports_failure_and_exits() -> Result<()> {
        let node = node("local", "remote", ReconnectPolicy::ONCE).await?;
        let (started, mut attempts) = mpsc::unbounded_channel();
        let supervisor = node.reconnect(node.0.port("remote")?, move |_, activation| {
            started.send(activation).unwrap();
            async { Err("remote unavailable".into()) }
        });
        assert_eq!(
            supervisor.wait().await.unwrap_err().to_string(),
            "remote unavailable"
        );
        assert_eq!(attempts.recv().await, Some(0));
        assert_eq!(attempts.recv().await, None);
        assert_eq!(
            node.status("remote")?.error.as_deref(),
            Some("remote unavailable")
        );
        Ok(())
    }

    #[cfg(feature = "routing")]
    #[tokio::test]
    async fn replaced_port_cannot_start_a_dial_or_report_to_successor() -> Result<()> {
        let node = node("local", "remote", ReconnectPolicy::default()).await?;
        let old_port = Arc::new(Port::new(Peer::new("remote")));
        let supervisor = node.reconnect(old_port.clone(), |_, _| async {
            panic!("a withdrawn port started a dial")
        });
        supervisor.wait().await?;
        old_port.failure_at(
            0,
            "retired generation".into(),
            DialFailureKind::Authentication,
        );
        assert!(node.status("remote")?.error.is_none());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn stable_link_resets_backoff_and_abnormal_close_redials_within_cap() -> Result<()> {
        let initial = Duration::from_millis(40);
        let upper = Duration::from_millis(160);
        let a = node("a", "b", ReconnectPolicy::persistent(initial, upper)?).await?;
        let b = node("b", "a", ReconnectPolicy::default()).await?;
        let (started, mut attempts) = mpsc::unbounded_channel();
        let (attached, mut peers) = mpsc::unbounded_channel();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let supervisor = a.reconnect(a.0.port("b")?, {
            let a = a.clone();
            move |port, activation| {
                started.send(Instant::now()).unwrap();
                let nth = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (a, b, attached) = (a.clone(), b.clone(), attached.clone());
                async move {
                    if nth < 2 {
                        return Err("remote unavailable".into());
                    }
                    let (x, y) = tokio::io::duplex(4_096);
                    let (link, peer) = tokio::try_join!(
                        a.attach_port_at(port, x, Some(activation)),
                        b.attach_authenticated("a", y)
                    )?;
                    attached
                        .send(peer)
                        .map_err(|_| "test link receiver closed")?;
                    Ok(link)
                }
            }
        });

        let first = attempts.recv().await.unwrap();
        let second = attempts.recv().await.unwrap();
        let third = attempts.recv().await.unwrap();
        let timer_tick = Duration::from_millis(2);
        assert!((initial / 2..=initial + timer_tick).contains(&(second - first)));
        assert!((initial..=initial * 2 + timer_tick).contains(&(third - second)));
        let stable = peers.recv().await.unwrap();
        stable.ready().await?;
        assert_eq!(a.0.dial_slots.available_permits(), 1);
        let original = stable.epoch();
        advance(a.limits().heartbeat + timer_tick).await;
        let finished_at = Instant::now();
        stable.close().await?;

        let stabilized_retry = attempts.recv().await.unwrap();
        assert!((initial / 2..=initial + timer_tick).contains(&(stabilized_retry - finished_at)));
        let unstable = peers.recv().await.unwrap();
        unstable.ready().await?;
        assert_ne!(unstable.epoch(), original);
        let failed_at = Instant::now();
        drop(unstable);

        let flapping_retry = attempts.recv().await.unwrap();
        assert!((initial..=initial * 2 + timer_tick).contains(&(flapping_retry - failed_at)));
        let replacement = peers.recv().await.unwrap();
        replacement.ready().await?;
        supervisor.close().await?;
        replacement.wait().await
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_handshakes_cool_down_and_recover_after_reenable_or_remote_fix() -> Result<()>
    {
        let a = node("a", "b", ReconnectPolicy::default()).await?;
        let b = node("b", "a", ReconnectPolicy::default()).await?;
        let (started, mut attempts) = mpsc::unbounded_channel();
        let (attached, mut peers) = mpsc::unbounded_channel();
        let count = Arc::new(AtomicUsize::new(0));
        let supervisor = a.reconnect(a.0.port("b")?, {
            let a = a.clone();
            move |port, activation| {
                started.send((activation, Instant::now())).unwrap();
                let nth = count.fetch_add(1, Ordering::Relaxed);
                let (a, b, attached) = (a.clone(), b.clone(), attached.clone());
                async move {
                    if nth == 0 {
                        return Err(DialFailureKind::Authentication.handshake("peer pin rejected"));
                    }
                    if nth == 1 {
                        return Err(DialFailureKind::Protocol.handshake("peer protocol mismatch"));
                    }
                    let (x, y) = tokio::io::duplex(4_096);
                    let (link, peer) = tokio::try_join!(
                        a.attach_port_at(port, x, Some(activation)),
                        b.attach_authenticated("a", y)
                    )?;
                    attached
                        .send(peer)
                        .map_err(|_| "test link receiver closed")?;
                    Ok(link)
                }
            }
        });
        let mut status = a.watch("b")?;
        let (initial, first) = attempts.recv().await.unwrap();
        status
            .wait_for(|s| s.dial_failure == Some(DialFailureKind::Authentication))
            .await?;
        advance(Duration::from_secs(25)).await;
        assert!(attempts.try_recv().is_err());
        a.set_peer_enabled("b", false).await?;
        assert!(a.status("b")?.dial_failure.is_none());
        a.set_peer_enabled("b", true).await?;
        let (resumed, second) = attempts.recv().await.unwrap();
        assert_eq!(resumed, initial + 2);
        assert!(second - first < Duration::from_secs(30));
        status
            .wait_for(|s| s.dial_failure == Some(DialFailureKind::Protocol))
            .await?;
        advance(Duration::from_secs(29)).await;
        assert!(attempts.try_recv().is_err());

        let (repaired, third) = attempts.recv().await.unwrap();
        assert_eq!(repaired, resumed);
        assert!(
            (Duration::from_secs(30)..=Duration::from_secs(35) + Duration::from_millis(2))
                .contains(&(third - second))
        );
        let peer = peers.recv().await.unwrap();
        a.wait_ready("b").await?;
        peer.ready().await?;
        assert!(a.status("b")?.dial_failure.is_none());
        supervisor.close().await?;
        peer.wait().await
    }
}
