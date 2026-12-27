//! WebSocket is a carrier for the native Bridge byte stream. TLS authenticates
//! the same pinned peer as the TCP transport before the HTTP upgrade.
use super::*;
use futures_util::{Sink, Stream};
use messages::{MAX_MESSAGE as CHUNK, MessageChannel, MessageStream};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config, client_async_with_config,
    tungstenite::{
        Bytes, Error, Message,
        client::IntoClientRequest,
        handshake::server::{ErrorResponse, Request, Response},
        http::{HeaderValue, StatusCode, header::SEC_WEBSOCKET_PROTOCOL, uri::Authority},
        protocol::WebSocketConfig,
    },
};

const PATH: &str = "/bridge";
const PROTOCOL: &str = "kernel.bridge.1";

fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(CHUNK)
        .write_buffer_size(0)
        .max_write_buffer_size(2 * CHUNK)
        .max_message_size(Some(CHUNK))
        .max_frame_size(Some(CHUNK))
}

pub(crate) fn authority(addr: &str) -> Result<Authority> {
    let authority: Authority = addr.parse()?;
    if authority.host().is_empty()
        || authority.port_u16().is_none_or(|port| port == 0)
        || authority.as_str().contains('@')
    {
        return Err("WSS address must be a host and explicit port".into());
    }
    Ok(authority)
}

fn native_protocol(headers: &tokio_tungstenite::tungstenite::http::HeaderMap) -> bool {
    let mut offered = headers.get_all(SEC_WEBSOCKET_PROTOCOL).iter();
    offered.next().is_some_and(|value| value == PROTOCOL) && offered.next().is_none()
}

fn upgrade_failure(error: Error) -> ComponentError {
    match &error {
        Error::Protocol(_) | Error::HttpFormat(_) => DialFailureKind::Protocol.handshake(error),
        Error::Http(response) => match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                DialFailureKind::Authentication.handshake(error)
            }
            StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND | StatusCode::UPGRADE_REQUIRED => {
                DialFailureKind::Protocol.handshake(error)
            }
            _ => error.into(),
        },
        _ => error.into(),
    }
}

#[allow(clippy::result_large_err)] // tungstenite's HTTP upgrade callback signature
fn upgrade(
    request: &Request,
    mut response: Response,
) -> std::result::Result<Response, ErrorResponse> {
    if request
        .uri()
        .path_and_query()
        .is_none_or(|path| path.as_str() != PATH)
        || !native_protocol(request.headers())
    {
        let mut rejection = ErrorResponse::new(None);
        *rejection.status_mut() = StatusCode::BAD_REQUEST;
        return Err(rejection);
    }
    response
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(PROTOCOL));
    Ok(response)
}

/// Authenticate the pinned identity and apply the endpoint's local admission
/// check *before* the HTTP upgrade. Workers and nodes use the same carrier.
pub(crate) async fn accept<T>(
    stream: TcpStream,
    tls: &Tls,
    wait: Duration,
    authorize: impl FnOnce(&str) -> Result<T>,
) -> Result<(T, impl AsyncRead + AsyncWrite + Unpin + Send + 'static)> {
    timeout(wait, async {
        let (peer, stream) = tls.accept(stream, wait).await?;
        let permission = authorize(peer)?;
        let socket = accept_hdr_async_with_config(stream, upgrade, Some(config()))
            .await
            .map_err(upgrade_failure)?;
        Ok((
            permission,
            MessageStream::new(Socket { socket, eof: false }),
        ))
    })
    .await?
}

pub(crate) async fn connect(
    peer: &str,
    addr: &Authority,
    server: &str,
    tls: &Tls,
    wait: Duration,
) -> Result<impl AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    let mut request = format!("wss://{addr}{PATH}").into_client_request()?;
    request
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(PROTOCOL));
    let (socket, response) = timeout(wait, async {
        let stream = tls.connect(peer, addr.as_str(), server, wait).await?;
        Ok::<_, ComponentError>(
            client_async_with_config(request, stream, Some(config()))
                .await
                .map_err(upgrade_failure)?,
        )
    })
    .await??;
    if !native_protocol(response.headers()) {
        return Err(
            DialFailureKind::Protocol.handshake("unexpected native Bridge websocket subprotocol")
        );
    }
    Ok(MessageStream::new(Socket { socket, eof: false }))
}

impl Node {
    /// Accept a mutually authenticated TLS connection and upgrade `/bridge`.
    pub async fn accept_wss(&self, stream: TcpStream, tls: &Tls) -> Result<Connection> {
        self.accept_websocket(stream, &tls.for_websocket(), |peer| self.0.port(peer))
            .await
    }

    pub(crate) async fn accept_websocket(
        &self,
        stream: TcpStream,
        tls: &Tls,
        authorized_port: impl FnOnce(&str) -> Result<Arc<Port>>,
    ) -> Result<Connection> {
        let wait = self.limits().handshake;
        let ((port, activation), socket) = accept(stream, tls, wait, |peer| {
            let port = authorized_port(peer)?;
            let activation = port.begin()?;
            Ok((port, activation))
        })
        .await?;
        self.attach_port_at(port, socket, Some(activation)).await
    }

    /// Open one native Bridge link over WSS. `addr` is the host and port.
    /// `server` is the DNS name used for certificate validation.
    pub async fn connect_wss(
        &self,
        id: &str,
        addr: &str,
        server: &str,
        tls: &Tls,
    ) -> Result<Connection> {
        let port = self.tls_dial_peer(id, server, tls)?;
        let activation = port.begin()?;
        self.connect_once(
            &port,
            activation,
            self.connect_websocket(
                port.clone(),
                &authority(addr)?,
                server,
                &tls.for_websocket(),
                activation,
            ),
        )
        .await
    }

    pub(crate) async fn connect_websocket(
        &self,
        port: Arc<Port>,
        addr: &Authority,
        server: &str,
        tls: &Tls,
        activation: u64,
    ) -> Result<Connection> {
        let wait = self.limits().handshake;
        let socket = connect(&port.policy.id, addr, server, tls, wait).await?;
        self.attach_port_at(port, socket, Some(activation)).await
    }

    /// Keep a native WSS link to an approved peer connected.
    pub fn dial_wss(
        &self,
        id: &str,
        addr: impl Into<String>,
        server: &str,
        tls: Tls,
    ) -> Result<Supervisor> {
        let port = self.tls_dial_peer(id, server, &tls)?;
        let addr = authority(&addr.into())?;
        let server = server.to_owned();
        let tls = tls.for_websocket();
        let node = self.clone();
        Ok(self.reconnect(port, move |port, activation| {
            let (node, addr, server, tls) =
                (node.clone(), addr.clone(), server.clone(), tls.clone());
            async move {
                node.connect_websocket(port, &addr, &server, &tls, activation)
                    .await
            }
        }))
    }

    /// Serve native WSS for the peers already admitted by the node and TLS pins.
    pub fn listen_wss(&self, listener: TcpListener, tls: Tls) -> Result<Supervisor> {
        let bound = self.tls_listener_bound(&tls)?;
        let node = self.clone();
        let tls = tls.for_websocket();
        Ok(Supervisor::start(move |stop| async move {
            serve_listener(
                stop,
                bound,
                || listener.accept(),
                |stream| {
                    let (node, tls) = (node.clone(), tls.clone());
                    async move {
                        node.accept_websocket(stream, &tls, |peer| node.0.port(peer))
                            .await
                    }
                },
            )
            .await
        }))
    }
}

struct Socket<S> {
    socket: WebSocketStream<S>,
    eof: bool,
}

fn io_error(e: Error) -> io::Error {
    match e {
        Error::Io(e) => e,
        Error::ConnectionClosed | Error::AlreadyClosed => io::ErrorKind::BrokenPipe.into(),
        e => io::Error::new(io::ErrorKind::InvalidData, e),
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> MessageChannel for Socket<S> {
    fn poll_receive(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Bytes>>> {
        if !self.eof {
            match ready!(Pin::new(&mut self.socket).poll_next(cx)) {
                Some(Ok(Message::Binary(data))) if !data.is_empty() => {
                    return Poll::Ready(Ok(Some(data)));
                }
                None | Some(Ok(Message::Close(_))) => self.eof = true,
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Some(Err(e)) => return Poll::Ready(Err(io_error(e))),
                _ => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected a binary Bridge websocket message",
                    )));
                }
            }
        }
        Pin::new(&mut self.socket)
            .poll_flush(cx)
            .map(|result| match result {
                Ok(()) | Err(Error::ConnectionClosed | Error::AlreadyClosed) => Ok(None),
                Err(e) => Err(io_error(e)),
            })
    }

    fn poll_send(&mut self, cx: &mut Context<'_>, packet: &[u8]) -> Poll<io::Result<()>> {
        if self.eof {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let mut socket = Pin::new(&mut self.socket);
        ready!(socket.as_mut().poll_ready(cx)).map_err(io_error)?;
        Poll::Ready(
            socket
                .start_send(Message::Binary(Bytes::copy_from_slice(packet)))
                .map_err(io_error),
        )
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx).map_err(io_error)
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_close(cx).map_err(io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_only_the_native_path_and_subprotocol() {
        let request = Request::builder()
            .uri(PATH)
            .header(SEC_WEBSOCKET_PROTOCOL, PROTOCOL)
            .body(())
            .unwrap();
        let response = upgrade(&request, Response::new(())).unwrap();
        assert!(native_protocol(response.headers()));

        for (path, protocol) in [
            ("/other", PROTOCOL),
            ("/bridge?compat=5", PROTOCOL),
            (PATH, "other.protocol.1"),
            (PATH, "kernel.bridge.1, other.protocol.1"),
        ] {
            let request = Request::builder()
                .uri(path)
                .header(SEC_WEBSOCKET_PROTOCOL, protocol)
                .body(())
                .unwrap();
            assert!(upgrade(&request, Response::new(())).is_err());
        }
    }
}
