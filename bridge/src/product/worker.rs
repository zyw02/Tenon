//! Run a locally approved language process across a TLS link. There is no
//! second registry or message codec here. The worker is the service endpoint.
use super::{
    connectors::{Carrier, Certificates},
    spawn::CommandSpec,
    *,
};
use crate::protocol::{Frame, Hello, Tag};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    id: String,
    peer: String,
    scope: Option<String>,
    address: String,
    tls: Certificates,
    driver: Value,
}
enum Side {
    Listen(TcpListener),
    Dial(String, String),
}
/// A dedicated mTLS endpoint for a bridge/1 runtime using stdio. One
/// authenticated controller owns this application for the life of a connection.
pub struct Worker {
    id: String,
    peer: String,
    scope: String,
    side: Side,
    identity: Tls,
    carrier: Carrier,
    command: CommandSpec,
}
impl Worker {
    /// Paths are relative to this local file. A server name selects dialing.
    /// Without it the worker listens, including on an ephemeral port.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        use std::io::Read;
        let path = path.as_ref().canonicalize()?;
        let root = path.parent().ok_or("missing worker directory")?;
        let mut raw = Vec::new();
        std::fs::File::open(&path)?
            .take(1_048_577)
            .read_to_end(&mut raw)?;
        if raw.len() > 1 << 20 {
            return Err("worker configuration exceeds 1 MiB".into());
        }
        let c: Settings = serde_json::from_slice(&raw)?;
        if !name(&c.id)
            || !name(&c.peer)
            || c.id == c.peer
            || c.scope.as_ref().is_some_and(|s| !valid(s))
        {
            return Err("invalid worker identity".into());
        }
        let (carrier, target) = Carrier::parse(&c.address)?;
        let identity = c.tls.load(root, &c.peer)?;
        #[cfg(feature = "websocket")]
        let identity = if carrier == Carrier::Wss {
            if c.tls.server.is_some() {
                crate::transport::websocket::authority(target)?;
            }
            identity.for_websocket()
        } else {
            identity
        };
        let command = CommandSpec::parse(&c.driver, root)?;
        let side = match c.tls.server {
            Some(server) => {
                tokio_rustls::rustls::pki_types::ServerName::try_from(server.clone())?;
                Side::Dial(target.to_owned(), server)
            }
            None => Side::Listen(TcpListener::bind(target).await?),
        };
        Ok(Self {
            scope: c.scope.unwrap_or_else(|| c.id.clone()),
            id: c.id,
            peer: c.peer,
            carrier,
            identity,
            command,
            side,
        })
    }
    pub fn local_addr(&self) -> Result<Option<std::net::SocketAddr>> {
        match &self.side {
            Side::Listen(l) => Ok(Some(l.local_addr()?)),
            Side::Dial(..) => Ok(None),
        }
    }
    pub async fn once(&self) -> Result<()> {
        let wait = Limits::default().handshake;
        match &self.side {
            Side::Listen(listener) => {
                let (stream, _) = listener.accept().await?;
                let check = |peer: &str| -> Result<()> {
                    if peer != self.peer {
                        return Err("unexpected controller".into());
                    }
                    Ok(())
                };
                match self.carrier {
                    Carrier::Tls => {
                        let (peer, link) = self.identity.accept(stream, wait).await?;
                        check(peer)?;
                        self.serve(link).await
                    }
                    #[cfg(feature = "websocket")]
                    Carrier::Wss => {
                        let (_, link) = crate::transport::websocket::accept(
                            stream,
                            &self.identity,
                            wait,
                            check,
                        )
                        .await?;
                        self.serve(link).await
                    }
                }
            }
            Side::Dial(addr, server) => {
                #[cfg(feature = "websocket")]
                if self.carrier == Carrier::Wss {
                    use crate::transport::websocket;
                    let authority = websocket::authority(addr)?;
                    let link =
                        websocket::connect(&self.peer, &authority, server, &self.identity, wait)
                            .await?;
                    return self.serve(link).await;
                }
                self.serve(
                    self.identity
                        .connect(&self.peer, addr, server, wait)
                        .await?,
                )
                .await
            }
        }
    }
    pub fn run(self) -> Supervisor {
        Supervisor::start(move |stop| async move {
            let mut delay = Duration::from_millis(200);
            loop {
                let start = tokio::time::Instant::now();
                tokio::select! {
                    _=stop.cancelled()=>return Ok(()),
                    result=self.once()=>{
                        if let Err(error)=result{eprintln!("worker session ended: {error}");}
                    },
                }
                if matches!(&self.side, Side::Dial(..)) {
                    if start.elapsed() >= Limits::default().idle {
                        delay = Duration::from_millis(200);
                    }
                    tokio::select! {
                        _=stop.cancelled()=>return Ok(()),
                        _=tokio::time::sleep(delay)=>{}
                    }
                    delay = (delay * 2).min(Duration::from_secs(15));
                }
            }
        })
    }
    async fn serve(&self, mut conn: impl AsyncRead + AsyncWrite + Unpin) -> Result<()> {
        let limits = Limits::default();
        // Authentication and address binding both precede process creation.
        let first = timeout(limits.handshake, Frame::read(&mut conn, 4096)).await??;
        if first.tag != Tag::Hello || first.serial != 0 {
            return Err("worker expected a hello".into());
        }
        let hello: Hello = first.parse()?;
        if hello.protocol != protocol::VERSION
            || hello.sender != self.peer
            || hello.recipient != self.id
            || !valid(&hello.scope)
            || !(1..=protocol::MAX_REVISION).contains(&hello.epoch)
            || hello.max_frame < 1024
        {
            return Err("invalid worker assignment".into());
        }
        let mut child = self.command.child(&self.id, &self.peer, &self.scope)?;
        let mut send = child.stdin.take().ok_or("worker stdin missing")?;
        let mut receive = child.stdout.take().ok_or("worker stdout missing")?;
        let result = async {
            let second = timeout(limits.handshake, async {
                first.write(&mut send, 4096).await?;
                Frame::read(&mut receive, 4096).await
            })
            .await??;
            if second.tag != Tag::Hello || second.serial != 0 {
                return Err("worker greeting missing".into());
            }
            let worker: Hello = second.parse()?;
            if worker.protocol != protocol::VERSION
                || worker.sender != self.id
                || worker.recipient != self.peer
                || worker.scope != self.scope
                || worker.max_frame < 1024
            {
                return Err("incorrect worker identity".into());
            }
            let max = hello.max_frame.min(worker.max_frame).min(16 << 20) as usize;
            timeout(limits.handshake, second.write(&mut conn, 4096)).await??;
            let (mut rx, mut tx) = tokio::io::split(&mut conn);
            let incoming = copy(&mut rx, &mut send, max, limits.idle);
            let outgoing = copy(&mut receive, &mut tx, max, limits.idle);
            tokio::pin!(incoming, outgoing);
            tokio::select! {
                res=&mut incoming=>{res?;timeout(limits.handshake,&mut outgoing).await??;}
                res=&mut outgoing=>{res?;timeout(limits.handshake,&mut incoming).await??;}
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        }
        .await;
        drop(send);
        let _ = timeout(limits.handshake, conn.shutdown()).await;
        let exit = timeout(limits.handshake, child.wait()).await;
        if exit.is_err() {
            child.kill().await?;
        }
        result?;
        if !exit??.success() {
            return Err("worker exited unsuccessfully".into());
        }
        Ok(())
    }
}

async fn copy(
    rx: &mut (impl AsyncRead + Unpin),
    tx: &mut (impl AsyncWrite + Unpin),
    max: usize,
    idle: Duration,
) -> Result<()> {
    loop {
        let f = timeout(idle, Frame::read(rx, max)).await??;
        timeout(idle, f.write(tx, max)).await??;
        if f.tag == Tag::Finish {
            return Ok(());
        }
    }
}
