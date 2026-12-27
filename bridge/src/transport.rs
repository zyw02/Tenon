//! A stream is usable only after external authentication. The supplied
//! transports check a local OS credential or a CA chain plus a pinned leaf.
use super::*;
use std::{future::Future, time::Duration};
use tokio::{
    task::JoinHandle,
    time::{sleep, timeout},
};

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
    pub(crate) fn reconnect<F: Future<Output = Result<Connection>> + Send + 'static>(
        &self,
        id: &str,
        connect: impl Fn() -> F + Send + 'static,
    ) -> Supervisor {
        let node = self.clone();
        let id = id.to_owned();
        Supervisor::start(move |stop| async move {
            let port = node.0.port(&id)?;
            let mut delay = Duration::from_millis(100);
            let mut control = node.watch(&id)?;
            loop {
                let activation = tokio::select! {biased;
                    _=stop.cancelled()=>return Ok(()),
                    active=control.wait_for(|s|!s.suspended)=>active?.activation,
                };
                let outcome = tokio::select! {biased;
                    _=stop.cancelled()=>return Ok(()),
                    _=control.wait_for(|s|s.activation!=activation)=>continue,
                    r=timeout(node.limits().handshake*3,connect())=>r.map_err(Into::into).and_then(|v|v)
                };
                let result = match outcome {
                    Ok(link) => {
                        let start = tokio::time::Instant::now();
                        let r = maintain(link, &stop).await;
                        if start.elapsed() >= node.limits().heartbeat {
                            delay = Duration::from_millis(100)
                        }
                        r
                    }
                    Err(e) => Err(e),
                };
                if stop.is_cancelled() {
                    return Ok(());
                }
                if let Err(e) = result {
                    port.failure(e.to_string())
                }
                tokio::select! {
                    _=stop.cancelled()=>return Ok(()),
                    _=control.wait_for(|s|s.activation!=activation)=>{
                        delay=Duration::from_millis(100);
                        continue
                    },
                    _=sleep(delay)=>{}
                }
                delay = (delay * 2).min(Duration::from_secs(5));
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
        if stream.peer_cred()?.uid() != expected_uid {
            return Err("unexpected local process owner".into());
        }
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
        let node = self.clone();
        let id = self.0.port(id)?.policy.id.clone();
        let path = path.into();
        let peer = id.clone();
        Ok(self.reconnect(&peer, move || {
            let id = id.clone();
            let (node, path) = (node.clone(), path.clone());
            async move {
                node.attach_local(&id, tokio::net::UnixStream::connect(path).await?, uid)
                    .await
            }
        }))
    }
}

#[cfg(feature = "tls")]
pub use network::Tls;
#[cfg(feature = "tls")]
mod network {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{
        TlsAcceptor, TlsConnector,
        rustls::{
            self, ClientConfig, RootCertStore, ServerConfig,
            pki_types::{CertificateDer, PrivateKeyDer, ServerName},
            server::WebPkiClientVerifier,
        },
    };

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
            })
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
            if protocol != Some(protocol::VERSION.as_bytes()) {
                return Err("unexpected TLS application protocol".into());
            }
            let peer = certs
                .and_then(|v| v.first())
                .ok_or("peer certificate missing")?;
            self.peers
                .by_leaf
                .get(peer.as_ref())
                .map(AsRef::as_ref)
                .ok_or_else(|| "unrecognized peer certificate".into())
        }
        pub(crate) async fn accept(
            &self,
            stream: TcpStream,
            wait: Duration,
        ) -> Result<(&str, tokio_rustls::server::TlsStream<TcpStream>)> {
            stream.set_nodelay(true)?;
            let stream = timeout(wait, self.server.accept(stream)).await??;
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
            let stream = timeout(wait, self.client.connect(name, stream)).await??;
            let session = stream.get_ref().1;
            if self.identify(session.peer_certificates(), session.alpn_protocol())? != id {
                return Err("wrong TLS peer".into());
            }
            Ok(stream)
        }
    }
    impl Node {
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
            self.0.port(id)?;
            let stream = tls
                .connect(id, addr, server, self.limits().handshake)
                .await?;
            self.attach_authenticated(id, stream).await
        }
        pub fn dial_tls(
            &self,
            id: &str,
            addr: impl Into<String>,
            server: &str,
            tls: Tls,
        ) -> Result<Supervisor> {
            let id = self.0.port(id)?.policy.id.clone();
            if !tls.peers.names.contains(id.as_str()) {
                return Err("missing peer certificate".into());
            }
            ServerName::try_from(server.to_owned())?;
            let addr = addr.into();
            let node = self.clone();
            let server = server.to_owned();
            let peer = id.clone();
            Ok(self.reconnect(&peer, move || {
                let id = id.clone();
                let (node, addr, server, tls) =
                    (node.clone(), addr.clone(), server.clone(), tls.clone());
                async move { node.connect_tls(&id, &addr, &server, &tls).await }
            }))
        }
        pub fn listen_tls(&self, listener: TcpListener, tls: Tls) -> Result<Supervisor> {
            if tls.peers.names.is_empty()
                || tls.peers.names.iter().any(|id| self.0.port(id).is_err())
            {
                return Err("TLS pins need corresponding configured peers".into());
            }
            let node = self.clone();
            let bound = tls.peers.names.len() + node.limits().pending.min(32);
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
