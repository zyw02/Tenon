use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::channel::{Admission, Permit, WorkerChannel};
use crate::Result;

#[cfg(feature = "async-ipc")]
mod cooperative;
#[cfg(feature = "async-ipc")]
pub use cooperative::WorkerLane;
#[cfg(feature = "async-ipc")]
pub(super) use cooperative::{Exchange, Incoming};

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;

const MAX_FRAME: usize = 1024 * 1024;
const MAX_QUEUED_NOTIFICATIONS: usize = 128;
const MAX_ABORT_GRACE: Duration = Duration::from_secs(1);
const MULTIPLEX: &str = "@aios/channel";
type Routes = Mutex<Replies>;
type Callback<'a> = dyn FnMut(&str, Value, &RequestSignals, u64, Duration) -> Result<Value> + 'a;

#[derive(Default)]
struct RequestSignals {
    cancel: AtomicBool,
    cancelled_callback: AtomicU64,
    #[cfg(feature = "async-ipc")]
    changed: tokio::sync::Notify,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestMode {
    Retire,
    Host,
    Mutual,
    Release,
}

#[derive(Clone, Debug)]
pub struct WorkerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

pub(super) struct Peer {
    transport: Arc<Transport>,
    target: Option<&'static str>,
}

struct Transport {
    state: Mutex<Connection>,
    routes: Arc<Routes>,
    admission: Arc<Admission>,
    timeout: Duration,
    #[cfg(feature = "async-ipc")]
    drained: std::sync::Condvar,
}

#[derive(Default)]
struct Replies {
    closed: bool,
    active: BTreeMap<u64, Route>,
}

enum Inbox {
    Thread(SyncSender<Value>),
    #[cfg(feature = "async-ipc")]
    Task(tokio::sync::mpsc::Sender<Value>),
}

struct Route {
    inbox: Inbox,
    #[cfg(feature = "async-ipc")]
    mount: Option<u64>,
    #[cfg(feature = "async-ipc")]
    drain: Option<std::sync::Weak<cooperative::Drain>>,
    signals: Option<Arc<RequestSignals>>,
    finished: bool,
}

struct Connection {
    child: Child,
    input: SyncSender<(Vec<u8>, bool)>,
    notifications: Arc<AtomicUsize>,
    dead: bool,
}

fn serialize(method: &str, args: Value, cancellation: RequestMode) -> Result<Vec<u8>> {
    // Keep a serialized payload while waiting. Account for every byte of
    // the queued request; correlation fields are added only at dispatch.
    let mut message = json!({"v":1, "method":method});
    message["args"] = args;
    if cancellation == RequestMode::Mutual {
        message["controlled"] = true.into();
    }
    let frame = serde_json::to_vec(&message)?;
    drop(message);
    if frame.len() > MAX_FRAME {
        return Err("plugin frame exceeds limit".into());
    }
    Ok(frame)
}

fn stamp(mut frame: Vec<u8>, id: u64, parent: Option<u64>, multiplexed: bool) -> Result<Vec<u8>> {
    // Append numeric metadata to the serialized JSON object without a
    // second parse or retaining a second copy of the payload in the queue.
    debug_assert_eq!(frame.last(), Some(&b'}'));
    frame.pop();
    write!(frame, ",\"id\":{}", id)?;
    if multiplexed && let Some(parent) = parent {
        write!(frame, ",\"parent\":{parent}")?;
    }
    frame.extend_from_slice(b"}\n");
    if frame.len() > MAX_FRAME {
        return Err("plugin frame exceeds limit".into());
    }
    Ok(frame)
}

impl Peer {
    /// Instances share one transport and its total budget. Each mounted
    /// component also gets its own limit, shared across all of its services.
    pub(super) fn for_plugin(&self, component: &'static str) -> Arc<Self> {
        Arc::new(Self {
            transport: self.transport.clone(),
            target: Some(component),
        })
    }

    pub(super) fn start(config: &WorkerCommand, channel: WorkerChannel) -> Result<Self> {
        channel.validate()?;
        let capacity = channel.max_in_flight.get();
        if config.timeout.is_zero() {
            return Err("plugin worker timeout must be positive".into());
        }
        let mut child = Command::new(&config.program)
            .args(&config.args)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .envs(config.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        // One request and control traffic per caller. The writer never owns
        // an unbounded queue of frames from a stalled or malformed peer.
        let (input, pending) =
            mpsc::sync_channel::<(Vec<u8>, bool)>(MAX_QUEUED_NOTIFICATIONS + 3 * capacity + 16);
        let notifications = Arc::new(AtomicUsize::new(0));
        let routes = Arc::new(Routes::default());
        let admission = Arc::new(Admission::new(channel));
        let peer = Self {
            transport: Arc::new(Transport {
                state: Mutex::new(Connection {
                    child,
                    input,
                    notifications: notifications.clone(),
                    dead: false,
                }),
                routes: routes.clone(),
                admission: admission.clone(),
                timeout: config.timeout,
                #[cfg(feature = "async-ipc")]
                drained: std::sync::Condvar::new(),
            }),
            target: None,
        };
        std::thread::Builder::new()
            .name("agent-peer-input".into())
            .spawn(move || {
                for (frame, notification) in pending {
                    let written = stdin.write_all(&frame);
                    if notification {
                        notifications.fetch_sub(1, Ordering::AcqRel);
                    }
                    if written.is_err() {
                        break;
                    }
                }
            })?;
        std::thread::Builder::new()
            .name("agent-peer-output".into())
            .spawn(move || {
                let mut reader = BufReader::new(output);
                loop {
                    let mut bytes = Vec::new();
                    let parsed_frame: Result<Value> = match reader
                        .by_ref()
                        .take((MAX_FRAME + 1) as u64)
                        .read_until(b'\n', &mut bytes)
                    {
                        Ok(0) => break,
                        Ok(_) if bytes.len() > MAX_FRAME => {
                            Err("worker frame exceeds limit".into())
                        }
                        Ok(_) => serde_json::from_slice(&bytes).map_err(Into::into),
                        Err(error) => Err(error.into()),
                    };
                    let Ok(frame) = parsed_frame else { break };
                    if !dispatch(&routes, frame) {
                        break;
                    }
                }
                admission.close();
                disconnect(&routes);
            })?;
        if capacity > 1 {
            let settings = json!({"max_in_flight": capacity});
            let reply = peer.request(
                MULTIPLEX,
                settings,
                || false,
                |_, _| Err("no callbacks during channel negotiation".into()),
            )?;
            if reply != json!({"multiplex": true, "max_in_flight": capacity}) {
                return Err("worker does not support requested concurrency".into());
            }
        }
        Ok(peer)
    }

    pub(super) fn request(
        &self,
        method: &str,
        args: Value,
        cancelled: impl Fn() -> bool,
        mut callback: impl FnMut(&str, Value) -> Result<Value>,
    ) -> Result<Value> {
        self.request_inner(
            method,
            args,
            cancelled,
            RequestMode::Retire,
            |method, args, _, _, _| callback(method, args),
        )
    }

    pub(super) fn request_cancellable(
        &self,
        method: &str,
        args: Value,
        cancelled: impl Fn() -> bool,
        mut callback: impl FnMut(&str, Value) -> Result<Value>,
    ) -> Result<Value> {
        self.request_cancellable_with_budget(method, args, cancelled, |method, args, _| {
            callback(method, args)
        })
    }

    pub(super) fn request_cancellable_with_budget(
        &self,
        method: &str,
        args: Value,
        cancelled: impl Fn() -> bool,
        mut callback: impl FnMut(&str, Value, Duration) -> Result<Value>,
    ) -> Result<Value> {
        self.request_inner(
            method,
            args,
            cancelled,
            RequestMode::Host,
            |method, args, _, _, remaining| callback(method, args, remaining),
        )
    }

    pub(super) fn request_controlled(
        &self,
        method: &str,
        args: Value,
        cancelled: impl Fn() -> bool,
        mut callback: impl FnMut(&str, Value, &AtomicBool) -> Result<Value>,
    ) -> Result<Value> {
        self.request_inner(
            method,
            args,
            cancelled,
            RequestMode::Mutual,
            |method, args, signals, _, _| callback(method, args, &signals.cancel),
        )
    }

    pub(super) fn request_scoped(
        &self,
        method: &str,
        args: Value,
        cancelled: &crate::Cancelled<'_>,
        mut callback: impl FnMut(&str, Value, Duration, &crate::Cancelled<'_>) -> Result<Value>,
    ) -> Result<Value> {
        self.request_inner(
            method,
            args,
            cancelled,
            RequestMode::Mutual,
            |method, args, signals, sequence, remaining| {
                callback(method, args, remaining, &|| {
                    cancelled()
                        || signals.cancel.load(Ordering::Acquire)
                        || signals.cancelled_callback.load(Ordering::Acquire) == sequence
                })
            },
        )
    }

    fn request_inner(
        &self,
        method: &str,
        args: Value,
        cancelled: impl Fn() -> bool,
        cancellation: RequestMode,
        mut callback: impl FnMut(&str, Value, &RequestSignals, u64, Duration) -> Result<Value>,
    ) -> Result<Value> {
        if cancelled() {
            return Err("plugin request cancelled".into());
        }
        let deadline = Instant::now()
            .checked_add(self.transport.timeout)
            .ok_or("invalid plugin timeout")?;
        let frame = serialize(method, args, cancellation)?;
        let permit = if cancellation == RequestMode::Release {
            self.transport.admission.release_instance(deadline)?
        } else {
            self.transport
                .admission
                .enter(self.target, frame.len(), deadline, &cancelled)?
        };
        if cancelled() {
            return Err("plugin request cancelled".into());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for plugin worker admission".into());
        }
        let frame = stamp(frame, permit.id, permit.parent, self.multiplexed())?;
        let request = self.begin(permit, frame, cancellation, deadline)?;
        let result = self.exchange(&request, cancelled, cancellation, &mut callback);
        if result.is_err() {
            // A lost or malformed transport cannot safely deliver more replies.
            self.retire();
        }
        let result = result?;
        if let Some(message) = result.get("error").and_then(Value::as_str) {
            return Err(message.to_owned().into());
        }
        Ok(result["value"].clone())
    }

    pub(super) fn check_alive(&self) -> Result<()> {
        if self.transport.routes.lock().expect("worker routes").closed {
            return Err("plugin worker closed its output".into());
        }
        let mut state = self.transport.state.lock().expect("plugin connection");
        if state.dead {
            return Err("plugin worker was retired after a transport failure".into());
        }
        if let Some(exit) = state.child.try_wait()? {
            state.dead = true;
            return Err(format!("plugin worker exited: {exit}").into());
        }
        Ok(())
    }

    /// Send a bounded one-way event. It has no reply or callback authority.
    pub(super) fn notify(&self, method: &str, args: Value) -> Result<()> {
        let state = self.transport.state.lock().expect("plugin connection");
        if state.dead {
            return Err("plugin worker is unavailable".into());
        }
        state
            .notifications
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_QUEUED_NOTIFICATIONS).then_some(count + 1)
            })
            .map_err(|_| "plugin notification queue is full")?;
        let result = state.enqueue(json!({"v":1,"notification":method,"args":args}), true);
        if result.is_err() {
            state.notifications.fetch_sub(1, Ordering::AcqRel);
        }
        result
    }

    pub(super) fn release_instance(&self, instance: u64) -> Result<()> {
        #[cfg(feature = "async-ipc")]
        self.wait_drained(Some(instance))?;
        self.request_inner(
            "plugin.unmount",
            json!(instance),
            || false,
            RequestMode::Release,
            |_, _, _, _, _| Err("no callback authorized during worker cleanup".into()),
        )?;
        Ok(())
    }

    pub(super) fn shutdown(&self) -> Result<()> {
        if self.transport.state.lock().expect("plugin connection").dead {
            return Ok(());
        }
        #[cfg(feature = "async-ipc")]
        self.wait_drained(None)?;
        self.request(
            "shutdown",
            Value::Null,
            || false,
            |_, _| Err("no callback authorized during worker shutdown".into()),
        )?;
        Ok(())
    }

    fn multiplexed(&self) -> bool {
        self.transport.admission.limits.max_in_flight.get() > 1
    }

    fn retire(&self) {
        self.transport.admission.close();
        disconnect(&self.transport.routes);
        self.transport
            .state
            .lock()
            .expect("plugin connection")
            .stop();
    }

    fn begin<'a>(
        &'a self,
        permit: Permit<'a>,
        frame: Vec<u8>,
        cancellation: RequestMode,
        deadline: Instant,
    ) -> Result<Flight<'a>> {
        let (inbox, received) = mpsc::sync_channel(1);
        let signals = Arc::new(RequestSignals::default());
        let id = permit.id;
        let mut routes = self.transport.routes.lock().expect("worker routes");
        if routes.closed {
            return Err("plugin worker closed its output".into());
        }
        routes.active.insert(
            id,
            Route {
                inbox: Inbox::Thread(inbox),
                #[cfg(feature = "async-ipc")]
                mount: None,
                #[cfg(feature = "async-ipc")]
                drain: None,
                signals: (cancellation == RequestMode::Mutual).then(|| signals.clone()),
                finished: false,
            },
        );
        drop(routes);
        let flight = Flight {
            peer: self,
            permit,
            signals,
            received,
            deadline,
        };
        let state = self.transport.state.lock().expect("plugin connection");
        state
            .input
            .try_send((frame, false))
            .map_err(|_| "worker input unavailable")?;
        Ok(flight)
    }

    fn exchange(
        &self,
        flight: &Flight<'_>,
        cancelled: impl Fn() -> bool,
        cancellation: RequestMode,
        callback: &mut Callback<'_>,
    ) -> Result<Value> {
        let id = flight.permit.id;
        let deadline = flight.deadline;
        let signals = &flight.signals;
        let mut abort = None;
        let mut last_callback = 0;
        loop {
            if abort.is_none() {
                let reason = if cancelled() {
                    Some("plugin request cancelled")
                } else if Instant::now() >= deadline {
                    Some("plugin request timed out")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    if !self.multiplexed()
                        && (cancellation == RequestMode::Retire || Instant::now() >= deadline)
                    {
                        return Err(reason.into());
                    }
                    self.transport
                        .state
                        .lock()
                        .expect("plugin connection")
                        .send(json!({"v":1, "id":id, "control":"abort"}))?;
                    // An abort is a request, not proof that the handler has stopped.
                    let until = if self.multiplexed() {
                        Instant::now() + MAX_ABORT_GRACE
                    } else {
                        deadline
                    };
                    abort = Some((reason, until));
                }
            }
            let until = abort.map_or(deadline, |(_, until)| until);
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("plugin request timed out".into());
            }
            let frame = match flight
                .received
                .recv_timeout(left.min(Duration::from_millis(25)))
            {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("plugin worker closed its output".into());
                }
            };
            if let Some(method) = frame.get("method") {
                let method = method.as_str().ok_or("invalid callback method")?;
                let sequence = frame["callback"]
                    .as_u64()
                    .filter(|seq| *seq > last_callback)
                    .ok_or("plugin reused a callback identity")?;
                last_callback = sequence;
                let remaining = deadline.saturating_duration_since(Instant::now());
                let answer = if abort.is_some() || cancelled() || remaining.is_zero() {
                    Err("plugin callback cancelled or expired".into())
                } else {
                    callback(method, frame["args"].clone(), signals, sequence, remaining)
                };
                let reply = match answer {
                    Ok(value) => json!({"v":1, "id":id, "callback":sequence, "value":value}),
                    Err(error) => {
                        json!({"v":1, "id":id, "callback":sequence, "error":error.to_string()})
                    }
                };
                self.transport
                    .state
                    .lock()
                    .expect("plugin connection")
                    .send(reply)?;
            } else if frame.get("value").is_some()
                != frame.get("error").and_then(Value::as_str).is_some()
            {
                if let Some((reason, _)) = abort {
                    if self.multiplexed() {
                        return Ok(json!({"error": reason}));
                    }
                } else if self.multiplexed() && cancelled() {
                    return Ok(json!({"error": "plugin request cancelled"}));
                } else if self.multiplexed() && Instant::now() >= deadline {
                    return Ok(json!({"error": "plugin request timed out"}));
                }
                return Ok(frame);
            } else {
                return Err("invalid plugin result frame".into());
            }
        }
    }
}

fn dispatch(routes: &Routes, frame: Value) -> bool {
    let Some(id) = frame["id"].as_u64() else {
        return false;
    };
    if frame["v"] != 1 {
        return false;
    }
    let mut routes = routes.lock().expect("worker routes");
    let Some(route) = routes.active.get_mut(&id) else {
        return false;
    };
    if route.finished {
        return false;
    }
    if let Some(control) = frame.get("control") {
        // Cancellation must reach a synchronous callback even if its caller
        // is blocked. Only the matching request can hold this permission.
        if let Some(signals) = &route.signals {
            match control.as_str() {
                Some("cancel") => signals.cancel.store(true, Ordering::Release),
                Some("cancel_callback") => {
                    let Some(sequence) = frame["callback"].as_u64() else {
                        return false;
                    };
                    signals
                        .cancelled_callback
                        .fetch_max(sequence, Ordering::AcqRel);
                }
                _ => return false,
            }
            #[cfg(feature = "async-ipc")]
            {
                let signals = signals.clone();
                drop(routes);
                signals.changed.notify_one();
            }
        } else {
            return false;
        }
        return true;
    }
    // Never let an unread or malformed reply block unrelated requests.
    route.finished = frame.get("method").is_none();
    match &route.inbox {
        Inbox::Thread(inbox) => inbox.try_send(frame).is_ok(),
        #[cfg(feature = "async-ipc")]
        Inbox::Task(inbox) => {
            let inbox = inbox.clone();
            drop(routes);
            inbox.try_send(frame).is_ok()
        }
    }
}

fn disconnect(routes: &Routes) {
    let mut routes = routes.lock().expect("worker routes");
    routes.closed = true;
    let pending = std::mem::take(&mut routes.active);
    drop(routes);
    for signals in pending.values().filter_map(|r| r.signals.as_ref()) {
        signals.cancel.store(true, Ordering::Release);
        #[cfg(feature = "async-ipc")]
        signals.changed.notify_one();
    }
}

struct Flight<'a> {
    peer: &'a Peer,
    permit: Permit<'a>,
    signals: Arc<RequestSignals>,
    received: Receiver<Value>,
    deadline: Instant,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.peer
            .transport
            .routes
            .lock()
            .expect("worker routes")
            .active
            .remove(&self.permit.id);
        if thread::panicking() {
            self.peer.retire();
        }
    }
}

impl Connection {
    fn send(&self, frame: Value) -> Result<()> {
        self.enqueue(frame, false)
    }

    fn enqueue(&self, frame: Value, notification: bool) -> Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        if bytes.len() > MAX_FRAME {
            return Err("plugin frame exceeds limit".into());
        }
        self.input
            .try_send((bytes, notification))
            .map_err(|_| "worker input unavailable")?;
        Ok(())
    }

    fn stop(&mut self) {
        if !self.dead {
            self.dead = true;
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop();
    }
}
