//! Asynchronous side of the v1 connection. The existing reader demultiplexes
//! frames. Only a cancelled, already-dispatched call needs a separate drain.
use super::*;
use crate::adapter::channel::{AsyncPermit, Parent};
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};
use tokio::sync::{mpsc as mailbox, oneshot};
use tokio::time::timeout_at;

/// A weak scheduling hint, with no service, process or callback authority.
/// Acquire a shared connection before a service slot: otherwise a queued
/// tool.list could hold the last tool slot while the worker awaits hook.next.
#[doc(hidden)]
pub struct WorkerLane {
    gate: std::sync::Weak<Admission>,
    mount: u64,
    target: Option<&'static str>,
    timeout: Duration,
    cancellable: bool,
}

struct Reservation {
    gate: Arc<Admission>,
    mount: u64,
    deadline: Instant,
    permit: Mutex<Option<AsyncPermit>>,
}

tokio::task_local! {
    static RESERVED: Reservation;
}

impl WorkerLane {
    pub(in crate::adapter) async fn ordered<T>(
        &self,
        message: impl FnOnce() -> Result<(&'static str, Value)>,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let gate = self.gate.upgrade().ok_or("retired worker lane")?;
        let stack = CALLBACK.try_with(Arc::clone).ok();
        let parent = stack
            .as_deref()
            .and_then(|f| f.matching(&gate))
            .map(CallbackFrame::ancestry);
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or("invalid plugin timeout")?;
        let permit = match gate.try_async(self.target, parent.as_ref())? {
            Some(permit) => permit,
            None => {
                let (method, input) = message()?;
                let mode = if method == "hook.around_tool"
                    || (method == "tool.execute" && self.cancellable)
                {
                    RequestMode::Mutual
                } else {
                    RequestMode::Host
                };
                let payload = json!({"instance":self.mount,"method":method,"input":input});
                let bytes = serialize("plugin.call", payload, mode)?.len();
                gate.enter_async(self.target, bytes, deadline, parent)
                    .await?
            }
        };
        let reserved = Reservation {
            gate,
            mount: self.mount,
            deadline,
            permit: Mutex::new(Some(permit)),
        };
        timeout_at(deadline.into(), RESERVED.scope(reserved, operation))
            .await
            .map_err(|_| "plugin request timed out")?
    }
}

tokio::task_local! {
    // Scoped to polling a validated callback. Neither a thread ID nor a
    // session ID proves the right to resume an outstanding request.
    static CALLBACK: Arc<CallbackFrame>;
}

struct CallbackFrame {
    transport: Arc<Transport>,
    target: Option<&'static str>,
    id: u64,
    sequence: u64,
    depth: usize,
    parent: Option<Arc<Self>>,
    child: Mutex<Option<oneshot::Receiver<()>>>,
}

impl CallbackFrame {
    fn matching(&self, gate: &Arc<Admission>) -> Option<&Self> {
        let mut frame = Some(self);
        while let Some(current) = frame {
            if Arc::ptr_eq(&current.transport.admission, gate) {
                return Some(current);
            }
            frame = current.parent.as_deref();
        }
        None
    }

    fn ancestry(&self) -> Parent {
        let mut held = vec![self.target];
        let mut cursor = self.parent.as_deref();
        while let Some(frame) = cursor {
            if Arc::ptr_eq(&frame.transport, &self.transport) && !held.contains(&frame.target) {
                held.push(frame.target);
            }
            cursor = frame.parent.as_deref();
        }
        Parent {
            id: self.id,
            depth: self.depth,
            held,
        }
    }

    fn attach(&self) -> Result<oneshot::Sender<()>> {
        let mut slot = self.child.lock().expect("callback child");
        if let Some(previous) = slot.as_mut()
            && matches!(
                previous.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            )
        {
            return Err("worker callback already has a child".into());
        }
        let (tx, rx) = oneshot::channel();
        *slot = Some(rx);
        Ok(tx)
    }

    async fn wait_child(&self) {
        // Keep the receiver in the frame even if this await itself is dropped.
        poll_fn(|cx| {
            let mut slot = self.child.lock().expect("callback child");
            if let Some(child) = slot.as_mut() {
                if Pin::new(child).poll(cx).is_pending() {
                    return Poll::Pending;
                }
                *slot = None;
            }
            Poll::Ready(())
        })
        .await
    }
}

pub(in crate::adapter) enum Incoming {
    Complete(Value),
    Callback(String, Value),
}

pub(in crate::adapter) struct Exchange {
    flight: Option<Pending>,
    deadline: Instant,
    runtime: tokio::runtime::Handle,
}

struct Pending {
    transport: Arc<Transport>,
    permit: AsyncPermit,
    received: mailbox::Receiver<Value>,
    signals: Arc<RequestSignals>,
    // The parent must not answer the worker until its nested request settles.
    _acknowledge_parent: Option<oneshot::Sender<()>>,
    frame: Option<Arc<CallbackFrame>>,
    sequence: u64,
    target: Option<&'static str>,
    settled: bool,
}

impl Peer {
    pub(in crate::adapter) fn lane(&self, mount: u64, cancellable: bool) -> WorkerLane {
        WorkerLane {
            gate: Arc::downgrade(&self.transport.admission),
            mount,
            target: self.target,
            timeout: self.transport.timeout,
            cancellable,
        }
    }

    pub(in crate::adapter) async fn start_async(
        &self,
        method: &str,
        input: Value,
        mount: Option<u64>,
        controlled: bool,
    ) -> Result<Exchange> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| "async IPC requires a Tokio runtime with timers")?;
        let deadline = Instant::now()
            .checked_add(self.transport.timeout)
            .ok_or("invalid plugin timeout")?;
        let mode = if controlled {
            RequestMode::Mutual
        } else {
            RequestMode::Host
        };
        let frame = serialize(method, input, mode)?;
        let stack = CALLBACK.try_with(Arc::clone).ok();
        let caller = stack
            .as_deref()
            .and_then(|f| f.matching(&self.transport.admission));
        let reserved = RESERVED
            .try_with(|r| {
                if mount == Some(r.mount) && Arc::ptr_eq(&self.transport.admission, &r.gate) {
                    r.permit
                        .lock()
                        .expect("worker reservation")
                        .take()
                        .map(|p| (p, r.deadline))
                } else {
                    None
                }
            })
            .ok()
            .flatten();
        let (permit, deadline) = if let Some(pair) = reserved {
            pair
        } else {
            let parent = caller.map(CallbackFrame::ancestry);
            let permit = self
                .transport
                .admission
                .enter_async(self.target, frame.len(), deadline, parent)
                .await?;
            (permit, deadline)
        };
        if permit.parent != caller.map(|f| f.id) {
            return Err("worker reservation belongs to another request".into());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for plugin worker admission".into());
        }
        let frame = stamp(frame, permit.id, permit.parent, self.multiplexed())?;
        let ack = caller.map(CallbackFrame::attach).transpose()?;
        let (inbox, received) = mailbox::channel(1);
        let signals = Arc::new(RequestSignals::default());
        let id = permit.id;
        let mut routes = self.transport.routes.lock().expect("worker routes");
        if routes.closed {
            return Err("plugin worker closed its output".into());
        }
        routes.active.insert(
            id,
            Route {
                inbox: Inbox::Task(inbox),
                mount,
                drain: None,
                signals: controlled.then(|| signals.clone()),
                finished: false,
            },
        );
        let sent = self
            .transport
            .state
            .lock()
            .expect("plugin connection")
            .input
            .try_send((frame, false));
        if sent.is_err() {
            routes.active.remove(&id);
            return Err("worker input unavailable".into());
        }
        drop(routes);
        Ok(Exchange {
            deadline,
            runtime,
            flight: Some(Pending {
                transport: self.transport.clone(),
                permit,
                received,
                signals,
                _acknowledge_parent: ack,
                frame: None,
                sequence: 0,
                target: self.target,
                settled: false,
            }),
        })
    }

    /// Sync lifecycle teardown is outside the hot path. A cancelled future
    /// may have handed its outstanding reply to the runtime for draining.
    pub(super) fn wait_drained(&self, instance: Option<u64>) -> Result<()> {
        let end = Instant::now() + MAX_ABORT_GRACE + Duration::from_millis(50);
        let busy = |r: &Replies| {
            !r.closed
                && r.active.values().any(|route| {
                    matches!(route.inbox, Inbox::Task(_))
                        && instance.is_none_or(|i| route.mount == Some(i))
                })
        };
        let mut routes = self.transport.routes.lock().expect("worker routes");
        while busy(&routes) {
            // A synchronous lifecycle callback can run on the only Tokio
            // thread. In that case it must help settle cancelled IPC, including
            // children on another mount. Never poll plugin code or hold a
            // routing lock while driving a drain.
            let jobs: Vec<_> = routes
                .active
                .values()
                .filter_map(|r| r.drain.as_ref()?.upgrade())
                .collect();
            if !jobs.is_empty() {
                drop(routes);
                for job in jobs {
                    let _ = job.advance(None);
                }
                routes = self.transport.routes.lock().expect("worker routes");
                if !busy(&routes) {
                    break;
                }
            }
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(routes);
                self.retire();
                return Err("worker did not drain before cleanup".into());
            }
            // The reader wakes the normal task. A bounded wait is needed only
            // on this cold path if the lifecycle owner occupies that thread.
            (routes, _) = self
                .transport
                .drained
                .wait_timeout(routes, remaining.min(Duration::from_millis(2)))
                .expect("worker routes");
        }
        Ok(())
    }
}

impl Pending {
    fn send(&self, frame: Value) -> Result<()> {
        self.transport
            .state
            .lock()
            .expect("plugin connection")
            .send(frame)
    }

    fn callback(&mut self, frame: &Value) -> Result<()> {
        let sequence = frame["callback"]
            .as_u64()
            .filter(|n| *n > self.sequence)
            .ok_or("plugin reused a callback identity")?;
        self.sequence = sequence;
        let parent = CALLBACK.try_with(Arc::clone).ok();
        self.frame = Some(Arc::new(CallbackFrame {
            transport: self.transport.clone(),
            target: self.target,
            id: self.permit.id,
            sequence,
            depth: parent.as_deref().map_or(1, |f| f.depth + 1),
            parent,
            child: Mutex::new(None),
        }));
        Ok(())
    }

    async fn reply(&mut self, result: Result<Value>) -> Result<()> {
        let pending = self.frame.as_ref().ok_or("missing worker callback")?;
        pending.wait_child().await;
        let mut reply = json!({"v":1, "id":self.permit.id, "callback":pending.sequence});
        match result {
            Ok(value) => reply["value"] = value,
            Err(error) => reply["error"] = error.to_string().into(),
        }
        self.send(reply)?;
        self.frame = None;
        Ok(())
    }

    async fn drain(&mut self) -> Result<()> {
        loop {
            if self.frame.is_some() {
                self.reply(Err("plugin callback cancelled or expired".into()))
                    .await?;
            }
            let frame = self
                .received
                .recv()
                .await
                .ok_or("worker closed during abort")?;
            if frame.get("method").is_some_and(Value::is_string) {
                self.callback(&frame)?;
            } else if terminal(&frame) {
                self.settled = true;
                return Ok(());
            } else {
                return Err("invalid plugin result frame".into());
            }
        }
    }
}

fn terminal(frame: &Value) -> bool {
    frame.get("method").is_none()
        && matches!(
            (frame.get("value"), frame.get("error")),
            (Some(_), None) | (None, Some(Value::String(_)))
        )
}

impl Exchange {
    pub(in crate::adapter) async fn next(&mut self) -> Result<Incoming> {
        let pending = self.flight.as_mut().ok_or("worker call already settled")?;
        if pending.frame.is_some() {
            return Err("unanswered worker callback".into());
        }
        let Some(mut frame) = timeout_at(self.deadline.into(), pending.received.recv())
            .await
            .map_err(|_| "plugin request timed out")?
        else {
            self.flight.take();
            return Err("plugin worker closed its output".into());
        };
        if terminal(&frame) {
            pending.settled = true;
            self.flight.take();
            if Instant::now() >= self.deadline {
                return Err("plugin request timed out".into());
            }
            if let Some(message) = frame["error"].as_str() {
                return Err(message.to_owned().into());
            }
            return Ok(Incoming::Complete(frame["value"].take()));
        }
        if let Some(method) = frame["method"].as_str().map(str::to_owned)
            && let Ok(()) = pending.callback(&frame)
        {
            return Ok(Incoming::Callback(method, frame["args"].take()));
        }
        self.flight.take();
        Err("invalid plugin callback or result frame".into())
    }

    pub(in crate::adapter) async fn respond(
        &mut self,
        callback: impl Future<Output = Result<Value>> + Send,
    ) -> Result<()> {
        self.respond_with_cancel(callback, || {
            Err("plugin callback cancelled or expired".into())
        })
        .await
    }

    pub(in crate::adapter) async fn respond_with_cancel(
        &mut self,
        callback: impl Future<Output = Result<Value>> + Send,
        on_cancel: impl Fn() -> Result<Value> + Send + Sync,
    ) -> Result<()> {
        let pending = self.flight.as_mut().ok_or("worker call already settled")?;
        let frame = pending.frame.clone().ok_or("missing worker callback")?;
        let sequence = frame.sequence;
        let signals = &pending.signals;
        let callback = CALLBACK.scope(frame, callback);
        let answer = async {
            let mut callback = pin!(callback);
            let cancelled = async {
                while !signals.cancel.load(Ordering::Acquire)
                    && signals.cancelled_callback.load(Ordering::Acquire) != sequence
                {
                    signals.changed.notified().await;
                }
            };
            let mut cancelled = pin!(cancelled);
            poll_fn(|cx| {
                if cancelled.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Ok(on_cancel()));
                }
                // While a callback is outstanding the worker may neither reply
                // to the parent nor send another callback for that request.
                if pending.received.poll_recv(cx).is_ready() {
                    return Poll::Ready(Err("worker disconnected or violated callback order"));
                }
                callback.as_mut().poll(cx).map(Ok)
            })
            .await
        };
        let result = timeout_at(self.deadline.into(), answer)
            .await
            .map_err(|_| "plugin request timed out")?;
        let result = match result {
            Ok(answer) => answer,
            Err(message) => {
                self.flight.take();
                return Err(message.into());
            }
        };
        timeout_at(self.deadline.into(), pending.reply(result))
            .await
            .map_err(|_| "plugin request timed out")?
    }

    pub(in crate::adapter) async fn leaf(mut self) -> Result<Value> {
        loop {
            match self.next().await? {
                Incoming::Complete(value) => return Ok(value),
                Incoming::Callback(_, _) => {
                    self.respond(async { Err("no callback authorized for this request".into()) })
                        .await?;
                }
            }
        }
    }
}

/// Allocated only for a cancelled request already sent to a worker. The
/// lifecycle owner and the normal executor advance exactly one future.
pub(super) struct Drain(Mutex<DrainState>);

struct DrainState {
    work: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    executor: Option<Waker>,
}

impl Drain {
    fn advance(&self, executor: Option<&Waker>) -> Poll<()> {
        let mut state = self.0.lock().expect("worker drain");
        let DrainState {
            work,
            executor: wake,
        } = &mut *state;
        let Some(future) = work else {
            return Poll::Ready(());
        };
        if let Some(cx) = executor {
            *wake = Some(cx.clone());
        }
        let mut cx = Context::from_waker(wake.as_ref().unwrap_or(Waker::noop()));
        let result = future.as_mut().poll(&mut cx);
        if result.is_ready() {
            *work = None;
        }
        result
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        let Some(mut pending) = self.flight.take() else {
            return;
        };
        let until = tokio::time::Instant::now() + MAX_ABORT_GRACE;
        if pending
            .send(json!({"v":1,"id":pending.permit.id,"control":"abort"}))
            .is_ok()
        {
            // No per-request task on success. The existing permit bounds the
            // number of drains. A timeout or executor shutdown drops Pending.
            let transport = pending.transport.clone();
            let id = pending.permit.id;
            let drain = Arc::new(Drain(Mutex::new(DrainState {
                work: Some(Box::pin(tokio::task::unconstrained(async move {
                    let _ = pending.drain().await;
                }))),
                executor: None,
            })));
            {
                let mut routes = transport.routes.lock().expect("worker routes");
                let Some(route) = routes.active.get_mut(&id) else {
                    return;
                };
                route.drain = Some(Arc::downgrade(&drain));
            }
            transport.drained.notify_all();
            self.runtime.spawn(async move {
                let _ = timeout_at(until, poll_fn(|cx| drain.advance(Some(cx.waker())))).await;
            });
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.settled {
            // Without an acknowledgement a worker must not receive more calls.
            // Never waitpid here. The existing lifecycle owner reaps the child.
            self.transport.admission.close();
            disconnect(&self.transport.routes);
            let mut connection = self.transport.state.lock().expect("plugin connection");
            if !connection.dead {
                let _ = connection.child.kill();
            }
        } else {
            self.transport
                .routes
                .lock()
                .expect("worker routes")
                .active
                .remove(&self.permit.id);
        }
        self.transport.drained.notify_all();
    }
}
