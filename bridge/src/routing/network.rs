//! Reconcile authenticated connections independently of plugin lifetimes.
//! Hold the supervisor in the host, not the Node, to avoid an ownership cycle.
use super::*;
#[cfg(feature = "websocket")]
use crate::transport::websocket;
use crate::{Supervisor, Tls, link::Port, transport::serve_listener};
use tokio::net::TcpListener;
use tokio_rustls::rustls::pki_types::ServerName;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PeerTls {
    leaf: Arc<[u8]>,
    dial: Option<(String, String)>,
    pub(super) idle: Option<Duration>,
}

impl Member {
    /// Allow this member to initiate the connection using a pinned DER leaf.
    pub fn accept_tls(mut self, leaf: Vec<u8>) -> Self {
        self.tls = Some(PeerTls {
            leaf: leaf.into(),
            dial: None,
            idle: None,
        });
        self
    }

    /// This side initiates and maintains exactly one connection for the peer.
    pub fn dial_tls(mut self, address: &str, server: &str, leaf: Vec<u8>) -> Self {
        self.tls = Some(PeerTls {
            leaf: leaf.into(),
            dial: Some((address.into(), server.into())),
            idle: None,
        });
        self
    }

    /// For a pure consumer, connect on the first pool inspection or call.
    /// Only the last user returning starts the idle timer. Peers with
    /// unsolicited traffic or reverse grants require a maintained link.
    pub fn dial_tls_on_demand(
        self,
        address: &str,
        server: &str,
        leaf: Vec<u8>,
        idle: Duration,
    ) -> Result<Self> {
        if !(Duration::from_millis(100)..=Duration::from_secs(86_400)).contains(&idle) {
            return Err("invalid routing idle retention".into());
        }
        let mut member = self.dial_tls(address, server, leaf);
        member.tls.as_mut().unwrap().idle = Some(idle);
        Ok(member)
    }
}

struct Admission {
    tls: Tls,
    inbound: BTreeMap<String, Arc<Port>>,
}

#[derive(Clone, Copy)]
enum Carrier {
    Tls,
    #[cfg(feature = "websocket")]
    Wss,
}

/// Host-side adapter for full snapshots from a trusted discovery source.
/// A change of credentials, address or grants invalidates the exact port
/// captured before a handshake. The listener itself need not restart.
#[must_use = "dropping the network stops its listener and dialers"]
pub struct Network {
    pub(super) node: Node,
    identity: Tls,
    carrier: Carrier,
    active: Arc<Mutex<Arc<Admission>>>,
    listener: Option<Supervisor>,
    dialers: BTreeMap<String, (Arc<Port>, Supervisor)>,
}

impl Network {
    /// Only the identity and CA are reused. Member pins come exclusively
    /// from each validated snapshot. Use one writer for this node.
    pub fn new(node: &Node, identity: Tls, listener: Option<TcpListener>) -> Result<Self> {
        Self::with_carrier(node, identity, listener, Carrier::Tls)
    }

    /// Use native Bridge frames over mutually authenticated WebSocket for
    /// all peers in this approved discovery network.
    #[cfg(feature = "websocket")]
    pub fn new_wss(node: &Node, identity: Tls, listener: Option<TcpListener>) -> Result<Self> {
        Self::with_carrier(node, identity.for_websocket(), listener, Carrier::Wss)
    }

    fn with_carrier(
        node: &Node,
        identity: Tls,
        listener: Option<TcpListener>,
        carrier: Carrier,
    ) -> Result<Self> {
        let capacity = node.0.members.capacity();
        if capacity == 0 {
            return Err("enable routing capacity before starting the node".into());
        }
        let identity = identity.without_peers();
        let active = Arc::new(Mutex::new(Arc::new(Admission {
            tls: identity.clone(),
            inbound: BTreeMap::new(),
        })));
        let listener = listener.map(|socket| {
            let node = node.clone();
            let table = active.clone();
            Supervisor::start(move |stop| async move {
                serve_listener(
                    stop,
                    capacity + node.limits().pending.min(32),
                    || socket.accept(),
                    |stream| {
                        let node = node.clone();
                        let snapshot = lock(&table).clone();
                        async move {
                            let admitted = |peer: &str| -> Result<_> {
                                snapshot
                                    .inbound
                                    .get(peer)
                                    .cloned()
                                    .ok_or_else(|| RouteError::Denied.into())
                            };
                            match carrier {
                                Carrier::Tls => {
                                    let (peer, stream) = snapshot
                                        .tls
                                        .accept(stream, node.limits().handshake)
                                        .await?;
                                    node.attach_port(admitted(peer)?, stream).await
                                }
                                #[cfg(feature = "websocket")]
                                Carrier::Wss => {
                                    node.accept_websocket(stream, &snapshot.tls, admitted).await
                                }
                            }
                        }
                    },
                )
                .await
            })
        });
        Ok(Self {
            node: node.clone(),
            identity,
            carrier,
            active,
            listener,
            dialers: BTreeMap::new(),
        })
    }

    /// Apply a complete host-authorized view. Existing links survive a
    /// drain-only update. Readiness requires the subsequent Bridge catalog.
    pub async fn apply(&mut self, revision: u64, members: Vec<Member>) -> Result<()> {
        let writers = self.node.0.members.writers.clone();
        let _manual = writers
            .try_read()
            .map_err(|_| "membership is plugin-managed")?;
        self.apply_from(revision, members, None).await
    }

    pub(super) async fn apply_from(
        &mut self,
        revision: u64,
        members: Vec<Member>,
        source: Option<Arc<source::Binding>>,
    ) -> Result<()> {
        if members.len() > self.node.0.members.capacity() {
            return Err("routing member capacity exceeded".into());
        }
        let mut tls = self.identity.clone();
        for member in &members {
            let spec = member.tls.as_ref().ok_or("missing routing TLS pin")?;
            if spec.idle.is_some() && !member.exports.is_empty() {
                return Err("on-demand dialers require import-only members".into());
            }
            if let Some((address, server)) = &spec.dial {
                if !valid(address) {
                    return Err("invalid routing address".into());
                }
                #[cfg(feature = "websocket")]
                if matches!(self.carrier, Carrier::Wss) {
                    websocket::authority(address)?;
                }
                ServerName::try_from(server.clone())?;
            } else if self.listener.is_none() {
                return Err("no listener for inbound routing member".into());
            }
            tls = tls.trust_pin(&member.id, spec.leaf.clone())?;
        }

        self.node
            .replace_members(revision, members.clone(), source)
            .await?;
        let mut inbound = BTreeMap::new();
        let mut dialers = BTreeMap::new();
        for member in members {
            let (port, demand) = self.node.0.members.current(&member)?;
            let id = member.id;
            let spec = member.tls.ok_or("missing routing TLS pin")?;
            if let Some((address, server)) = spec.dial {
                let ongoing = self
                    .dialers
                    .remove(&id)
                    .filter(|(previous, _)| Arc::ptr_eq(previous, &port));
                // A surviving dialer must not retain an old cluster-wide pin set.
                let dial = if let Some(existing) = ongoing {
                    existing
                } else {
                    let config = self.identity.clone().trust_pin(&id, spec.leaf)?;
                    let node = self.node.clone();
                    let carrier = self.carrier;
                    let connect = move |port, activation| {
                        let node = node.clone();
                        let tls = config.clone();
                        let (addr, server) = (address.clone(), server.clone());
                        async move {
                            match carrier {
                                Carrier::Tls => {
                                    node.connect_tls_attempt(port, &addr, &server, &tls, activation)
                                        .await
                                }
                                #[cfg(feature = "websocket")]
                                Carrier::Wss => {
                                    node.connect_websocket(
                                        port,
                                        &websocket::authority(&addr)?,
                                        &server,
                                        &tls,
                                        activation,
                                    )
                                    .await
                                }
                            }
                        }
                    };
                    let base = self.node.clone();
                    let dial_port = port.clone();
                    let open = move || base.reconnect(dial_port.clone(), connect.clone());
                    let task = match (demand, spec.idle) {
                        (Some(demand), Some(idle)) => demand.supervise(idle, open),
                        _ => open(),
                    };
                    (port, task)
                };
                dialers.insert(id, dial);
            } else {
                inbound.insert(id, port);
            }
        }
        *lock(&self.active) = Arc::new(Admission { tls, inbound });
        self.dialers = dialers;
        Ok(())
    }

    pub async fn close(self) -> Result<()> {
        let tasks = self
            .dialers
            .into_values()
            .map(|(_, task)| task)
            .chain(self.listener);
        futures_util::future::try_join_all(tasks.map(Supervisor::close)).await?;
        Ok(())
    }
}
