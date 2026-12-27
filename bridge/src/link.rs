//! The control path reconciles full snapshots. The independently polled
//! data path keeps serving callbacks while a component is being started.
use super::*;
use crate::{
    catalog::Publisher,
    channel::{Address, Wire},
    protocol::*,
};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::timeout,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Product configuration has disabled this connection, including retries.
    pub suspended: bool,
    /// A switch off/on invalidates even a hello already in flight.
    pub activation: u64,
    /// Unique per live attachment in this process.
    pub epoch: u64,
    pub connected: bool,
    /// Received a catalog and confirmation of the initial selection.
    pub ready: bool,
    /// The product scope of the authenticated endpoint.
    pub scope: String,
    /// Service contracts, methods and paths announced by the peer.
    pub services: Vec<RemoteService>,
    pub listeners: Vec<RemoteListener>,
    /// Remote activation aliases exposed to this particular node.
    pub plugins: Vec<String>,
    /// Requested remote components still lacking a dependency or resource.
    pub waiting: Vec<String>,
    /// Local proxy ids excluded by contract or selection conflicts.
    pub declined: Vec<String>,
    /// Configured aliases absent from the remote activation catalog.
    pub unavailable: Vec<String>,
    pub rejected: bool,
    /// Last confirmed activation sequence number on this connection.
    pub revision: u64,
    pub error: Option<String>,
    /// Last classified failure of a managed outbound connection.
    pub dial_failure: Option<DialFailureKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteListener {
    pub topic: String,
    pub mode: String,
    pub path: Vec<String>,
}

/// Read-only metadata, not authority to call a service. The host must
/// still select a compatible local wire contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteService {
    /// Unique only together with the connection epoch. This is metadata,
    /// not an authority to invoke the corresponding method.
    pub lease: u64,
    pub key: String,
    pub name: Option<String>,
    pub major: u16,
    pub minor: u16,
    pub methods: Vec<String>,
    pub path: Vec<String>,
}
impl From<&Offer> for RemoteService {
    fn from(o: &Offer) -> Self {
        Self {
            lease: o.lease,
            key: o.key.service.clone(),
            name: o.key.name.clone(),
            major: o.key.major,
            minor: o.minor,
            methods: o.methods.keys().cloned().collect(),
            path: o.path.clone(),
        }
    }
}

enum Change {
    Put(String, Value),
    Remove(String),
    Replace(Desired),
    Reconcile(Desired),
}
struct Edit {
    change: Change,
    reply: oneshot::Sender<Result<Status>>,
}
type Sender = Mutex<Option<mpsc::Sender<Edit>>>;
pub(crate) struct Port {
    pub policy: Peer,
    desired: Mutex<Desired>,
    status: watch::Sender<Status>,
    commands: Sender,
    current: Mutex<std::sync::Weak<Wire>>,
    attaching: tokio::sync::Mutex<()>,
}
impl Port {
    pub(crate) fn snapshot(&self) -> Status {
        self.status.borrow().clone()
    }
    pub(crate) fn watch(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }
    pub fn new(mut policy: Peer) -> Self {
        let desired = Mutex::new(std::mem::take(&mut policy.desired));
        Self {
            policy,
            desired,
            status: watch::channel(Status::default()).0,
            commands: Default::default(),
            current: Default::default(),
            attaching: Default::default(),
        }
    }
    #[cfg(feature = "routing")]
    pub(crate) async fn wait_for_route(&self) {
        let mut status = self.status.subscribe();
        let _ = status
            .wait_for(|s| s.connected && s.ready && !s.suspended)
            .await;
    }

    #[cfg(feature = "routing")]
    pub(crate) fn route_wire(&self) -> Option<Arc<Wire>> {
        let wire = lock(&self.current).upgrade()?;
        let status = self.status.borrow();
        (status.ready
            && status.connected
            && !status.suspended
            && status.epoch == wire.local.epoch
            && !wire.stop.is_cancelled()
            && !wire.finish.is_cancelled())
        .then_some(wire)
    }

    #[cfg(feature = "routing")]
    pub(crate) fn revoke(&self) {
        if let Some(wire) = lock(&self.current).upgrade() {
            wire.stop.cancel();
        }
    }

    fn open(&self, wire: &Arc<Wire>) -> mpsc::Receiver<Edit> {
        let (tx, rx) = mpsc::channel(1);
        *lock(&self.current) = Arc::downgrade(wire);
        #[cfg(feature = "references")]
        if let Some(scope) = &self.policy.references {
            scope.connected(wire);
        }
        let mut commands = lock(&self.commands);
        *commands = Some(tx);
        self.status.send_modify(|s| {
            *s = Status {
                activation: s.activation,
                epoch: wire.local.epoch,
                connected: true,
                scope: wire.peer.scope.clone(),
                ..Status::default()
            }
        });
        rx
    }
    pub fn failure(&self, error: String) {
        self.record_failure(None, error, None);
    }

    pub(crate) fn failure_at(&self, activation: u64, error: String, kind: DialFailureKind) {
        self.record_failure(Some(activation), error, Some(kind));
    }

    fn record_failure(
        &self,
        activation: Option<u64>,
        error: String,
        kind: Option<DialFailureKind>,
    ) {
        self.status.send_if_modified(|s| {
            if activation.is_some_and(|activation| activation != s.activation)
                || s.connected
                || s.suspended
                || (s.error.as_ref() == Some(&error) && s.dial_failure == kind)
            {
                return false;
            }
            s.error = Some(error);
            s.dial_failure = kind;
            true
        });
    }
    fn close(&self, wire: &Wire) {
        #[cfg(feature = "references")]
        if let Some(scope) = &self.policy.references {
            scope.disconnected(wire);
        }
        let mut commands = lock(&self.commands);
        *commands = None;
        self.status.send_modify(|s| {
            *s = Status {
                activation: s.activation,
                suspended: s.suspended,
                epoch: wire.local.epoch,
                ..Status::default()
            }
        });
    }
    pub(crate) fn begin(&self) -> Result<u64> {
        let status = self.status.borrow();
        if status.suspended {
            return Err("peer suspended by host".into());
        }
        Ok(status.activation)
    }
}

/// An owned, scoped connection. Dropping it schedules revocation. Await
/// close() when the caller needs confirmation that the target was withdrawn.
#[must_use = "keep this connection alive for as long as its grants are required"]
pub struct Connection {
    stop: CancellationToken,
    pub(crate) finish: CancellationToken,
    task: Option<JoinHandle<Result<()>>>,
    status: watch::Receiver<Status>,
    epoch: u64,
    wait: std::time::Duration,
}
impl Drop for Connection {
    fn drop(&mut self) {
        self.stop.cancel()
    }
}
impl Connection {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub async fn ready(&self) -> Result<Status> {
        let mut rx = self.status.clone();
        timeout(self.wait, async {
            loop {
                let current = rx.borrow_and_update().clone();
                if current.suspended || !current.connected || self.epoch != current.epoch {
                    return Err("link lost before synchronization".into());
                }
                if current.ready {
                    return Ok(current);
                }
                rx.changed().await?;
            }
        })
        .await?
    }
    pub async fn wait(mut self) -> Result<()> {
        self.task.take().expect("live link").await?
    }
    pub async fn close(self) -> Result<()> {
        self.finish.cancel();
        self.wait().await
    }
}

impl Node {
    /// Only fixed peers from the local configuration. Dynamic members are separate.
    pub fn peers(&self) -> impl Iterator<Item = &str> {
        self.0.peers.keys().map(String::as_str)
    }
    /// Point-in-time transport charges. Provider concurrency and queues remain
    /// visible through the ordinary kernel service handles.
    pub fn link_load(&self, id: &str) -> Result<Option<channel::LinkLoad>> {
        Ok(lock(&self.0.port(id)?.current).upgrade().map(|w| w.load()))
    }
    pub fn status(&self, id: &str) -> Result<Status> {
        Ok(self.0.port(id)?.snapshot())
    }
    /// Observe the latest peer state without polling. Slow receivers see
    /// the latest snapshot. There is no per-update message backlog.
    pub fn watch(&self, id: &str) -> Result<watch::Receiver<Status>> {
        Ok(self.0.port(id)?.watch())
    }
    pub async fn wait_ready(&self, id: &str) -> Result<Status> {
        let mut rx = self.0.port(id)?.status.subscribe();
        timeout(self.limits().timeout, async {
            loop {
                let current = rx.borrow_and_update().clone();
                if !current.suspended && current.ready && current.connected {
                    return Ok(current);
                }
                rx.changed().await?;
            }
        })
        .await?
    }
    /// Close one configured link and suppress further admissions. Keep the
    /// desired remote selection; never replay application calls on resume.
    /// Repeating the same operation also waits for a prior retirement.
    pub async fn set_peer_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        #[cfg(feature = "routing")]
        if !self.0.peers.contains_key(id) {
            return Err("update the membership snapshot for a routing member".into());
        }
        self.toggle_peer(id, enabled).await
    }

    pub(crate) async fn toggle_peer(&self, id: &str, enabled: bool) -> Result<()> {
        let port = self.0.port(id)?;
        let _guard = timeout(self.limits().handshake, port.attaching.lock()).await?;
        let suspended = port.status.borrow().suspended;
        if suspended && enabled {
            let retiring = lock(&port.current).upgrade();
            if let Some(old) = retiring {
                timeout(self.limits().timeout, old.retired.cancelled()).await?;
            }
        }
        if suspended == enabled {
            let next = port
                .status
                .borrow()
                .activation
                .checked_add(1)
                .ok_or("peer activation exhausted")?;
            port.status.send_modify(|s| {
                s.activation = next;
                s.suspended = !enabled;
                s.error = None;
                s.dial_failure = None;
            });
        }
        if !enabled {
            let retiring = lock(&port.current).upgrade();
            if let Some(old) = retiring {
                old.finish.cancel();
                timeout(self.limits().timeout, old.retired.cancelled()).await?;
            }
        }
        Ok(())
    }
    /// Activate or update one authorized component under its remote alias.
    /// Successful requests become the new desired state for future connections.
    pub async fn deploy(&self, id: &str, alias: &str, config: Value) -> Result<Status> {
        self.deploy_at(id, alias, config, None).await
    }

    pub(crate) async fn deploy_at(
        &self,
        id: &str,
        alias: &str,
        config: Value,
        epoch: Option<u64>,
    ) -> Result<Status> {
        if !valid(alias) || !self.fits(&config)? {
            return Err("invalid deployment request".into());
        }
        self.change(id, Change::Put(alias.into(), config), epoch)
            .await
    }
    pub async fn unmount(&self, id: &str, alias: &str) -> Result<Status> {
        if !valid(alias) {
            return Err("invalid deployment alias".into());
        }
        self.change(id, Change::Remove(alias.into()), None).await
    }
    /// Replace one peer's entire selection with a single target commit.
    /// No filesystem paths or plugin binaries are accepted as factories.
    pub async fn set_remote_target(
        &self,
        id: &str,
        rows: BTreeMap<String, Value>,
    ) -> Result<Status> {
        if rows.keys().any(|key| !valid(key)) || !self.fits(&rows)? {
            return Err("invalid remote target".into());
        }
        self.change(id, Change::Replace(rows), None).await
    }
    fn fits(&self, value: &impl serde::Serialize) -> Result<bool> {
        Ok(rules::room(
            HEADER,
            serde_json::to_vec(value)?.len(),
            self.limits().max_frame,
        ))
    }
    /// Last confirmed selection or the host's initial requested configuration.
    pub fn remote_target(&self, id: &str) -> Result<BTreeMap<String, Value>> {
        Ok(lock(&self.0.port(id)?.desired).clone())
    }
    /// Store a product selection while disconnected. Opening a link and
    /// staging rows are ordered by the same lock. A connected peer still
    /// has to acknowledge an edit before it can replace the desired state.
    pub(crate) async fn configure_remote(&self, id: &str, rows: Desired) -> Result<Option<Status>> {
        if rows.keys().any(|k| !valid(k)) || !self.fits(&rows)? {
            return Err("invalid remote selection".into());
        }
        let port = self.0.port(id)?;
        {
            let commands = lock(&port.commands);
            if commands.is_none() {
                *lock(&port.desired) = rows;
                return Ok(None);
            }
        }
        self.change(id, Change::Reconcile(rows), None)
            .await
            .map(Some)
    }

    /// A dedicated session resets only the desired selection for the exact
    /// connection it just retired. A newer connection owns its own target.
    #[cfg(feature = "tls")]
    pub(crate) fn clear_closed_target(&self, id: &str, epoch: u64) -> Result<()> {
        let port = self.0.port(id)?;
        let commands = lock(&port.commands);
        if commands.is_some() || port.status.borrow().epoch != epoch {
            return Err("connection changed while clearing its retired selection".into());
        }
        lock(&port.desired).clear();
        Ok(())
    }

    async fn change(&self, id: &str, change: Change, epoch: Option<u64>) -> Result<Status> {
        let port = self.0.port(id)?;
        port.begin()?;
        let sender = {
            let commands = lock(&port.commands);
            if epoch.is_some_and(|epoch| epoch != port.status.borrow().epoch) {
                return Err("connection changed before deployment".into());
            }
            commands.clone().ok_or("peer disconnected")?
        };
        let (tx, rx) = oneshot::channel();
        let edit = Edit { change, reply: tx };
        timeout(self.limits().timeout, async {
            sender.send(edit).await.map_err(|_| "link closed")?;
            rx.await.map_err(|_| OutcomeUnknown)?
        })
        .await
        .map_err(|_| OutcomeUnknown)?
    }

    /// The calling host must have already verified the peer (for example,
    /// with an inherited socket pair). Never pass an unauthenticated TCP socket.
    pub async fn attach_authenticated<T>(&self, id: &str, stream: T) -> Result<Connection>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.attach_port(self.0.port(id)?, stream).await
    }

    pub(crate) async fn attach_port<T>(&self, port: Arc<Port>, stream: T) -> Result<Connection>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.attach_port_at(port, stream, None).await
    }

    pub(crate) async fn attach_port_at<T>(
        &self,
        port: Arc<Port>,
        stream: T,
        expected_activation: Option<u64>,
    ) -> Result<Connection>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let activation = port.begin()?;
        if expected_activation.is_some_and(|expected| expected != activation) {
            return Err("peer changed during handshake".into());
        }
        let id = port.policy.id.clone();
        let mut limits = self.limits();
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let epoch = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |x| {
                (x <= MAX_REVISION).then_some(x + 1)
            })
            .map_err(|_| "link epoch exhausted")?;
        let local = Address {
            id: self.id().into(),
            scope: self.scope().into(),
            epoch,
        };
        let hello = Frame::control(
            Tag::Hello,
            0,
            &Hello {
                sender: self.id().into(),
                recipient: id.clone(),
                scope: local.scope.clone(),
                epoch,
                protocol: VERSION.into(),
                max_frame: limits.max_frame as u32,
            },
        )?;
        let (mut rx, mut tx) = tokio::io::split(stream);
        let ((), first) = timeout(limits.handshake, async {
            tokio::try_join!(hello.write(&mut tx, limits.max_frame), async {
                Frame::read(&mut rx, limits.max_frame.min(4096))
                    .await
                    .map_err(|error| {
                        if error.is::<std::io::Error>() {
                            error
                        } else {
                            DialFailureKind::Protocol.handshake(error)
                        }
                    })
            })
        })
        .await??;
        if first.tag != Tag::Hello || first.serial != 0 {
            return Err(DialFailureKind::Protocol.handshake("missing bridge handshake"));
        }
        let remote: Hello = first
            .parse()
            .map_err(|error| DialFailureKind::Protocol.handshake(error))?;
        if remote.protocol != VERSION
            || !valid(&remote.scope)
            || !(1..=MAX_REVISION).contains(&remote.epoch)
            || remote.max_frame < 1024
        {
            return Err(DialFailureKind::Protocol.handshake("incompatible bridge handshake"));
        }
        if remote.sender != id
            || remote.recipient != local.id
            || port
                .policy
                .scope
                .as_ref()
                .is_some_and(|scope| *scope != remote.scope)
        {
            return Err(
                DialFailureKind::Authentication.handshake("unexpected Bridge peer or scope")
            );
        }
        limits.max_frame = limits.max_frame.min(remote.max_frame as usize);
        let peer = Address {
            id: id.clone(),
            scope: remote.scope,
            epoch: remote.epoch,
        };
        let (wire, frames) = Wire::new(local, peer, limits, self.0.deadline_clock_skew);
        #[cfg(feature = "routing")]
        if !self.0.peers.contains_key(&id) {
            wire.membership
                .set(crate::routing::MemberPermit::new(self, &port))
                .map_err(|_| "duplicate wire grant")?;
        }
        // Check the authenticated identity, scope and complete hello before
        // letting a replacement displace a live session. Serialize admission
        // per peer so two simultaneous reconnects cannot both publish.
        let _opening = timeout(limits.handshake, port.attaching.lock()).await?;
        #[cfg(feature = "routing")]
        if !Arc::ptr_eq(&port, &self.0.port(&id)?) || !self.0.members.admitting(&id) {
            return Err("peer withdrawn during handshake".into());
        }
        {
            let current = port.status.borrow();
            if !rules::admit_link(activation, current.activation, current.suspended) {
                return Err("peer changed during handshake".into());
            }
        }
        let previous = lock(&port.current).upgrade();
        if let Some(previous) = previous {
            if !previous.stop.is_cancelled() && !previous.finish.is_cancelled() {
                if !port.policy.takeover || previous.local.epoch >= wire.local.epoch {
                    return Err("peer already connected".into());
                }
                previous.stop.cancel();
            }
            timeout(limits.handshake, previous.retired.cancelled()).await?;
        }
        timeout(limits.handshake, self.0.join(&wire)).await??;
        let changes = port.open(&wire);
        #[cfg(feature = "routing")]
        if !wire.admitting() {
            wire.stop.cancel();
        }
        let status = port.status.subscribe();
        let stop = wire.stop.clone();
        let finish = wire.finish.clone();
        let node = self.clone();
        let task = tokio::spawn(async move {
            use futures_util::FutureExt;
            let session = run(node.clone(), wire.clone(), rx, tx, frames, changes);
            let result = std::panic::AssertUnwindSafe(session)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err("bridge session panicked".into()));
            wire.shutdown();
            if let Some(bus) = &node.0.bus {
                bus.detach(&wire);
                node.0.refresh_catalogs();
            }
            let port = node.0.port(&id)?;
            port.close(&wire);
            #[cfg(feature = "routing")]
            node.0.members.link_changed(&wire, None);
            let cleanup = node.0.withdraw(&wire).await;
            let result = cleanup.and(result);
            if let Err(e) = &result {
                port.failure(e.to_string())
            }
            *lock(&port.current) = Default::default();
            wire.retired.cancel();
            result
        });
        Ok(Connection {
            stop,
            finish,
            task: Some(task),
            status,
            epoch,
            wait: limits.timeout,
        })
    }
}

async fn run(
    node: Node,
    wire: Arc<Wire>,
    rx: impl AsyncRead + Unpin,
    tx: impl AsyncWrite + Unpin,
    mut frames: mpsc::Receiver<Frame>,
    changes: mpsc::Receiver<Edit>,
) -> Result<()> {
    // One small buffer in each direction coalesces the fixed header and
    // ordinary S3 messages without delaying completion of an individual frame.
    let capacity = wire.limits.max_frame.min(4096);
    let rx = tokio::io::BufReader::with_capacity(capacity, rx);
    let mut tx = tokio::io::BufWriter::with_capacity(capacity, tx);
    let (control, ctl) = mpsc::channel(16);
    let (events, mut notifications) = mpsc::channel::<Frame>(wire.limits.pending);
    if let Some(bus) = &node.0.bus {
        bus.bind(&node, &wire)?;
    }
    let writer = async {
        loop {
            // Finish only between complete frames. Dropping the handle or
            // losing the transport still causes immediate cancellation.
            let frame = tokio::select! {
                biased;
                _ = wire.finish.cancelled() => {
                    let frame = Frame::new(Tag::Finish, 1, 0, vec![]);
                    return frame.write(&mut tx, wire.limits.max_frame).await;
                }
                next = frames.recv() => next.ok_or("writer stopped")?,
            };
            timeout(
                wire.limits.idle,
                frame.write(&mut tx, wire.limits.max_frame),
            )
            .await??;
        }
    };
    let pulse = async {
        let mut n = 0_u64;
        loop {
            tokio::time::sleep(wire.limits.heartbeat).await;
            n = n.checked_add(1).ok_or("heartbeat exhausted")?;
            wire.transmit(Frame::new(Tag::Ping, n, 0, vec![]))?;
        }
    };
    // Either application path can enter synchronous plugin code. Its
    // callback must not wait for I/O polled by the very same Tokio task.
    let mut applications = tokio::task::JoinSet::new();
    {
        let (node, wire) = (node.clone(), wire.clone());
        applications.spawn(async move { coordinate(&node, &wire, ctl, changes).await });
    }
    if node.0.bus.is_some() {
        let (node, wire) = (node.clone(), wire.clone());
        applications.spawn(async move {
            let bus = node.0.bus.as_ref().ok_or("no events accepted")?;
            while let Some(frame) = notifications.recv().await {
                let seq = frame.serial;
                channel::IN_NOTIFICATION
                    .scope(wire.local.epoch, bus.deliver(&node, &wire, frame))
                    .await?;
                wire.delivered
                    .get_or_init(|| watch::channel(0).0)
                    .send_replace(seq);
            }
            Ok(())
        });
    } else {
        drop(notifications);
    }
    let mut jobs = tokio::task::JoinSet::new();
    // Finish is a two-way barrier. A successful local flush does not imply
    // the peer has read the frame. Keep draining the other direction until
    // both ends have sent their marker, including simultaneous close().
    let duplex = async {
        tokio::try_join!(reader(&wire, rx, &control, &events, &mut jobs), writer)?;
        Ok(())
    };
    let closing = async {
        wire.finish.cancelled().await;
        tokio::time::sleep(wire.limits.handshake).await;
        Err("peer did not complete the close handshake".into())
    };
    let result = tokio::select! {
        _=wire.stop.cancelled()=>Ok(()),
        r=duplex=>r,
        r=closing=>r,
        Some(r)=applications.join_next()=>r?,
        r=pulse=>r,
    };
    let graceful = result.is_ok() && wire.finish.is_cancelled() && !wire.stop.is_cancelled();
    wire.stop.cancel();
    applications.shutdown().await;
    jobs.shutdown().await;
    if graceful {
        let _ = timeout(wire.limits.handshake, tx.shutdown()).await;
    }
    result
}

async fn reader(
    wire: &Arc<Wire>,
    mut rx: impl AsyncRead + Unpin,
    ctrl: &mpsc::Sender<Frame>,
    events: &mpsc::Sender<Frame>,
    jobs: &mut tokio::task::JoinSet<Result<()>>,
) -> Result<()> {
    let mut seq = 0;
    let mut event = 0u64;
    loop {
        let read = timeout(
            wire.limits.idle,
            Frame::read(&mut rx, wire.limits.max_frame),
        );
        tokio::pin!(read);
        let mut f = loop {
            // A job completion must never cause an unfinished frame to be
            // discarded. The timeout covers the entire frame, not each byte.
            tokio::select! {biased;
                Some(result)=jobs.join_next(),if !jobs.is_empty()=>{result??;}
                res=&mut read=>break res??,
            }
        };
        if f.serial == 0 {
            return Err("invalid frame number".into());
        }
        if f.tag == Tag::Finish {
            if !f.data.is_empty() || f.serial != 1 {
                return Err("invalid close marker".into());
            }
            wire.finish.cancel();
            return Ok(());
        }
        if wire.finish.is_cancelled() {
            // Frames already on the wire may precede the close acknowledgement.
            // Never admit new work or write another reply after our marker.
            continue;
        }
        // Stop admitting new work as soon as the source is withdrawn.
        // Responses, cancellation and link shutdown still have to drain.
        if matches!(f.tag, Tag::Request | Tag::Notify | Tag::Desired) && !wire.admitting() {
            return Err("routing source withdrawn".into());
        }
        match f.tag {
            Tag::Request => {
                if f.serial <= seq {
                    return Err("replayed service request".into());
                }
                seq = f.serial;
                if let Some(job) = wire.accept(f, event)? {
                    jobs.spawn(async move { job.run(None).await });
                }
            }
            Tag::Response => wire.response(f)?,
            Tag::Cancel => wire.cancel(f)?,
            Tag::Notify => {
                if event.checked_add(1) != Some(f.serial) {
                    return Err("out of order event".into());
                }
                event = f.serial;
                wire.charge_incoming(&mut f)?;
                events
                    .try_send(f)
                    .map_err(|_| "event receiver overloaded")?;
            }
            Tag::Catalog | Tag::Desired | Tag::Ack => {
                wire.charge_incoming(&mut f)?;
                ctrl.try_send(f)
                    .map_err(|_| "control receiver overloaded")?;
            }
            Tag::Ping if f.data.is_empty() => {
                wire.transmit(Frame::new(Tag::Pong, f.serial, 0, vec![]))?
            }
            Tag::Pong if f.data.is_empty() => {}
            _ => return Err("invalid session frame".into()),
        }
    }
}

mod coordinator;
use coordinator::coordinate;
