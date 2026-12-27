//! A bounded duplex multiplexer. A callback is polled by the originating
//! exchange, so it can borrow the real SDK Parent. A peer cannot synthesize it.
use super::*;
#[cfg(feature = "references")]
use crate::relay::grants::{Budget, Cleanup, Observation};
use crate::{
    catalog::Inbound,
    protocol::{Frame, Tag},
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use kernel::ScheduleError;
use plugin_sdk::{
    ServiceFuture,
    channel::{Exchange, Identity, Parent},
    envelope::{Body, Envelope, Failure, Outcome, PROTOCOL_VERSION, ReceivedEnvelope, Stage},
};
use std::{
    collections::VecDeque,
    sync::Weak,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

tokio::task_local! {
    // A synchronous observer can itself call its peer. Callbacks on that
    // stack must not wait for the observer that is driving them.
    pub(crate) static IN_NOTIFICATION: u64;
}

#[derive(Clone)]
pub(crate) struct Address {
    pub id: String,
    pub scope: String,
    pub epoch: u64,
}
impl Address {
    pub fn identity(&self) -> Result<Identity> {
        Identity::new(&self.id, &self.scope, self.epoch)
    }
    pub fn check(&self, e: &Envelope) -> Result<()> {
        if self.id != e.source || self.scope != e.scope_id || self.epoch != e.revision {
            return Err("wrong sender, scope or epoch".into());
        }
        Ok(())
    }
    pub fn message(&self, version: String, body: Body) -> Envelope {
        Envelope {
            protocol_version: PROTOCOL_VERSION.into(),
            source: self.id.clone(),
            scope_id: self.scope.clone(),
            revision: self.epoch,
            version,
            body,
        }
    }
}

// A normal call allocates no per-parent channel buffer. All queued callbacks
// are already charged to the same bounded inbound call and byte counters.
#[derive(Default)]
struct Callbacks {
    queue: Mutex<VecDeque<Job>>,
    ready: Notify,
}
impl Callbacks {
    fn push(&self, job: Job) {
        lock(&self.queue).push_back(job);
        self.ready.notify_one();
    }
    async fn next(&self) -> Job {
        loop {
            if let Some(job) = lock(&self.queue).pop_front() {
                return job;
            }
            self.ready.notified().await;
        }
    }
}
struct Slot {
    seq: u64,
    lease: u64,
    version: String,
    response: oneshot::Sender<(Envelope, OwnedSemaphorePermit)>,
    callbacks: Arc<Callbacks>,
    cancelled: bool,
    #[cfg(feature = "references")]
    observe: Option<Observation>,
    #[cfg(feature = "references")]
    maintenance: bool,
}
#[cfg(feature = "references")]
struct Orphan {
    seq: u64,
    lease: u64,
    version: String,
    observe: Observation,
}
#[derive(Default)]
struct Pending {
    seq: u64,
    calls: BTreeMap<String, Slot>,
    #[cfg(feature = "references")]
    orphans: BTreeMap<String, Orphan>,
    #[cfg(feature = "references")]
    maintenance: bool,
}

#[derive(Clone)]
struct Incoming {
    lease: u64,
    seq: u64,
    version: String,
    endpoint: Arc<dyn Inbound>,
    cancelled: CancellationToken,
}
/// Gauges cover encoded bytes, not the allocator or TLS buffers. Samples
/// across directions are non-blocking observations, not a transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkLoad {
    pub epoch: u64,
    pub sent: u64,
    pub outgoing: usize,
    pub incoming: usize,
    pub advertised: usize,
    pub inbound_bytes: usize,
    pub outbound_bytes: usize,
}
pub(crate) struct Wire {
    #[cfg(feature = "references")]
    pub(crate) relay_grants: Arc<Budget>,
    #[cfg(feature = "references")]
    pub(crate) reference_cleanup: Cleanup,
    #[cfg(feature = "routing")]
    pub membership: std::sync::OnceLock<crate::routing::MemberPermit>,
    #[cfg(feature = "routing")]
    pub routes: Mutex<BTreeMap<String, crate::routing::GatewayOffer>>,
    driver: Option<tokio::runtime::Handle>,
    pub local: Address,
    pub peer: Address,
    pub limits: Limits,
    deadline_clock_skew: Duration,
    pub stop: CancellationToken,
    pub finish: CancellationToken,
    pub retired: CancellationToken,
    pub steps: events::Steps,
    pub inbox: Mutex<Option<Arc<dyn Inbound>>>,
    pub exports: Mutex<BTreeMap<u64, Arc<dyn Inbound>>>,
    tx: mpsc::Sender<Frame>,
    bytes: Arc<Semaphore>,
    reply_bytes: Arc<Semaphore>,
    rx_bytes: Arc<Semaphore>,
    rx_control: Arc<Semaphore>,
    rx_reply: Arc<Semaphore>,
    tx_control: Arc<Semaphore>,
    pending: Mutex<Pending>,
    active: Mutex<BTreeMap<String, Incoming>>,
    pub(crate) notify: Mutex<u64>,
    // One high-water mark per connection, allocated only on first use.
    pub(crate) delivered: std::sync::OnceLock<tokio::sync::watch::Sender<u64>>,
}
impl Wire {
    pub(crate) fn admitting(&self) -> bool {
        #[cfg(feature = "routing")]
        if let Some(permit) = self.membership.get() {
            return permit.current(&self.peer.id);
        }
        true
    }
    pub fn new(
        local: Address,
        peer: Address,
        limits: Limits,
        deadline_clock_skew: Duration,
    ) -> (Arc<Self>, mpsc::Receiver<Frame>) {
        // Only requests and fire-and-forget notifications consume the normal
        // write allowance. Reserve room for replies, revocations and cancels.
        let (tx, rx) = mpsc::channel(limits.pending * 2 + 16);
        (
            Arc::new(Self {
                #[cfg(feature = "references")]
                relay_grants: Arc::new(Budget::new(limits.pending)),
                #[cfg(feature = "references")]
                reference_cleanup: Cleanup::default(),
                #[cfg(feature = "routing")]
                routes: Default::default(),
                #[cfg(feature = "routing")]
                membership: Default::default(),
                driver: tokio::runtime::Handle::try_current().ok(),
                local,
                peer,
                limits,
                deadline_clock_skew,
                stop: CancellationToken::new(),
                finish: CancellationToken::new(),
                retired: CancellationToken::new(),
                exports: Default::default(),
                inbox: Default::default(),
                steps: Default::default(),
                tx,
                bytes: Arc::new(Semaphore::new(limits.buffered_bytes)),
                reply_bytes: Arc::new(Semaphore::new(limits.buffered_bytes)),
                rx_bytes: Arc::new(Semaphore::new(limits.buffered_bytes)),
                rx_reply: Arc::new(Semaphore::new(limits.buffered_bytes)),
                rx_control: Arc::new(Semaphore::new(limits.buffered_bytes)),
                tx_control: Arc::new(Semaphore::new(limits.buffered_bytes)),
                pending: Default::default(),
                active: Default::default(),
                notify: Default::default(),
                delivered: Default::default(),
            }),
            rx,
        )
    }
    pub fn load(&self) -> LinkLoad {
        let (sent, outgoing) = {
            let p = lock(&self.pending);
            (p.seq, p.calls.len())
        };
        let incoming = lock(&self.active).len();
        let advertised = lock(&self.exports).len();
        let used = |s: &Semaphore| self.limits.buffered_bytes - s.available_permits();
        LinkLoad {
            epoch: self.local.epoch,
            sent,
            outgoing,
            incoming,
            advertised,
            inbound_bytes: used(&self.rx_bytes) + used(&self.rx_reply) + used(&self.rx_control),
            outbound_bytes: used(&self.bytes) + used(&self.reply_bytes) + used(&self.tx_control),
        }
    }
    pub fn drive<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let driver = self.driver.as_ref().ok_or("missing link runtime")?;
        crate::drive_sync(driver, work)
    }
    pub fn shutdown(&self) {
        self.stop.cancel();
        let mut pending = lock(&self.pending);
        let calls = std::mem::take(&mut pending.calls);
        #[cfg(feature = "references")]
        let orphans = {
            pending.maintenance = false;
            std::mem::take(&mut pending.orphans)
        };
        drop(pending);
        drop(calls);
        #[cfg(feature = "references")]
        drop(orphans);
        if let Some(inbox) = lock(&self.inbox).take() {
            inbox.shutdown();
        }
        let endpoints = std::mem::take(&mut *lock(&self.exports));
        for endpoint in endpoints.values() {
            endpoint.shutdown()
        }
        let active = lock(&self.active).values().cloned().collect::<Vec<_>>();
        for call in active {
            call.cancelled.cancel();
            call.endpoint.shutdown()
        }
    }
    pub fn charge_incoming(&self, frame: &mut Frame) -> Result<()> {
        let pool = if matches!(frame.tag, Tag::Request | Tag::Notify) {
            &self.rx_bytes
        } else {
            &self.rx_control
        };
        frame.charge = Some(
            pool.clone()
                .try_acquire_many_owned(u32::try_from(frame.size())?)
                .map_err(|_| ScheduleError::QueueFull)?,
        );
        Ok(())
    }
    pub fn transmit(&self, mut f: Frame) -> Result<()> {
        if self.stop.is_cancelled() {
            return Err("disconnected bridge".into());
        }
        if f.size() > self.limits.max_frame {
            return Err("bridge frame too large".into());
        }
        let bytes = if matches!(f.tag, Tag::Request | Tag::Notify) {
            if self.finish.is_cancelled() {
                return Err("closing bridge".into());
            }
            if self.tx.capacity() <= self.limits.pending + 8 {
                return Err(ScheduleError::QueueFull.into());
            }
            &self.bytes
        } else {
            &self.tx_control
        };
        f.charge = Some(
            bytes
                .clone()
                .try_acquire_many_owned(u32::try_from(f.size())?)
                .map_err(|_| ScheduleError::QueueFull)?,
        );
        self.tx
            .try_send(f)
            .map_err(|_| ScheduleError::QueueFull.into())
    }
    async fn reply(&self, mut f: Frame, id: &str, version: &str) -> Result<()> {
        // Never park a fully encoded result outside the byte budget. A
        // saturated receiver may recover later, but execution already took
        // place and retrying it automatically would be unsafe.
        let error = if !rules::room(protocol::HEADER, f.data.len(), self.limits.max_frame) {
            Some("result_too_large")
        } else if let Ok(permit) = self
            .reply_bytes
            .clone()
            .try_acquire_many_owned(u32::try_from(f.size())?)
        {
            f.charge = Some(permit);
            None
        } else {
            Some("response_queue_full")
        };
        if let Some(code) = error {
            let response = self.local.message(
                version.to_owned(),
                Body::Response(Outcome::Error {
                    request_id: id.to_owned(),
                    error: Failure {
                        code: code.into(),
                        message: code.into(),
                        stage: Stage::Execution,
                        started: None,
                    },
                }),
            );
            f.data = response.encode()?;
            return self.required(f);
        }
        let send = async {
            self.tx.send(f).await.map_err(|_| "disconnected bridge")?;
            Ok(())
        };
        tokio::select! {
            _=self.stop.cancelled()=>Err(OutcomeUnknown.into()),
            r=tokio::time::timeout(self.limits.idle,send)=>r.map_err(|_|{self.stop.cancel();OutcomeUnknown})?
        }
    }
    pub fn control(&self, tag: Tag, serial: u64, body: &impl serde::Serialize) -> Result<()> {
        self.transmit(Frame::control(tag, serial, body)?)
    }
    fn required(&self, frame: Frame) -> Result<()> {
        self.transmit(frame).inspect_err(|_| self.stop.cancel())
    }
    fn send_cancel(&self, id: &str, remove: bool) {
        let cancel = {
            let mut outgoing = lock(&self.pending);
            let Some(call) = outgoing.calls.get_mut(id) else {
                return;
            };
            #[cfg(feature = "references")]
            if call
                .observe
                .as_ref()
                .is_some_and(Observation::creates_grant)
            {
                // Once submitted, observe the independent grant's receipt
                // even when its waiter has gone. Keep ordinary call capacity
                // available and never queue callbacks to an abandoned waiter.
                call.cancelled = true;
                if remove {
                    let mut call = outgoing.calls.remove(id).expect("occupied");
                    outgoing.orphans.insert(
                        id.into(),
                        Orphan {
                            seq: call.seq,
                            lease: call.lease,
                            version: std::mem::take(&mut call.version),
                            observe: call.observe.take().expect("reference observation"),
                        },
                    );
                    drop(outgoing);
                    drop(call);
                }
                return;
            }
            let cancel = (!std::mem::replace(&mut call.cancelled, true))
                .then(|| (call.seq, call.lease, call.version.clone()));
            let old = if remove {
                outgoing.calls.remove(id)
            } else {
                None
            };
            #[cfg(feature = "references")]
            if old.as_ref().is_some_and(|slot| slot.maintenance) {
                outgoing.maintenance = false;
            }
            drop(outgoing);
            drop(old);
            cancel
        };
        if let Some((seq, lease, version)) = cancel {
            let msg = self.local.message(
                version,
                Body::Cancel {
                    request_id: id.into(),
                },
            );
            if msg
                .encode()
                .and_then(|data| self.required(Frame::new(Tag::Cancel, seq, lease, data)))
                .is_err()
            {
                self.stop.cancel();
            }
        }
    }
    pub fn response(&self, frame: Frame) -> Result<()> {
        let msg = Envelope::decode(&frame.data)?;
        self.peer.check(&msg)?;
        let Body::Response(Outcome::Ok { request_id, .. } | Outcome::Error { request_id, .. }) =
            &msg.body
        else {
            return Err("response expected".into());
        };
        let mut pending = lock(&self.pending);
        if let Some(slot) = pending.calls.get(request_id) {
            if !rules::matches_grant(
                slot.lease,
                frame.lease,
                slot.seq == frame.serial && slot.version == msg.version,
            ) {
                return Err("wrong response binding".into());
            }
            let slot = pending.calls.remove(request_id).expect("occupied");
            #[cfg(feature = "references")]
            if slot.maintenance {
                pending.maintenance = false;
            }
            drop(pending);
            // Hold the receive charge until the caller consumes the result.
            // On saturation release only this waiter as outcome-unknown.
            let charge = self
                .rx_reply
                .clone()
                .try_acquire_many_owned(u32::try_from(frame.size())?);
            #[cfg(feature = "references")]
            if let Some(observe) = slot.observe {
                let deliver = !slot.cancelled && !slot.response.is_closed() && charge.is_ok();
                let discarded = observe.creates_grant()
                    && !deliver
                    && matches!(msg.body, Body::Response(Outcome::Ok { .. }));
                if observe.receive(&msg.body, deliver).is_err() || discarded {
                    return Ok(());
                }
            }
            if let Ok(charge) = charge {
                let _ = slot.response.send((msg, charge));
            }
            return Ok(());
        }
        #[cfg(feature = "references")]
        if let Some(orphan) = pending.orphans.get(request_id) {
            if !rules::matches_grant(
                orphan.lease,
                frame.lease,
                orphan.seq == frame.serial && orphan.version == msg.version,
            ) {
                return Err("wrong orphan response binding".into());
            }
            let orphan = pending.orphans.remove(request_id).expect("occupied");
            drop(pending);
            let _ = orphan.observe.receive(&msg.body, false);
        }
        // Late replies to a dropped future never enter another request.
        Ok(())
    }
    pub fn cancel(&self, frame: Frame) -> Result<()> {
        let msg = Envelope::decode(&frame.data)?;
        self.peer.check(&msg)?;
        let Body::Cancel { request_id } = msg.body else {
            return Err("cancel expected".into());
        };
        let call = lock(&self.active).get(&request_id).cloned();
        if let Some(call) = call {
            if !rules::matches_grant(
                call.lease,
                frame.lease,
                call.seq == frame.serial && call.version == msg.version,
            ) {
                return Err("wrong cancellation binding".into());
            }
            call.cancelled.cancel();
            call.endpoint.cancel(&frame.data)?;
        }
        Ok(())
    }
    fn reject(&self, seq: u64, lease: u64, version: &str, id: &str, code: &str) -> Result<()> {
        let e = self.local.message(
            version.into(),
            Body::Response(Outcome::Error {
                request_id: id.into(),
                error: Failure {
                    code: code.into(),
                    message: code.into(),
                    stage: Stage::Admission,
                    started: Some(false),
                },
            }),
        );
        self.required(Frame::new(Tag::Response, seq, lease, e.encode()?))
    }
    pub fn accept(self: &Arc<Self>, mut f: Frame, previous_notice: u64) -> Result<Option<Job>> {
        let accepted = Instant::now();
        let msg = ReceivedEnvelope::decode(&f.data)?;
        self.peer.check(msg.message())?;
        let Body::Request {
            request_id,
            parent_request_id,
            method,
            deadline,
            payload,
            ..
        } = &msg.message().body
        else {
            return Err("request expected".into());
        };
        let id = request_id.clone();
        let version = msg.message().version.clone();
        if !valid(&id) || version.len() > 32 {
            return Err("invalid request identifier".into());
        }
        let seq = f.serial;
        let lease = f.lease;
        let reject = |code: &str| self.reject(seq, lease, &version, &id, code).map(|_| None);
        let mut end = accepted + self.limits.timeout;
        if let Some(remote) = deadline {
            let now = Instant::now();
            let wall = SystemTime::now().duration_since(UNIX_EPOCH)?;
            let Some(remaining) =
                remote_budget(*remote, wall, self.deadline_clock_skew, self.limits.timeout)
            else {
                return reject("deadline_exceeded");
            };
            end = end.min(now + remaining);
        }
        // Ordered notifications have only one ingress. A caller cannot use
        // the asynchronous inbox to skip the stream sequence check.
        if lease == events::INBOX && method == "deliver" && payload.get("sequence").is_some() {
            return reject("unexpected_notification");
        }
        if lease == events::INBOX
            && method == "proceed"
            && !self.steps.allows(payload, parent_request_id.as_deref())
        {
            return reject("unknown_parent");
        }
        let dest = if lease == events::INBOX {
            lock(&self.inbox).clone()
        } else {
            lock(&self.exports).get(&lease).cloned()
        };
        let Some(endpoint) = dest else {
            return reject("revoked");
        };
        let parent = if let Some(p) = parent_request_id {
            let Some(cb) = lock(&self.pending)
                .calls
                .get(p)
                .filter(|s| !s.cancelled)
                .map(|s| s.callbacks.clone())
            else {
                return reject("unknown_parent");
            };
            Some(cb)
        } else {
            None
        };
        if self.charge_incoming(&mut f).is_err() {
            return reject("queue_full");
        }
        let grant = Incoming {
            seq,
            lease,
            version: version.clone(),
            endpoint,
            cancelled: CancellationToken::new(),
        };
        {
            let mut active = lock(&self.active);
            if active.contains_key(&id) {
                return Err("duplicate active request".into());
            }
            if !rules::room(active.len(), 1, self.limits.pending) {
                return reject("queue_full");
            }
            active.insert(id.clone(), grant.clone());
        }
        let job = Job {
            after: if lease == events::INBOX && method == "deliver" {
                previous_notice
            } else {
                0
            },
            owner: Arc::downgrade(self),
            grant,
            id: id.clone(),
            msg: Some(msg),
            deadline: end,
            _permit: f.charge.take(),
        };
        if let Some(cb) = parent {
            cb.push(job);
            Ok(None)
        } else {
            Ok(Some(job))
        }
    }
}

pub use plugin_sdk::channel::OutcomeUnknown;

struct Guard<'a> {
    wire: &'a Wire,
    id: String,
}
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.wire.send_cancel(&self.id, true)
    }
}

pub(crate) struct Job {
    after: u64,
    owner: Weak<Wire>,
    grant: Incoming,
    id: String,
    msg: Option<ReceivedEnvelope>,
    deadline: Instant,
    _permit: Option<OwnedSemaphorePermit>,
}
impl Drop for Job {
    fn drop(&mut self) {
        if let Some(wire) = self.owner.upgrade() {
            lock(&wire.active).remove(&self.id);
        }
    }
}
impl Job {
    pub async fn run(mut self, parent: Option<&Parent<'_>>) -> Result<()> {
        let wire = self.owner.upgrade().ok_or("disconnected")?;
        let g = &self.grant;
        // emit has no reply. A subsequent event request on this stream must
        // not overtake it and race the same serial listener. Keep the reader,
        // ordinary service calls, continuations and nested callbacks live.
        if self.after != 0 {
            let nested = parent.is_some()
                && IN_NOTIFICATION
                    .try_with(|id| *id == wire.local.epoch)
                    .unwrap_or(false);
            let cursor = wire
                .delivered
                .get_or_init(|| tokio::sync::watch::channel(0).0);
            if !rules::event_ready(*cursor.borrow(), self.after, nested) {
                let mut notices = cursor.subscribe();
                tokio::select! {
                    _=wire.stop.cancelled()=>return Ok(()),
                    _=g.cancelled.cancelled()=>return wire.reject(g.seq,g.lease,&g.version,&self.id,"cancelled"),
                    _=tokio::time::sleep_until(self.deadline.into())=>return wire.reject(g.seq,g.lease,&g.version,&self.id,"deadline_exceeded"),
                    done=notices.wait_for(|n| rules::event_ready(*n,self.after,nested))=>{done?;}
                }
            }
        }
        if g.cancelled.is_cancelled() {
            return wire.reject(g.seq, g.lease, &g.version, &self.id, "cancelled");
        }
        if self.deadline <= Instant::now() {
            return wire.reject(g.seq, g.lease, &g.version, &self.id, "deadline_exceeded");
        }
        let message = self.msg.take().expect("first poll");
        #[cfg(feature = "tls")]
        let session_request = matches!(
            &message.message().body,
            Body::Request { key, .. } if key == crate::sessions::KEY
        );
        let response = g.endpoint.run(message, parent, self.deadline);
        #[cfg(feature = "tls")]
        let response = crate::sessions::with_caller(session_request, &wire, response);
        tokio::pin!(response);
        let reply = tokio::select! {biased;
            result=&mut response=>result?,
            _=g.cancelled.cancelled()=>{
                // Cover a cancellation delivered before Endpoint registered it.
                let cancel=wire.peer.message(g.version.clone(),Body::Cancel{ request_id:self.id.clone() });
                g.endpoint.cancel(&cancel.encode()?)?;
                response.await?
            }
        };
        let data = reply.encode()?;
        drop(reply);
        wire.reply(
            Frame::new(Tag::Response, g.seq, g.lease, data),
            &self.id,
            &g.version,
        )
        .await
    }
}

pub(crate) struct Outgoing {
    pub wire: Arc<Wire>,
    pub lease: u64,
    pub methods: Arc<BTreeSet<String>>,
}
impl Exchange for Outgoing {
    fn drive(&self, work: ServiceFuture<'_, Result<Value>>) -> Result<Value> {
        self.wire.drive(work)
    }
    fn exchange<'a>(
        &'a self,
        req: Envelope,
        parent: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        self.observed(
            req,
            parent,
            #[cfg(feature = "references")]
            None,
        )
    }
    fn cancel(&self, frame: Envelope) {
        if let Body::Cancel { request_id } = frame.body {
            self.wire.send_cancel(&request_id, false);
        }
    }
}

impl Outgoing {
    #[cfg(feature = "references")]
    pub(crate) fn cleanup<'a>(
        &'a self,
        req: Envelope,
        parent: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        self.exchange_kind(req, parent, None, true)
    }

    pub(crate) fn observed<'a>(
        &'a self,
        req: Envelope,
        parent: Parent<'a>,
        #[cfg(feature = "references")] observe: Option<Observation>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        self.exchange_kind(
            req,
            parent,
            #[cfg(feature = "references")]
            observe,
            #[cfg(feature = "references")]
            false,
        )
    }

    fn exchange_kind<'a>(
        &'a self,
        req: Envelope,
        parent: Parent<'a>,
        #[cfg(feature = "references")] observe: Option<Observation>,
        #[cfg(feature = "references")] maintenance: bool,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        Box::pin(async move {
            self.wire.local.check(&req)?;
            let Body::Request {
                request_id,
                method,
                payload,
                ..
            } = &req.body
            else {
                return Err("expected request".into());
            };
            if !self.methods.contains(method.as_str()) {
                return Err(ScheduleError::PermissionDenied.into());
            }
            if self.lease == events::INBOX && method == "deliver" {
                self.wire.steps.bind(request_id, payload)?;
            }
            let bytes = req.encode()?;
            let wire = &self.wire;
            let (tx, mut response) = oneshot::channel();
            let callbacks = Arc::new(Callbacks::default());
            {
                let mut outgoing = lock(&wire.pending);
                let used = outgoing.calls.len();
                #[cfg(feature = "references")]
                let used = used - usize::from(outgoing.maintenance);
                let room = rules::room(used, 1, wire.limits.pending);
                #[cfg(feature = "references")]
                let room = if maintenance {
                    !outgoing.maintenance
                } else {
                    room
                };
                if !room {
                    return Err(ScheduleError::QueueFull.into());
                }
                if outgoing.calls.contains_key(request_id) {
                    return Err("duplicate local request".into());
                }
                #[cfg(feature = "references")]
                if outgoing.orphans.contains_key(request_id) {
                    return Err("duplicate local request".into());
                }
                let seq = outgoing
                    .seq
                    .checked_add(1)
                    .ok_or("request number exhausted")?;
                if parent.deadline().is_some_and(|end| end <= Instant::now()) {
                    return Err(ScheduleError::DeadlineExceeded.into());
                }
                wire.transmit(Frame::new(Tag::Request, seq, self.lease, bytes))?;
                parent.mark_submitted();
                outgoing.seq = seq;
                #[cfg(feature = "references")]
                if maintenance {
                    outgoing.maintenance = true;
                }
                outgoing.calls.insert(
                    request_id.clone(),
                    Slot {
                        seq,
                        lease: self.lease,
                        version: req.version,
                        response: tx,
                        callbacks: callbacks.clone(),
                        cancelled: false,
                        #[cfg(feature = "references")]
                        observe,
                        #[cfg(feature = "references")]
                        maintenance,
                    },
                );
            }
            let _guard = Guard {
                wire,
                id: request_id.clone(),
            };
            let wait = parent.deadline().map_or(wire.limits.timeout, |end| {
                end.saturating_duration_since(Instant::now())
                    .min(wire.limits.timeout)
            });
            let timeout = tokio::time::sleep(wait);
            tokio::pin!(timeout);
            let first = tokio::select! {
                _=wire.stop.cancelled()=>return Err(OutcomeUnknown.into()),
                _=&mut timeout=>return Err(OutcomeUnknown.into()),
                value=&mut response=>return Ok(value.map_err(|_|OutcomeUnknown)?.0),
                callback=callbacks.next()=>callback,
            };
            let mut jobs = FuturesUnordered::new();
            jobs.push(first.run(Some(&parent)));
            loop {
                tokio::select! {
                    _=wire.stop.cancelled()=>return Err(OutcomeUnknown.into()),
                    _=&mut timeout=>return Err(OutcomeUnknown.into()),
                    value=&mut response=>return Ok(value.map_err(|_|OutcomeUnknown)?.0),
                    callback=callbacks.next()=>jobs.push(callback.run(Some(&parent))),
                    Some(done)=jobs.next(),if !jobs.is_empty()=>{done?;}
                }
            }
        })
    }
}

fn remote_budget(
    deadline_ms: u64,
    wall: Duration,
    clock_skew: Duration,
    local_limit: Duration,
) -> Option<Duration> {
    Duration::from_millis(deadline_ms)
        .checked_sub(wall)?
        .checked_sub(clock_skew)
        .filter(|remaining| !remaining.is_zero())
        .map(|remaining| remaining.min(local_limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_margin_bounds_the_remote_deadline_on_either_skew() {
        let ms = Duration::from_millis;
        for (clock, expected) in [(975, 100), (1000, 75), (1025, 50)] {
            assert_eq!(
                remote_budget(1100, ms(clock), ms(25), ms(500)),
                Some(ms(expected))
            );
            assert!(clock + 25 + expected <= 1100);
        }
        assert_eq!(remote_budget(1100, ms(1075), ms(25), ms(500)), None);
        assert_eq!(remote_budget(1100, ms(1200), ms(25), ms(500)), None);
        assert_eq!(remote_budget(1100, ms(1000), ms(0), ms(500)), Some(ms(100)));
        assert_eq!(remote_budget(1100, ms(1000), ms(0), ms(15)), Some(ms(15)));
    }

    #[tokio::test]
    async fn expired_remote_budget_returns_negative_admission_receipt() -> Result<()> {
        let addr = |id: Id| Address {
            id: id.into(),
            scope: id.into(),
            epoch: 1,
        };
        let (wire, mut output) = Wire::new(
            addr("X"),
            addr("Y"),
            Limits::default(),
            Duration::from_secs(10),
        );
        let deadline = u64::try_from(
            (SystemTime::now().duration_since(UNIX_EPOCH)? + Duration::from_secs(5)).as_millis(),
        )?;
        let request = wire.peer.message(
            "1.0".into(),
            Body::Request {
                request_id: "test".into(),
                parent_request_id: None,
                key: "example.service".into(),
                method: "call".into(),
                name: None,
                deadline: Some(deadline),
                payload: Value::Null,
            },
        );
        assert!(
            wire.accept(Frame::new(Tag::Request, 1, 91, request.encode()?), 0)?
                .is_none()
        );
        let response = output.try_recv()?;
        assert!(matches!(Envelope::decode(&response.data)?.body,
            Body::Response(Outcome::Error{error,..})
            if error.code == "deadline_exceeded" && error.stage == Stage::Admission && error.started == Some(false)));
        assert_eq!(wire.load().incoming, 0);
        Ok(())
    }

    #[tokio::test]
    async fn blocked_reply_queue_charges_bytes_or_sends_an_explicit_error() -> Result<()> {
        let limits = Limits {
            max_frame: 1024,
            buffered_bytes: 1024,
            pending: 4,
            ..Default::default()
        };
        let addr = |id: Id| Address {
            id: id.into(),
            scope: id.into(),
            epoch: 1,
        };
        let (wire, mut output) = Wire::new(addr("X"), addr("Y"), limits, Duration::ZERO);
        let frame = |seq| Frame::new(Tag::Response, seq, 91, vec![0u8; 900]);
        wire.reply(frame(1), "A", "1.0").await?;
        wire.reply(frame(2), "B", "1.0").await?;
        assert_eq!(wire.reply_bytes.available_permits(), 1024 - 917);
        assert_eq!(output.recv().await.unwrap().serial, 1);
        {
            let refused = output.recv().await.unwrap();
            assert_eq!(refused.serial, 2);
            assert_eq!(refused.lease, 91);
            assert!(matches!(Envelope::decode(&refused.data)?.body,
                Body::Response(Outcome::Error{error,..}) if error.code=="response_queue_full" && error.started.is_none()));
        }
        assert_eq!(wire.load().outbound_bytes, 0);
        wire.reply(frame(3), "C", "1.0").await?;
        assert_eq!(output.recv().await.unwrap().serial, 3);
        Ok(())
    }
}
