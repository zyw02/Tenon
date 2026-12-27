use super::*;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Certificates {
    ca: PathBuf,
    chain: Vec<PathBuf>,
    key: PathBuf,
    peer: PathBuf,
    pub(super) server: Option<String>,
}
#[cfg(feature = "tls")]
impl Certificates {
    pub(super) fn load(&self, dir: &Path, id: &str) -> Result<Tls> {
        let load = |path: &PathBuf| std::fs::read(dir.join(path));
        Tls::new(
            load(&self.ca)?,
            self.chain
                .iter()
                .map(load)
                .collect::<std::io::Result<_>>()?,
            load(&self.key)?,
        )?
        .trust(id, load(&self.peer)?)
    }
}

#[cfg(feature = "tls")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Carrier {
    Tls,
    #[cfg(feature = "websocket")]
    Wss,
}

#[cfg(feature = "tls")]
impl Carrier {
    pub(super) fn parse(address: &str) -> Result<(Self, &str)> {
        if let Some(addr) = address.strip_prefix("tls://") {
            return Ok((Self::Tls, addr));
        }
        #[cfg(feature = "websocket")]
        if let Some(addr) = address.strip_prefix("wss://") {
            return Ok((Self::Wss, addr));
        }
        Err("unsupported address or disabled transport".into())
    }
}

pub(super) struct Running {
    link: Supervisor,
    #[cfg(feature = "tls")]
    pub address: Option<std::net::SocketAddr>,
    #[cfg(unix)]
    _socket: Option<SocketPath>,
}
impl Running {
    pub(super) async fn close(self) -> Result<()> {
        self.link.close().await
    }
}

#[cfg(unix)]
pub(super) struct SocketPath(PathBuf, u64, u64);
#[cfg(unix)]
impl Drop for SocketPath {
    fn drop(&mut self) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if let Ok(stat) = std::fs::symlink_metadata(&self.0)
            && stat.file_type().is_socket()
            && (stat.dev(), stat.ino()) == (self.1, self.2)
        {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

pub(super) enum Planned<'a> {
    #[cfg(unix)]
    Local(String, tokio::net::UnixListener, SocketPath, u32),
    #[cfg(unix)]
    Dial(String, PathBuf, u32),
    #[cfg(feature = "tls")]
    Network(String, Box<Certificates>, tokio::net::TcpListener, Tls),
    #[cfg(feature = "tls")]
    Connect(String, crate::sessions::DeferredDial),
    #[cfg(feature = "tls")]
    Deferred(String, crate::sessions::DeferredDial),
    #[cfg(feature = "process")]
    Spawn(String, super::spawn::CommandSpec),
    Driver(String, Value, PathBuf, &'a Driver),
}
impl<'a> Planned<'a> {
    pub(super) async fn add(
        plans: &mut Vec<Self>,
        row: &Row,
        s: &ConnectionSettings,
        dir: &Path,
        external: Option<&'a Driver>,
    ) -> Result<()> {
        #[cfg(feature = "tls")]
        if !s.deferred
            && row.name == "bridge/listen"
            && let Some(addr) = s.address.as_ref()
        {
            for plan in plans.iter_mut() {
                if let Self::Network(current, certs, _, tls) = plan
                    && current == addr
                {
                    let c = s
                        .tls
                        .as_ref()
                        .ok_or("shared listener requires a peer certificate")?;
                    if s.uid.is_some()
                        || !s.driver.is_null()
                        || c.server.is_some()
                        || certs.ca != c.ca
                        || certs.key != c.key
                        || certs.chain != c.chain
                    {
                        return Err("conflicting shared listener configuration".into());
                    }
                    *tls = tls
                        .clone()
                        .trust(&row.id, std::fs::read(dir.join(&c.peer))?)?;
                    return Ok(());
                }
            }
        }
        plans.push(Self::new(row, s, dir, external).await?);
        Ok(())
    }
    async fn new(
        row: &Row,
        s: &ConnectionSettings,
        dir: &Path,
        external: Option<&'a Driver>,
    ) -> Result<Self> {
        let id = row.id.clone();
        if s.deferred
            && (row.name != "bridge/dial"
                || s.address
                    .as_deref()
                    .is_none_or(|addr| !addr.starts_with("tls://") && !addr.starts_with("wss://")))
        {
            return Err("a deferred session requires a configured TLS dial row".into());
        }
        if let Some(driver) = external {
            if s.address.is_some() || s.uid.is_some() || s.tls.is_some() {
                return Err("unexpected built-in transport settings".into());
            }
            return Ok(Self::Driver(id, s.driver.clone(), dir.into(), driver));
        }
        #[cfg(feature = "process")]
        if row.name == "bridge/spawn" {
            if s.address.is_some() || s.uid.is_some() || s.tls.is_some() {
                return Err("unexpected spawn settings".into());
            }
            return Ok(Self::Spawn(
                id,
                super::spawn::CommandSpec::parse(&s.driver, dir)?,
            ));
        }
        if !s.driver.is_null() {
            return Err("unexpected transport driver".into());
        }
        let listen = match row.name.as_str() {
            "bridge/listen" => true,
            "bridge/dial" => false,
            _ => return Err(format!("unsupported transport {}", row.name).into()),
        };
        let address = s.address.as_deref().ok_or("missing address")?;
        #[cfg(unix)]
        if let Some(path) = address.strip_prefix("unix:") {
            use std::os::unix::fs::MetadataExt;
            if path.is_empty() || s.tls.is_some() {
                return Err("invalid Unix address".into());
            }
            let path = dir.join(path);
            let uid = s
                .uid
                .ok_or("local connection requires the expected OS uid")?;
            if !listen {
                return Ok(Self::Dial(id, path, uid));
            }
            let listener = tokio::net::UnixListener::bind(&path)?;
            let metadata = std::fs::symlink_metadata(&path)?;
            return Ok(Self::Local(
                id,
                listener,
                SocketPath(path, metadata.dev(), metadata.ino()),
                uid,
            ));
        }
        #[cfg(feature = "tls")]
        if let Ok((carrier, addr)) = Carrier::parse(address) {
            if s.uid.is_some() {
                return Err("network connection does not accept uid".into());
            }
            let settings = s
                .tls
                .as_ref()
                .ok_or("network connection requires TLS settings")?;
            let tls = settings.load(dir, &id)?;
            if listen {
                if settings.server.is_some() {
                    return Err("server name belongs on the dialing side".into());
                }
                return Ok(Self::Network(
                    address.to_owned(),
                    Box::new(settings.clone()),
                    tokio::net::TcpListener::bind(addr).await?,
                    tls,
                ));
            }
            let name = settings.server.clone().ok_or("TLS server name required")?;
            #[cfg(feature = "websocket")]
            if carrier == Carrier::Wss {
                crate::transport::websocket::authority(addr)?;
            }
            let dial = crate::sessions::DeferredDial {
                carrier,
                addr: addr.into(),
                server: name,
                tls,
            };
            return Ok(if s.deferred {
                Self::Deferred(id, dial)
            } else {
                Self::Connect(id, dial)
            });
        }
        Err("unsupported address or disabled transport".into())
    }
    pub(super) fn open(self, node: &Node) -> Result<Running> {
        #[cfg(feature = "tls")]
        let mut address = None;
        #[cfg(unix)]
        let mut _socket = None;
        let link = match self {
            #[cfg(unix)]
            Self::Local(id, listener, path, uid) => {
                _socket = Some(path);
                node.listen_local(&id, listener, uid)?
            }
            #[cfg(unix)]
            Self::Dial(id, path, uid) => node.dial_local(&id, path, uid)?,
            #[cfg(feature = "tls")]
            Self::Network(endpoint, _, listener, tls) => {
                address = Some(listener.local_addr()?);
                match Carrier::parse(&endpoint)?.0 {
                    Carrier::Tls => node.listen_tls(listener, tls)?,
                    #[cfg(feature = "websocket")]
                    Carrier::Wss => node.listen_wss(listener, tls)?,
                }
            }
            #[cfg(feature = "tls")]
            Self::Connect(id, dial) => match dial.carrier {
                Carrier::Tls => node.dial_tls(&id, dial.addr, &dial.server, dial.tls)?,
                #[cfg(feature = "websocket")]
                Carrier::Wss => node.dial_wss(&id, dial.addr, &dial.server, dial.tls)?,
            },
            #[cfg(feature = "tls")]
            Self::Deferred(..) => return Err("deferred connector requires a session grant".into()),
            #[cfg(feature = "process")]
            Self::Spawn(id, spec) => spec.start(node.clone(), id),
            Self::Driver(id, settings, path, driver) => driver(node.clone(), id, &settings, &path)?,
        };
        Ok(Running {
            link,
            #[cfg(feature = "tls")]
            address,
            #[cfg(unix)]
            _socket,
        })
    }
}
