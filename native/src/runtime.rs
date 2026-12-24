use std::collections::BTreeMap;
use std::fs::File;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    Result,
    linux::{Handle, Image, ReplyArea},
    rules,
};
use plugin_native_abi::abi;

const FRAME_LIMIT: usize = 1024 * 1024;
const POLL: Duration = Duration::from_millis(5);

// A loader can be dropped before process exit. Keep these descriptors
// reserved process-wide so the dynamic linker cannot alias their fd names.
static QUARANTINE: Mutex<Vec<Arc<Image>>> = Mutex::new(Vec::new());

#[derive(Debug, Clone)]
pub struct Mapping {
    pub serial: u64,
    pub id: String,
    pub digest: String,
    pub bytes: u64,
    pub inode: Option<u64>,
    pub retiring: bool,
    pub quarantine: Option<String>,
}

#[derive(Debug)]
pub struct Report {
    pub live: Vec<Mapping>,
    pub unmapped: u64,
    pub bytes: u64,
    pub limit: u64,
}

#[derive(Default)]
struct Registry {
    serial: u64,
    unmapped: u64,
    bytes: u64,
    live: BTreeMap<u64, Mapping>,
}

#[derive(Clone)]
pub struct Loader {
    registry: Arc<Mutex<Registry>>,
    byte_limit: u64,
    per_plugin: usize,
    lifecycle_timeout: Duration,
}

impl Loader {
    /// The limit counts concurrent mappings, never historical updates.
    pub fn new(byte_limit: u64, per_plugin: usize, lifecycle_timeout: Duration) -> Result<Self> {
        if byte_limit == 0 || per_plugin == 0 || lifecycle_timeout.is_zero() {
            return Err("invalid native loader budget".into());
        }
        Ok(Self {
            registry: Arc::default(),
            byte_limit,
            per_plugin,
            lifecycle_timeout,
        })
    }

    fn state(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().expect("native registry")
    }

    pub fn report(&self) -> Report {
        let state = self.state();
        Report {
            live: state.live.values().cloned().collect(),
            unmapped: state.unmapped,
            bytes: state.bytes,
            limit: self.byte_limit,
        }
    }

    pub fn check_detached(&self, id: &str) -> Result<()> {
        for entry in self.state().live.values() {
            if entry.id == id {
                return Err(match &entry.quarantine {
                    Some(reason) => format!("restart_required: native plugin {id}: {reason}"),
                    None => format!("native plugin {id} still active or retiring"),
                });
            }
        }
        Ok(())
    }

    /// Check a whole pending release without creating any instances. The host
    /// can retry a capacity wait before recording a rejected startup attempt.
    /// The reservation itself checks again under the registry lock.
    pub fn check_capacity(&self, changes: &BTreeMap<&str, u64>) -> Result<()> {
        let state = self.state();
        let mut used = state.bytes;
        for (&id, &bytes) in changes {
            self.check(&state, id, used, bytes)?;
            used += bytes;
        }
        Ok(())
    }

    fn check(&self, state: &Registry, id: &str, used: u64, bytes: u64) -> Result<()> {
        let same = state.live.values().filter(|m| m.id == id);
        let blocked = same.clone().any(|m| m.quarantine.is_some());
        if !rules::may_reserve(
            blocked,
            same.count(),
            self.per_plugin,
            used,
            bytes,
            self.byte_limit,
        ) {
            return Err(if blocked {
                format!("restart_required: native plugin {id} quarantined")
            } else {
                format!("native mapping budget exceeded for {id}")
            });
        }
        Ok(())
    }

    fn reserve(&self, id: &str, digest: &str, bytes: u64) -> Result<u64> {
        let mut state = self.state();
        self.check(&state, id, state.bytes, bytes)?;
        let serial = state
            .serial
            .checked_add(1)
            .ok_or("native identity exhausted")?;
        state.serial = serial;
        state.bytes += bytes;
        state.live.insert(
            serial,
            Mapping {
                serial,
                id: id.to_owned(),
                digest: digest.to_owned(),
                bytes,
                inode: None,
                retiring: false,
                quarantine: None,
            },
        );
        Ok(serial)
    }

    fn release(&self, serial: u64, unmapped: bool) {
        let mut state = self.state();
        let mapping = state.live.remove(&serial).expect("reserved native image");
        state.bytes -= mapping.bytes;
        state.unmapped += u64::from(unmapped);
    }

    /// # Safety
    /// The digest must identify an audited SDK v1 cdylib and trusted system
    /// dependencies. Neither initializers, plugin code nor finalizers may leave
    /// untracked work, TLS on other threads, signals, callbacks, or pointers in
    /// the host. Plugins must use SDK Tasks for concurrent work, honor the frame
    /// contract and return normally. Never pass arbitrary third-party code.
    pub unsafe fn load(
        &self,
        id: &str,
        file: File,
        digest: &str,
        config: Vec<u8>,
    ) -> Result<Instance> {
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if id.is_empty() || id.len() > 128 || config.len() > FRAME_LIMIT || size == 0 {
            return Err("invalid native plugin identity, configuration or file".into());
        }
        let serial = self.reserve(id, digest, size)?;
        let image = match Image::copy(file, size, digest, serial) {
            Ok(image) => Arc::new(image),
            Err(error) => {
                self.release(serial, false);
                return Err(error);
            }
        };
        self.state().live.get_mut(&serial).unwrap().inode = Some(image.inode);
        let lib = image.clone();
        let name = id.to_owned();
        let (sender, requests) = mpsc::sync_channel(1);
        let (ready, started) = mpsc::sync_channel(1);
        let worker = match thread::Builder::new()
            .name(format!("aios-native-{serial}"))
            .spawn(move || {
                // Only this thread may enter the image, including its constructors.
                // SAFETY: the caller approved exactly the bytes verified by Image::copy.
                unsafe { execute(lib, name, config, requests, ready) }
            }) {
            Ok(worker) => worker,
            Err(error) => {
                self.release(serial, false);
                return Err(error.to_string());
            }
        };
        let instance = Instance {
            loader: self.clone(),
            serial,
            lane: Mutex::new(Some(Lane {
                sender,
                worker,
                image,
            })),
        };
        match started
            .recv_timeout(self.lifecycle_timeout)
            .unwrap_or_else(|error| Err(format!("native startup incomplete: {error}")))
        {
            Ok(()) => Ok(instance),
            Err(error) => match instance.shutdown() {
                Ok(()) => Err(error),
                Err(cleanup) => Err(format!("{error}; {cleanup}")),
            },
        }
    }
}

struct Request {
    method: String,
    input: Vec<u8>,
    cancel: Arc<AtomicU8>,
    reply: mpsc::SyncSender<Result<Vec<u8>>>,
}

/// The worker cannot give up its handle until the SDK has been asked to drain.
/// Only join() yields this value. A disconnected channel alone proves nothing.
struct End {
    handle: Option<Handle>,
    stopped: Result<()>,
}

struct Lane {
    sender: mpsc::SyncSender<Request>,
    worker: JoinHandle<End>,
    image: Arc<Image>,
}

pub struct Instance {
    loader: Loader,
    serial: u64,
    lane: Mutex<Option<Lane>>,
}

impl Instance {
    /// The same instance serializes requests. Independent plugin instances can
    /// run in parallel. Cancellation does not grant permission to unload code.
    pub fn call(
        &self,
        method: &str,
        input: Vec<u8>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>> {
        self.dispatch(method, input, cancelled, false)
    }

    /// Capability and catalog negotiation belong to activation. A hung
    /// candidate must not hold up the control path indefinitely.
    pub fn probe(&self, method: &str, input: Vec<u8>) -> Result<Vec<u8>> {
        self.dispatch(method, input, &|| false, true)
    }

    fn dispatch(
        &self,
        method: &str,
        input: Vec<u8>,
        cancelled: &dyn Fn() -> bool,
        probe: bool,
    ) -> Result<Vec<u8>> {
        let start = Instant::now();
        if cancelled() {
            return Err("native call cancelled".into());
        }
        if method.is_empty() || method.len() > 128 || input.len() > FRAME_LIMIT {
            return Err("invalid native method or oversized input".into());
        }
        let cancel = Arc::new(AtomicU8::new(0));
        let (reply, receive) = mpsc::sync_channel(1);
        let mut request = Request {
            method: method.to_owned(),
            input,
            cancel: cancel.clone(),
            reply,
        };
        loop {
            // Do not block the retirement gate while waiting for queue space.
            let result = {
                let slot = self.lane.lock().expect("native lane");
                let lane = slot.as_ref().ok_or("native plugin retired")?;
                lane.sender.try_send(request)
            };
            match result {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(pending)) => {
                    if probe && start.elapsed() >= self.loader.lifecycle_timeout {
                        return Err("native capability check timed out".into());
                    }
                    if cancelled() {
                        return Err("native call cancelled".into());
                    }
                    request = pending;
                    thread::sleep(POLL);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err("native execution thread unavailable".into());
                }
            }
        }
        loop {
            match receive.recv_timeout(POLL) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("native execution thread exited".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout)
                    if probe && start.elapsed() >= self.loader.lifecycle_timeout =>
                {
                    cancel.store(1, Ordering::Release);
                    return Err("native capability check timed out".into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) if cancelled() => {
                    cancel.store(1, Ordering::Release);
                }
                Err(_) => {}
            }
        }
    }

    pub fn shutdown(&self) -> Result<()> {
        let mut slot = self.lane.lock().expect("native lane");
        let Some(lane) = slot.take() else {
            return match self.loader.state().live.get(&self.serial) {
                Some(entry) => Err(match &entry.quarantine {
                    Some(reason) => {
                        format!("restart_required: native image {}: {reason}", self.serial)
                    }
                    None => "native retirement pending".into(),
                }),
                None => Ok(()),
            };
        };
        self.loader
            .state()
            .live
            .get_mut(&self.serial)
            .unwrap()
            .retiring = true;
        let Lane {
            sender,
            worker,
            image,
        } = lane;
        // There is exactly one sender. Removing it closes admission permanently.
        drop(sender);
        drop(slot);
        let result = finish(worker, &image, self.loader.lifecycle_timeout);
        match result {
            Ok(unmapped) => {
                // The last file descriptor must be closed before the registry
                // exposes a free slot or reports the generation as detached.
                drop(image);
                self.loader.release(self.serial, unmapped);
                Ok(())
            }
            Err(reason) => {
                // A still-mapped library may be found by its old /proc/self/fd/N
                // name. Never recycle that descriptor, or the budget it owns.
                QUARANTINE.lock().expect("native quarantine").push(image);
                self.loader
                    .state()
                    .live
                    .get_mut(&self.serial)
                    .unwrap()
                    .quarantine = Some(reason.clone());
                Err(format!(
                    "restart_required: native image {}: {reason}",
                    self.serial
                ))
            }
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn finish(worker: JoinHandle<End>, image: &Arc<Image>, timeout: Duration) -> Result<bool> {
    // is_finished() can be true while thread-local destructors still run.
    // The supervisor needs a separate permit to close. After a timeout in
    // join(), dropping the channel prevents even a late join from unloading.
    let start = Instant::now();
    let (tx, rx) = mpsc::sync_channel(1);
    let (permit, close) = mpsc::sync_channel::<(Handle, Arc<Image>)>(1);
    let (ack, closed) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("aios-native-join".into())
        .spawn(move || {
            let joined = worker.join().map_err(|_| "native execution thread failed");
            if tx.send(joined).is_ok()
                && let Ok((handle, image)) = close.recv()
            {
                // dlclose can itself run arbitrary library finalizers. Keep
                // them off the host reaper and never retry an issued close.
                let result = handle.close(&image);
                drop(image);
                let _ = ack.send(result);
            }
        })
        .map_err(|e| format!("cannot supervise native shutdown: {e}"))?;
    let left = || timeout.saturating_sub(start.elapsed());
    let joined = rx.recv_timeout(left()).map_err(|err| match err {
        mpsc::RecvTimeoutError::Timeout => "native shutdown timed out; library retained",
        mpsc::RecvTimeoutError::Disconnected => "native join supervisor failed",
    })?;
    let stopped = joined.as_ref().is_ok_and(|end| end.stopped.is_ok());
    if !rules::may_close(Arc::strong_count(image), joined.is_ok(), stopped) {
        return Err(joined
            .ok()
            .and_then(|end| end.stopped.err())
            .unwrap_or_else(|| "native execution thread or image lease not released".into()));
    }
    let end = joined.map_err(|_| "native thread did not join")?;
    match end.handle {
        Some(handle) => {
            if left().is_zero() {
                return Err("native shutdown timed out before dlclose; library retained".into());
            }
            permit
                .send((handle, image.clone()))
                .map_err(|_| "native close supervisor failed")?;
            closed.recv_timeout(left()).map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => "native dlclose timed out; release unconfirmed",
                mpsc::RecvTimeoutError::Disconnected => "native close supervisor failed",
            })??;
            Ok(true)
        }
        None if !image.mapped(None)? => Ok(false),
        None => Err("rejected native image remains mapped".into()),
    }
}

/// SAFETY: same preconditions as Loader::load.
unsafe fn execute(
    image: Arc<Image>,
    id: String,
    config: Vec<u8>,
    requests: mpsc::Receiver<Request>,
    ready: mpsc::SyncSender<Result<()>>,
) -> End {
    // SAFETY: private copy of the approved image, held through join.
    let handle = match unsafe { Handle::open(&image) } {
        Ok(h) => h,
        Err(error) => {
            let _ = ready.send(Err(error));
            return End {
                handle: None,
                stopped: Ok(()),
            };
        }
    };
    let stopped = match handle.entry(&image) {
        Ok(entry) => run(entry, id, config, requests, ready),
        Err(error) => {
            let _ = ready.send(Err(error));
            Ok(()) // No SDK instance was constructed.
        }
    };
    End {
        handle: Some(handle),
        stopped,
    }
}

fn run(
    entry: abi::Entry,
    id: String,
    config: Vec<u8>,
    requests: mpsc::Receiver<Request>,
    ready: mpsc::SyncSender<Result<()>>,
) -> Result<()> {
    let mut area = match ReplyArea::new(FRAME_LIMIT) {
        Ok(area) => area,
        Err(error) => {
            let _ = ready.send(Err(error));
            return Ok(());
        }
    };
    let no_cancel = AtomicU8::new(0);
    let mut invoke = |op, method: &str, input: &[u8], cancel: &AtomicU8| {
        let output = area.bytes();
        let frame = abi::Frame {
            operation: op,
            method: method.as_ptr(),
            method_len: method.len(),
            input: input.as_ptr(),
            input_len: input.len(),
            output: output.as_mut_ptr(),
            capacity: output.len(),
            cancel: cancel.as_ptr(),
        };
        // SAFETY: the frame is borrowed for this call only. Only host storage
        // is ever read after return. The entry cannot outlive this worker.
        let code = unsafe { entry(&frame) };
        decode(output, code)
    };
    let identity = invoke(abi::IDENTIFY, "", &[], &no_cancel);
    if identity.as_deref() != Ok(id.as_bytes()) {
        let _ = ready.send(Err(format!("native identity mismatch for {id}")));
        return Ok(());
    }
    let start = invoke(abi::START, "", &config, &no_cancel).map(|_| ());
    let opened = start.is_ok();
    if ready.send(start).is_ok() && opened {
        for request in requests {
            let result = if request.cancel.load(Ordering::Acquire) != 0 {
                Err("native call cancelled before dispatch".into())
            } else {
                invoke(abi::CALL, &request.method, &request.input, &request.cancel)
            };
            let _ = request.reply.send(result);
        }
    }
    invoke(abi::STOP, "", &[], &no_cancel).map(|_| ())
}

fn decode(buffer: &[u8], code: isize) -> Result<Vec<u8>> {
    match code {
        abi::PANIC => Err("native plugin panicked".into()),
        abi::OVERFLOW => Err("native response exceeds frame limit".into()),
        abi::INVALID => Err("invalid native request".into()),
        n if n >= 0 => buffer
            .get(..n as usize)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| "invalid native response length".into()),
        n => match buffer.get(..(!n) as usize) {
            Some(bytes) => Err(String::from_utf8_lossy(bytes).into_owned()),
            None => Err("invalid native failure length".into()),
        },
    }
}
