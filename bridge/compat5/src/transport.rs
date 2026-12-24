use super::*;
use serde::Deserialize;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        self, ClientConfig, RootCertStore, ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName},
    },
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config, client_async_with_config,
    tungstenite::{
        client::IntoClientRequest,
        handshake::server::{Request, Response},
        http::{
            HeaderValue, Uri,
            header::{AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL},
        },
        protocol::WebSocketConfig,
    },
};

const PROTOCOL: &str = "rutis.5";
trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
type Socket = Box<dyn Stream>;
type Link = WebSocketStream<Socket>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    address: String,
    token_file: PathBuf,
    #[serde(default)]
    plugins: BTreeMap<String, String>,
    #[serde(default)]
    ca: Option<PathBuf>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    chain: Vec<PathBuf>,
    #[serde(default)]
    key: Option<PathBuf>,
}
enum Role {
    Accept(TcpListener, Option<TlsAcceptor>),
    Connect(Option<(TlsConnector, ServerName<'static>)>),
}
struct Endpoint {
    address: Uri,
    token: HeaderValue,
    role: Role,
}
fn configure(s: &Settings, root: &Path, listen: bool) -> Result<Endpoint> {
    let address = s.address.parse::<Uri>()?;
    let host = address
        .host()
        .ok_or("missing host")?
        .trim_matches(['[', ']']);
    if address.authority().is_none_or(|a| a.as_str().contains('@')) || address.query().is_some() {
        return Err("credentials must not appear in an address".into());
    }
    let port = address.port_u16().ok_or("an explicit port is required")?;
    let secure = match address.scheme_str() {
        Some("wss") => true,
        Some("ws") if host.parse::<IpAddr>().is_ok_and(|a| a.is_loopback()) => false,
        _ => return Err("require wss or numeric ws loopback".into()),
    };
    if ((!secure || listen) && (s.ca.is_some() || s.server.is_some()))
        || ((!secure || !listen) && (!s.chain.is_empty() || s.key.is_some()))
    {
        return Err("unexpected TLS options for this driver".into());
    }
    let file = std::fs::read_to_string(root.join(&s.token_file))?;
    let secret = file.trim();
    if secret.is_empty() || secret.len() > 4096 || !secret.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("invalid token file".into());
    }
    let mut token =
        HeaderValue::from_str(&format!("Bearer {secret}")).map_err(|_| "invalid bearer token")?;
    token.set_sensitive(true);
    let load = |path: &PathBuf| std::fs::read(root.join(path));
    #[allow(deprecated, reason = "explicit ring fallback for standalone hosts")]
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let role = if listen {
        let tls = if secure {
            let key =
                PrivateKeyDer::try_from(load(s.key.as_ref().ok_or("missing listener key")?)?)?;
            let chain = s
                .chain
                .iter()
                .map(|path| load(path).map(CertificateDer::from))
                .collect::<std::io::Result<_>>()?;
            let cfg = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_no_client_auth()
                .with_single_cert(chain, key)?;
            Some(TlsAcceptor::from(Arc::new(cfg)))
        } else {
            None
        };
        let socket = std::net::TcpListener::bind(SocketAddr::new(host.parse()?, port))?;
        socket.set_nonblocking(true)?;
        Role::Accept(TcpListener::from_std(socket)?, tls)
    } else {
        let tls = if secure {
            let ca = load(
                s.ca.as_ref()
                    .ok_or("the driver requires a dedicated trust anchor")?,
            )?;
            let mut roots = RootCertStore::empty();
            roots.add(CertificateDer::from(ca))?;
            let cfg = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Some((
                TlsConnector::from(Arc::new(cfg)),
                ServerName::try_from(s.server.as_deref().unwrap_or(host).to_owned())?,
            ))
        } else {
            None
        };
        Role::Connect(tls)
    };
    Ok(Endpoint {
        address,
        token,
        role,
    })
}
impl Endpoint {
    async fn open(&self, max: usize, wait: Duration) -> Result<Link> {
        let limits = Some(
            WebSocketConfig::default()
                .max_message_size(Some(max))
                .max_frame_size(Some(max)),
        );
        match &self.role {
            Role::Accept(listener, tls) => {
                let (sock, _) = listener.accept().await?;
                sock.set_nodelay(true)?;
                timeout(wait, async {
                    let stream: Socket = match tls {
                        Some(t) => Box::new(t.accept(sock).await?),
                        None => Box::new(sock),
                    };
                    let hdr = |req: &Request, mut response: Response| {
                        let authorized = req.headers().get(AUTHORIZATION).is_some_and(|value| {
                            bool::from(value.as_bytes().ct_eq(self.token.as_bytes()))
                        });
                        let matched = req
                            .headers()
                            .get(SEC_WEBSOCKET_PROTOCOL)
                            .is_some_and(|value| value == PROTOCOL);
                        if !authorized
                            || !matched
                            || req.uri().path() != self.address.path()
                            || req.uri().query().is_some()
                        {
                            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                                .status(403)
                                .body(None)
                                .expect("403"));
                        }
                        response
                            .headers_mut()
                            .insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(PROTOCOL));
                        Ok(response)
                    };
                    Ok(accept_hdr_async_with_config(stream, hdr, limits).await?)
                })
                .await?
            }
            Role::Connect(tls) => {
                timeout(wait, async {
                    let host = self
                        .address
                        .host()
                        .ok_or("missing host")?
                        .trim_matches(['[', ']']);
                    let tcp =
                        TcpStream::connect((host, self.address.port_u16().ok_or("missing port")?))
                            .await?;
                    tcp.set_nodelay(true)?;
                    let stream: Socket = match tls {
                        Some((c, name)) => Box::new(c.connect(name.clone(), tcp).await?),
                        None => Box::new(tcp),
                    };
                    let mut req = self.address.clone().into_client_request()?;
                    req.headers_mut().insert(AUTHORIZATION, self.token.clone());
                    req.headers_mut()
                        .insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(PROTOCOL));
                    let (ws, res) = client_async_with_config(req, stream, limits).await?;
                    if res
                        .headers()
                        .get(SEC_WEBSOCKET_PROTOCOL)
                        .is_none_or(|value| value != PROTOCOL)
                    {
                        return Err("incompatible peer".into());
                    }
                    Ok(ws)
                })
                .await?
            }
        }
    }
}

pub(super) fn start(
    node: Node,
    id: String,
    config: &Value,
    root: &Path,
    listen: bool,
) -> Result<Supervisor> {
    let s: Settings = serde_json::from_value(config.clone())?;
    if !valid(&id)
        || !valid(node.id())
        || s.plugins
            .iter()
            .any(|(k, v)| !valid(k) || v.trim().is_empty() || v.len() > 512)
    {
        return Err("invalid endpoint or plugin alias".into());
    }
    let endpoint = configure(&s, root, listen)?;
    let scope = node.assigned_scope(&id)?.to_owned();
    let limits = node.limits();
    Ok(Supervisor::start(move |stop| async move {
        let mut delay = Duration::from_millis(500);
        let mut control = node.watch(&id)?;
        loop {
            let activation = tokio::select! {biased;
                _=stop.cancelled()=>return Ok(()),
                active=control.wait_for(|s|!s.suspended)=>active?.activation,
            };
            let start = tokio::time::Instant::now();
            let opened = tokio::select! {biased;
                _=stop.cancelled()=>return Ok(()),
                _=control.wait_for(|s|s.activation!=activation)=>continue,
                ready=endpoint.open(limits.max_frame,limits.handshake)=>ready,
            };
            if let Ok(ws) = opened {
                let result = session::serve(&node, &id, &scope, &s.plugins, ws, stop.clone()).await;
                if stop.is_cancelled() {
                    return result;
                }
                if result.is_err() {
                    node.driver_failure(&id, "external protocol session ended")?;
                }
            } else {
                node.driver_failure(&id, "external connection or authentication failed")?;
            }
            if !listen {
                if start.elapsed() >= Duration::from_secs(60) {
                    delay = Duration::from_millis(500)
                }
                tokio::select! {
                    _=stop.cancelled()=>return Ok(()),
                    _=control.wait_for(|s|s.activation!=activation)=>{
                        delay=Duration::from_millis(500);
                        continue
                    },
                    _=tokio::time::sleep(delay)=>{}
                }
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_auth_or_path_cannot_start_a_session() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let local = listener.local_addr()?;
        let client = |path: &str, key: &'static str| Endpoint {
            address: format!("ws://{local}/{path}").parse().unwrap(),
            token: HeaderValue::from_static(key),
            role: Role::Connect(None),
        };
        let server = Endpoint {
            role: Role::Accept(listener, None),
            ..client("bridge", "Bearer expected")
        };
        let wrong_path = client("other", "Bearer expected");
        let wrong_key = client("bridge", "Bearer denied");
        let wait = Duration::from_secs(2);
        for client in [wrong_path, wrong_key] {
            let (s, c) = tokio::join!(server.open(8192, wait), client.open(8192, wait));
            assert!(s.is_err());
            assert!(c.is_err_and(|e| e.to_string().contains("403")));
        }
        Ok(())
    }
}
