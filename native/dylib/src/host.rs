use crate::{
    Artifact, Result,
    image::{Entry, Image},
    native_rules,
    owner::{self, Cancellation, Command, Counts, Declared, Op, ReplyTo, Root},
    supervisor::{self, Lane, Sender, Worker},
};
use std::{
    collections::BTreeMap,
    fs::File,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

#[cfg(feature = "services")]
pub(super) struct Origin<'a> {
    pub ctx: &'a kernel::Context,
    pub index: usize,
    pub factory: &'a crate::services::Factory,
}
#[cfg(not(feature = "services"))]
type Origin<'a> = &'a kernel::Context;

const POLL: Duration = Duration::from_millis(4);
/// Do not recycle the /proc/self/fd/N loader name, even if the user replaces
/// the entire Host. A quarantined id stays blocked for this process.
static BLOCKED: Mutex<Vec<(&'static str, Arc<Image>)>> = Mutex::new(Vec::new());

#[derive(Debug, Clone)]
pub struct Mapping {
    pub name: &'static str,
    pub serial: u64,
    pub bytes: u64,
    pub inode: Option<u64>,
    pub retiring: bool,
    pub quarantine: Option<String>,
    /// Calls executing, futures, hooks, background jobs, plugin instances.
    pub outstanding: [usize; 5],
}

#[derive(Default, Debug)]
pub struct Report {
    pub live: Vec<Mapping>,
    pub unmapped: u64,
    pub bytes: u64,
}

#[derive(Default)]
struct Registry {
    next: u64,
    live: BTreeMap<u64, (Mapping, Arc<Counts>)>,
    unmapped: u64,
    bytes: u64,
}

/// In-process dynamic library loader. Clones share the same image registry.
#[derive(Clone)]
pub struct Host {
    registry: Arc<Mutex<Registry>>,
    limit: u64,
    per_name: usize,
    timeout: Duration,
    #[cfg(feature = "shared-runtime")]
    shared: Option<Arc<crate::shared::Pool>>,
}

impl Host {
    pub fn new(limit_bytes: u64, per_name: usize, timeout: Duration) -> Result<Self> {
        if limit_bytes == 0 || per_name == 0 || timeout.is_zero() {
            return Err("invalid host limits".into());
        }
        Ok(Self {
            registry: Arc::default(),
            limit: limit_bytes,
            per_name,
            timeout,
            #[cfg(feature = "shared-runtime")]
            shared: None,
        })
    }

    /// Bound the number of local executor threads for explicitly approved
    /// cooperative images. Clones share the pool. No threads until first use.
    #[cfg(feature = "shared-runtime")]
    pub fn with_shared_runtime(mut self, lanes: std::num::NonZeroUsize) -> Self {
        self.shared = Some(Arc::new(crate::shared::Pool::new(lanes)));
        self
    }

    pub fn report(&self) -> Report {
        let r = self.registry.lock().unwrap();
        Report {
            live: r
                .live
                .values()
                .map(|(m, stats)| Mapping {
                    outstanding: stats.snapshot(),
                    ..m.clone()
                })
                .collect(),
            unmapped: r.unmapped,
            bytes: r.bytes,
        }
    }

    fn reserve(&self, name: &'static str, bytes: u64, root: &Root) -> Result<u64> {
        let mut r = self.registry.lock().unwrap();
        let blocked = BLOCKED.lock().unwrap().iter().any(|(id, _)| *id == name);
        let count = r.live.values().filter(|(m, _)| m.name == name).count();
        if !native_rules::may_reserve(blocked, count, self.per_name, r.bytes, bytes, self.limit) {
            return Err(if blocked {
                "restart_required: plugin quarantined"
            } else {
                "plugin image budget exceeded"
            }
            .into());
        }
        let serial = r.next.checked_add(1).ok_or("image id exhausted")?;
        r.next = serial;
        r.bytes += bytes;
        r.live.insert(
            serial,
            (
                Mapping {
                    name,
                    serial,
                    bytes,
                    inode: None,
                    retiring: false,
                    quarantine: None,
                    outstanding: [0; 5],
                },
                root.counts.clone(),
            ),
        );
        Ok(serial)
    }

    fn release(&self, serial: u64, unmapped: bool) {
        let mut r = self.registry.lock().unwrap();
        let (entry, _) = r.live.remove(&serial).expect("reserved generation");
        r.bytes -= entry.bytes;
        r.unmapped += u64::from(unmapped);
    }

    pub(super) fn load(
        &self,
        name: &'static str,
        binary: &Artifact,
    ) -> Result<(Arc<Instance>, Declared)> {
        self.load_image(name, binary, None)
    }
    pub(super) fn load_image(
        &self,
        name: &'static str,
        binary: &Artifact,
        origin: Option<Origin<'_>>,
    ) -> Result<(Arc<Instance>, Declared)> {
        let (ready, status) = mpsc::sync_channel(1);
        let instance = self.begin_image(name, binary, owner::Signal::Sync(ready), origin)?;
        let result = status
            .recv_timeout(self.timeout)
            .unwrap_or_else(|_| Err("Rust plugin startup timeout or failure".into()));
        Self::complete_image(instance, result)
    }
    #[cfg(feature = "services")]
    pub(super) async fn load_image_async(
        &self,
        name: &'static str,
        binary: &Artifact,
        origin: Origin<'_>,
        startup: Option<Box<plugin_abi::services::ReturnPath>>,
    ) -> Result<(Arc<Instance>, Declared)> {
        // A host may poll a replacement future on a non-Tokio executor.
        // Preserve its original synchronous path and deadline in that case.
        if tokio::runtime::Handle::try_current().is_err() {
            return self.load_image(name, binary, Some(origin));
        }
        let (ready, status) = tokio::sync::oneshot::channel();
        let instance = self.begin_image(
            name,
            binary,
            owner::Signal::Async(Some(ready), startup),
            Some(origin),
        )?;
        let result = match tokio::time::timeout(self.timeout, status).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Rust plugin failed during startup".into()),
            Err(_) => Err("Rust plugin startup timeout".into()),
        };
        Self::complete_image(instance, result)
    }
    fn begin_image(
        &self,
        name: &'static str,
        binary: &Artifact,
        output: owner::Signal,
        origin: Option<Origin<'_>>,
    ) -> Result<Arc<Instance>> {
        let file = File::open(&binary.input.path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() == 0 {
            return Err("invalid Rust dylib".into());
        }
        let root = Root::default();
        let serial = self.reserve(name, meta.len(), &root)?;
        let start = || -> Result<Lane> {
            let image = Arc::new(Image::prepare(
                file,
                meta.len(),
                &binary.input.sha256,
                serial,
                match origin {
                    Some(_) => Entry::Service,
                    None => Entry::Tool {
                        shared: binary.shared(),
                    },
                },
            )?);
            let ready = owner::Status {
                output,
                #[cfg(feature = "services")]
                config_format: binary.input.config_format,
                #[cfg(feature = "services")]
                replica: origin.as_ref().map_or(0, |o| o.index),
                #[cfg(feature = "services")]
                expected: origin.as_ref().map(|o| o.factory.spec.clone()),
                #[cfg(feature = "services")]
                discovered: origin
                    .as_ref()
                    .map(|o| o.factory.checked_clients(&image, binary.name_grants_only))
                    .transpose()?
                    .unwrap_or_default(),
                #[cfg(feature = "services")]
                identity: origin
                    .map(|o| crate::services::request::identity(o.ctx))
                    .unwrap_or_else(|| plugin_abi::InstanceId {
                        owner: name,
                        scope: Arc::from(""),
                        revision: serial,
                        token: Arc::new(()),
                    }),
            };
            self.registry
                .lock()
                .unwrap()
                .live
                .get_mut(&serial)
                .unwrap()
                .0
                .inode = Some(image.inode);
            let held = image.clone();
            let controller = root.clone();
            let config = binary.input.config.clone();
            #[cfg(feature = "shared-runtime")]
            if binary.input.shared {
                let pool = self
                    .shared
                    .as_ref()
                    .ok_or("shared runtime not configured")?;
                // SAFETY: the caller separately approved the exact digest for
                // cooperative execution, and preflight checked the sealed copy.
                let (tx, actor) = unsafe { pool.start(held, controller, config, ready) }?;
                return Ok(Lane {
                    tx: Sender::Shared(tx),
                    worker: Worker::Shared(actor),
                    root,
                    image,
                });
            }
            let (tx, rx) = mpsc::sync_channel(1);
            let worker = thread::Builder::new()
                .name(format!("plugin-rust-{serial}"))
                .spawn(move || {
                    // SAFETY: only unsafe Artifact::approved can supply the pinned
                    // digest. Image::prepare checks it before loading any bytes.
                    unsafe { owner::execute(held, controller, config, rx, ready) }
                })
                .map_err(|e| e.to_string())?;
            Ok(Lane {
                tx: Sender::Dedicated(tx),
                worker: Worker::Dedicated(worker),
                root,
                image,
            })
        };
        let lane = match start() {
            Ok(lane) => lane,
            Err(e) => {
                self.release(serial, false);
                return Err(e);
            }
        };
        Ok(Arc::new(Instance {
            host: self.clone(),
            serial,
            state: Mutex::new(State::Open(lane)),
        }))
    }
    fn complete_image(
        instance: Arc<Instance>,
        result: Result<Declared>,
    ) -> Result<(Arc<Instance>, Declared)> {
        match result {
            Ok(info) => Ok((instance, info)),
            Err(error) => Err(instance.reject(error)),
        }
    }
}

enum State {
    Open(Lane),
    Retiring,
    Released,
    Quarantined(String),
}
pub(super) struct Instance {
    host: Host,
    serial: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct Cancel {
    token: Arc<Cancellation>,
    acknowledged: bool,
}
impl Drop for Cancel {
    fn drop(&mut self) {
        // An ordinary reply already disposed the plugin future. Waking the
        // owner again would schedule one idle poll for every successful call.
        if !self.acknowledged {
            self.token.request();
        }
    }
}

impl Instance {
    /// Wake an otherwise idle owner after a local registration was abandoned.
    /// A full inbox is already a wakeup. Retirement drains the same queue.
    #[cfg(feature = "services")]
    pub(super) fn wake_rollback(&self) {
        let state = self.state.lock().unwrap();
        if let State::Open(lane) = &*state {
            let (reply, _) = mpsc::sync_channel(1);
            let _ = lane.tx.try_send(Command {
                op: Op::Rollback,
                cancelled: Arc::default(),
                reply: ReplyTo::Sync(reply),
            });
        }
    }
    #[cfg(feature = "services")]
    pub(super) fn enter_image(&self, hook: bool) -> Result<impl Send + Sync + 'static + use<>> {
        let state = self.state.lock().unwrap();
        let State::Open(lane) = &*state else {
            return Err("retired plugin image".into());
        };
        Ok(lane.root.enter_image(hook))
    }
    pub fn dispatch(&self, op: Op, cancelled: &dyn Fn() -> bool) -> Result<Option<crate::Reply>> {
        let start = Instant::now();
        let activation = matches!(&op, Op::Activate);
        let check = || {
            if cancelled() {
                Err("call cancelled")
            } else if activation && start.elapsed() >= self.host.timeout {
                Err("activation timed out")
            } else {
                Ok(())
            }
        };
        let mut cancel = Cancel::default();
        let (reply, rx) = mpsc::sync_channel(1);
        let mut cmd = Command {
            op,
            cancelled: cancel.token.clone(),
            reply: ReplyTo::Sync(reply),
        };
        loop {
            check()?;
            let sent = {
                let state = self.state.lock().unwrap();
                let State::Open(lane) = &*state else {
                    return Err("retired Rust plugin".into());
                };
                // A queue reservation and withdrawal use the same lock.
                lane.tx.try_send(cmd)
            };
            match sent {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(queued)) => {
                    cmd = queued;
                    thread::sleep(POLL);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err("plugin owner unavailable".into());
                }
            }
        }
        loop {
            match rx.recv_timeout(POLL) {
                Ok(v) => {
                    cancel.acknowledged = true;
                    return v;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if activation => check()?,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Cancellation is a request. Keep this admission until the
                    // owner drops the Future and acknowledges completion.
                    if cancelled() {
                        cancel.token.request();
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("plugin execution failed".into());
                }
            }
        }
    }

    #[cfg(feature = "shared-runtime")]
    fn handoff(&self, cmd: Command) -> Result<Option<(Command, Arc<tokio::sync::Notify>)>> {
        let state = self.state.lock().unwrap();
        let State::Open(lane) = &*state else {
            return Err("retired Rust plugin".into());
        };
        // Never retain a sender after withdrawal. A full handoff can still
        // contain a cancelled command awaiting acknowledgement by its owner.
        match lane.tx.try_send(cmd) {
            Ok(()) => Ok(None),
            Err(mpsc::TrySendError::Full(cmd)) => Ok(Some((cmd, lane.root.counts.room()))),
            Err(mpsc::TrySendError::Disconnected(_)) => Err("plugin owner unavailable".into()),
        }
    }

    #[cfg(feature = "shared-runtime")]
    pub async fn dispatch_async(&self, op: Op) -> owner::Outcome {
        let mut cancel = Cancel::default();
        let (reply, rx) = tokio::sync::oneshot::channel();
        let cmd = Command {
            op,
            cancelled: cancel.token.clone(),
            reply: ReplyTo::Async(reply),
        };
        if let Some((mut pending, room)) = self.handoff(cmd)? {
            loop {
                // Subscribe before rechecking to cover a dequeue or close
                // between try_send and suspension. Only unsent work retries.
                let ready = room.notified();
                let Some((unsent, _)) = self.handoff(pending)? else {
                    break;
                };
                pending = unsent;
                ready.await;
            }
        }
        let result = rx.await.map_err(|_| "plugin execution failed")?;
        cancel.acknowledged = true;
        result
    }

    // Preserve the activation error even if undo also quarantines the image.
    // The registry keeps the independent, typed evidence of quarantine.
    pub(super) fn reject(&self, reason: String) -> String {
        match self.shutdown() {
            Ok(()) => reason,
            Err(cleanup) => format!("{reason}, candidate cleanup failed: {cleanup}"),
        }
    }

    pub fn shutdown(&self) -> Result<()> {
        let lane = {
            let mut state = self.state.lock().unwrap();
            match &*state {
                State::Released => return Ok(()),
                State::Retiring => return Err("retirement in progress".into()),
                State::Quarantined(why) => return Err(why.clone()),
                State::Open(_) => (),
            }
            let State::Open(lane) = std::mem::replace(&mut *state, State::Retiring) else {
                unreachable!()
            };
            lane
        };
        #[cfg(feature = "shared-runtime")]
        lane.root.counts.close_inbox();
        self.host
            .registry
            .lock()
            .unwrap()
            .live
            .get_mut(&self.serial)
            .unwrap()
            .0
            .retiring = true;
        let file = lane.image.clone();
        let outcome = supervisor::retire(lane, self.host.timeout);
        let mut state = self.state.lock().unwrap();
        match outcome {
            Ok(unmapped) => {
                drop(file);
                self.host.release(self.serial, unmapped);
                *state = State::Released;
                Ok(())
            }
            Err(reason) => {
                let error = format!("restart_required: {reason}");
                let mut registry = self.host.registry.lock().unwrap();
                let entry = &mut registry.live.get_mut(&self.serial).unwrap().0;
                BLOCKED.lock().unwrap().push((entry.name, file));
                entry.quarantine = Some(error.clone());
                *state = State::Quarantined(error.clone());
                Err(error)
            }
        }
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::*;

    #[test]
    fn a_live_code_lease_blocks_close_even_after_a_clean_join() {
        let lab = Lab::new();
        let img = lab.build("echo.rs", "lease");
        let h = Host::new(BUDGET, 2, WAIT).unwrap();
        let (plugin, _) = h.load("lease", &artifact(&img, "")).unwrap();
        let lease = match &*plugin.state.lock().unwrap() {
            State::Open(lane) => lane.root.leases.clone(),
            _ => unreachable!(),
        };
        let reason = plugin.shutdown().unwrap_err();
        assert!(reason.contains("outstanding code lease"), "{reason}");
        let report = h.report();
        assert_eq!(report.live[0].outstanding, [0; 5]);
        drop(lease);
        assert_eq!(plugin.shutdown().unwrap_err(), reason);
        assert_eq!(h.report().unmapped, 0);
        assert!(mapped(report.live[0].inode.unwrap()));
        assert!(
            plugin
                .dispatch(Op::Call(request("late")), &|| false)
                .is_err()
        );
    }

    #[test]
    fn concurrent_retirement_consumes_a_single_permit() {
        let lab = Lab::new();
        let img = lab.build("echo.rs", "race");
        let h = Host::new(BUDGET, 2, WAIT).unwrap();
        let (plugin, _) = h.load("race", &artifact(&img, "")).unwrap();
        let barrier = std::sync::Barrier::new(8);
        thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    barrier.wait();
                    if let Err(e) = plugin.shutdown() {
                        assert_eq!(e, "retirement in progress");
                    }
                });
            }
        });
        assert!(plugin.shutdown().is_ok());
        assert!(h.report().live.is_empty());
        assert_eq!(h.report().unmapped, 1);
    }

    #[cfg(feature = "shared-runtime")]
    #[test]
    fn a_full_owner_handoff_waits_for_room_and_skips_cancelled_senders() {
        let lab = Lab::new();
        let img = lab.build("handoff.rs", "v1");
        let h = Host::new(BUDGET, 2, WAIT)
            .unwrap()
            .with_shared_runtime(1.try_into().unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for shared in [false, true] {
            let mut file = artifact(&img, "");
            if shared {
                // SAFETY: this fixture holds only a counter and a pending future.
                file = unsafe { file.allow_shared() };
            }
            let (plugin, _) = h.load("handoff", &file).unwrap();
            rt.block_on(async {
                let start = |text| {
                    let mut call = Box::pin(plugin.dispatch_async(Op::Call(request(text))));
                    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                    assert!(call.as_mut().poll(&mut cx).is_pending(), "{text}");
                    call
                };
                let hold = start("hold");
                wait(|| h.report().live[0].outstanding[1] == 1);
                let queued = start("queued");
                let cancelled = start("cancelled");
                let next = start("next");
                drop(cancelled);
                drop(hold);
                // Only the actor may wake the sender. A retained transport
                // sender would also prevent the owner from shutting down.
                let reply = tokio::time::timeout(WAIT, next)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(queued.await.unwrap().unwrap().text, "queued-1");
                assert_eq!(reply.text, "next-2");

                let hold = start("hold");
                wait(|| h.report().live[0].outstanding[1] == 1);
                let accepted = start("accepted");
                let mut late = start("late");
                thread::scope(|s| {
                    let close = s.spawn(|| plugin.shutdown());
                    wait(|| h.report().live[0].retiring);
                    // The inbox is still full. Withdrawal must wake the
                    // unsent call even before the owner can take another.
                    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                    let std::task::Poll::Ready(Err(reason)) = late.as_mut().poll(&mut cx) else {
                        panic!("sender not withdrawn");
                    };
                    assert_eq!(reason, "retired Rust plugin");
                    drop(hold);
                    close.join().unwrap().unwrap();
                });
                assert_eq!(accepted.await.unwrap().unwrap().text, "accepted-3");
            });
            plugin.shutdown().unwrap();
            assert!(h.report().live.is_empty());
        }
    }
}
