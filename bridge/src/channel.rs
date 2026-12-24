//! A bounded duplex multiplexer. A callback is polled by the originating
//! exchange, so it can borrow the real SDK Parent. A peer cannot synthesize it.
use super::*;
use crate::{
    catalog::Inbound,
    protocol::{Frame, Tag},
};
use aios_kernel::ScheduleError;
use futures_util::{StreamExt, stream::FuturesUnordered};
use plugin_sdk::{
    ServiceFuture,
    channel::{Exchange, Identity, Parent},
    envelope::{Body, Envelope, Failure, Outcome, PROTOCOL_VERSION, ReceivedEnvelope, Stage},
};
use std::{collections::VecDeque, sync::Weak, time::Instant};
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
}
#[derive(Default)]
struct Pending {
    seq: u64,
    calls: BTreeMap<String, Slot>,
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
    driver: Option<tokio::runtime::Handle>,
    pub local: Address,
    pub peer: Address,
    pub limits: Limits,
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
    pub fn new(
        local: Address,
        peer: Address,
        limits: Limits,
    ) -> (Arc<Self>, mpsc::Receiver<Frame>) {
        // Only requests and fire-and-forget notifications consume the normal
        // write allowance. Reserve room for replies, revocations and cancels.
        let (tx, rx) = mpsc::channel(limits.pending * 2 + 16);
        (
            Arc::new(Self {
                driver: tokio::runtime::Handle::try_current().ok(),
                local,
                peer,
                limits,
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
        let pending = std::mem::take(&mut lock(&self.pending).calls);
        drop(pending);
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
            let cancel = (!std::mem::replace(&mut call.cancelled, true))
                .then(|| (call.seq, call.lease, call.version.clone()));
            let old = if remove {
                outgoing.calls.remove(id)
            } else {
                None
            };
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
            drop(pending);
            // Hold the receive charge until the caller consumes the result.
            // On saturation release only this waiter as outcome-unknown.
            if let Ok(charge) = self
                .rx_reply
                .clone()
                .try_acquire_many_owned(u32::try_from(frame.size())?)
            {
                let _ = slot.response.send((msg, charge));
            }
        } // Late replies to a dropped future never enter another request.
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
        let msg = ReceivedEnvelope::decode(&f.data)?;
        self.peer.check(msg.message())?;
        let Body::Request {
            request_id,
            parent_request_id,
            method,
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
            deadline: Instant::now() + self.limits.timeout,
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

/// An error after handing a request to the writer cannot establish whether
/// the peer committed side effects. Retrying requires application knowledge.
#[derive(Debug)]
pub struct OutcomeUnknown;
impl std::fmt::Display for OutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote execution outcome unknown")
    }
}
impl std::error::Error for OutcomeUnknown {}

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
        let mut response =
            g.endpoint
                .run(self.msg.take().expect("first poll"), parent, self.deadline);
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
                if !rules::room(outgoing.calls.len(), 1, wire.limits.pending) {
                    return Err(ScheduleError::QueueFull.into());
                }
                if outgoing.calls.contains_key(request_id) {
                    return Err("duplicate local request".into());
                }
                let seq = outgoing
                    .seq
                    .checked_add(1)
                    .ok_or("request number exhausted")?;
                wire.transmit(Frame::new(Tag::Request, seq, self.lease, bytes))?;
                outgoing.seq = seq;
                outgoing.calls.insert(
                    request_id.clone(),
                    Slot {
                        seq,
                        lease: self.lease,
                        version: req.version,
                        response: tx,
                        callbacks: callbacks.clone(),
                        cancelled: false,
                    },
                );
            }
            let _guard = Guard {
                wire,
                id: request_id.clone(),
            };
            let timeout = tokio::time::sleep(wire.limits.timeout);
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
    fn cancel(&self, frame: Envelope) {
        if let Body::Cancel { request_id } = frame.body {
            self.wire.send_cancel(&request_id, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (wire, mut output) = Wire::new(addr("X"), addr("Y"), limits);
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
