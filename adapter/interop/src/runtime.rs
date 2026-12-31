use std::{
    collections::{HashMap, HashSet},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use tokio::{
    io::BufReader,
    net::UnixListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Semaphore, mpsc, oneshot},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::{
    CallOptions, Contract, ContractInvoker, InteropError, Result, RoutedCall, WorkerSpec,
    protocol::{
        Cancel, CancelReason, Channel, Frame, Hello, Request, ResponseStatus, WRITER_CAPACITY,
        read_frame, response, validate_frame, write_frame,
    },
    reference::{ReferenceGrants, ReferenceKind, reference_from_value},
};

const MAX_ACTIVE_CALLS: usize = 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

tokio::task_local! {
    static CURRENT_REQUEST_ID: String;
}

/// Return the active host request UUID inside a Rust [`ContractInvoker`].
/// Providers use it as `parent_request_id` for nested calls.
pub fn current_request_id() -> Option<String> {
    CURRENT_REQUEST_ID.try_with(Clone::clone).ok()
}

#[derive(Clone)]
pub struct Interop {
    inner: Arc<InteropInner>,
}

struct InteropInner {
    root: PathBuf,
    owner_uid: u32,
    workers: RwLock<HashMap<String, Arc<WorkerControl>>>,
    bindings: RwLock<HashMap<BindingKey, Binding>>,
    references: ReferenceGrants,
    active: Mutex<HashMap<String, ActiveRequest>>,
    waits: Mutex<HashMap<String, HashMap<String, usize>>>,
    call_slots: Arc<Semaphore>,
    lifecycle: tokio::sync::Mutex<()>,
    shutting_down: AtomicBool,
    revocations: Mutex<RevocationRegistry>,
}

#[derive(Default)]
struct RevocationRegistry {
    listeners: Vec<Weak<dyn WorkerRevocationListener>>,
    revoked: Vec<WorkerRevocation>,
}

impl Drop for InteropInner {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        let workers = self
            .workers
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for worker in workers.values() {
            worker.stopping.store(true, Ordering::Release);
            worker.healthy.store(false, Ordering::Release);
        }
        for worker in workers.values() {
            match worker.child.try_lock() {
                Ok(mut child) => {
                    let _ = child.start_kill();
                }
                Err(_) => {
                    // A synchronous fallback cannot block a Tokio runtime thread.
                    // A short-lived dedicated thread waits for the process lock
                    // and still guarantees a kill after the owner has gone.
                    let worker = worker.clone();
                    let _ = std::thread::Builder::new()
                        .name("unified-adapter-interop-drop-reaper".into())
                        .spawn(move || {
                            let mut child = worker.child.blocking_lock();
                            let _ = child.start_kill();
                        });
                }
            }
            cleanup_worker_directory(&worker.directory);
        }
    }
}

struct ActiveRequest {
    consumer: String,
    provider: String,
    deadline: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BindingKey {
    consumer: String,
    provider: String,
    service: String,
    version: String,
    method: String,
}

#[derive(Clone)]
struct Binding {
    contract: Contract,
    sync: bool,
    invoker: Option<Arc<dyn ContractInvoker>>,
}

struct WorkerControl {
    id: String,
    epoch: u64,
    pid: u32,
    spec: WorkerSpec,
    directory: PathBuf,
    healthy: AtomicBool,
    revoked: AtomicBool,
    ready: AtomicBool,
    stopping: AtomicBool,
    channels: RwLock<Channels>,
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>,
    incoming: Mutex<HashMap<String, Arc<IncomingRequest>>>,
    child: tokio::sync::Mutex<Child>,
    stdio: Mutex<WorkerStdio>,
}

#[derive(Default)]
struct Channels {
    control: Option<mpsc::Sender<Frame>>,
    sync: Option<mpsc::Sender<Frame>>,
}

#[derive(Default)]
struct WorkerStdio {
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
}

struct IncomingRequest {
    target: Mutex<Option<CancelTarget>>,
}

struct CancelTarget {
    worker: Arc<WorkerControl>,
    request_id: String,
    channel: Channel,
}

/// One revoked worker epoch. The worker id is stable across restarts; `epoch`
/// identifies the exact process generation that was revoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRevocation {
    pub worker_id: String,
    pub epoch: u64,
}

/// Receives unexpected worker revocation notifications.
///
/// Callbacks run on the revoking task after transport locks are released and
/// must return promptly (spawn an async task for follow-up work). Delivery is
/// at-least-once per registration: late registrants receive previously recorded
/// revocations and must ignore ids/epochs they have already retired.
pub trait WorkerRevocationListener: Send + Sync + 'static {
    fn worker_revoked(&self, revocation: WorkerRevocation);
}

/// A stable handle to one process epoch. Restart returns a replacement handle.
#[derive(Clone)]
pub struct WorkerHandle {
    worker: Arc<WorkerControl>,
    interop: Weak<InteropInner>,
}

impl Interop {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let owner_uid = std::fs::metadata(&root)?.uid();
        Ok(Self {
            inner: Arc::new(InteropInner {
                root,
                owner_uid,
                workers: RwLock::new(HashMap::new()),
                bindings: RwLock::new(HashMap::new()),
                references: ReferenceGrants::default(),
                active: Mutex::new(HashMap::new()),
                waits: Mutex::new(HashMap::new()),
                call_slots: Arc::new(Semaphore::new(MAX_ACTIVE_CALLS)),
                lifecycle: tokio::sync::Mutex::new(()),
                shutting_down: AtomicBool::new(false),
                revocations: Mutex::new(RevocationRegistry::default()),
            }),
        })
    }

    pub async fn spawn(&self, spec: WorkerSpec) -> Result<WorkerHandle> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err(InteropError::unavailable("interop is shutting down"));
        }
        if spec.program.as_os_str().is_empty() {
            return Err(InteropError::invalid("worker program is empty"));
        }
        let id = Uuid::new_v4().to_string();
        self.inner.spawn_worker(id, 1, spec).await
    }

    pub async fn stop(&self, id: &str) -> Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let worker = self.inner.worker_control(id)?;
        self.inner.stop_worker(&worker).await
    }

    pub async fn restart(&self, id: &str) -> Result<WorkerHandle> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let old = self.inner.worker_control(id)?;
        let spec = old.spec.clone();
        let next_epoch = old
            .epoch
            .checked_add(1)
            .ok_or_else(|| InteropError::internal("worker epoch overflow"))?;
        self.inner.stop_worker(&old).await?;
        self.inner
            .workers
            .write()
            .expect("workers poisoned")
            .remove(id);
        self.inner.spawn_worker(id.into(), next_epoch, spec).await
    }

    pub fn worker(&self, id: &str) -> Option<WorkerHandle> {
        self.inner
            .workers
            .read()
            .expect("workers poisoned")
            .get(id)
            .map(|worker| WorkerHandle {
                worker: worker.clone(),
                interop: Arc::downgrade(&self.inner),
            })
    }

    /// Register a listener for unexpected worker revocations. Interop holds
    /// only a weak reference so listener lifetimes stay with their owner.
    /// Previously recorded revocations are replayed outside locks so a worker
    /// that exited before registration is still observed; listeners must fence
    /// stale epochs and tolerate repeated delivery. Deliberate stops/restarts
    /// and interop shutdown do not emit notifications.
    pub fn on_worker_revoked(&self, listener: Arc<dyn WorkerRevocationListener>) {
        let replay = {
            let mut registry = self
                .inner
                .revocations
                .lock()
                .expect("revocation registry poisoned");
            if self.inner.shutting_down.load(Ordering::Acquire) {
                return;
            }
            registry
                .listeners
                .retain(|listener| listener.upgrade().is_some());
            registry.listeners.push(Arc::downgrade(&listener));
            registry.revoked.clone()
        };
        for revocation in replay {
            listener.worker_revoked(revocation);
        }
    }

    pub fn reference_stats(&self) -> crate::reference::ReferenceStats {
        self.inner.references.stats()
    }

    pub fn workers(&self) -> Vec<WorkerHandle> {
        let workers = self.inner.workers.read().expect("workers poisoned");
        let mut ids: Vec<_> = workers.keys().cloned().collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|id| {
                workers.get(&id).map(|worker| WorkerHandle {
                    worker: worker.clone(),
                    interop: Arc::downgrade(&self.inner),
                })
            })
            .collect()
    }

    /// Register a Rust provider for every method in a dedicated contract.
    pub fn bind(
        &self,
        consumer: impl Into<String>,
        provider: impl Into<String>,
        contract: Contract,
        invoker: Arc<dyn ContractInvoker>,
    ) -> Result<()> {
        self.inner
            .install_binding(consumer.into(), provider.into(), contract, Some(invoker))
    }

    /// Register a worker provider without giving it a Rust forwarding hook.
    pub fn bind_remote(
        &self,
        consumer: impl Into<String>,
        provider: impl Into<String>,
        contract: Contract,
    ) -> Result<()> {
        self.inner
            .install_binding(consumer.into(), provider.into(), contract, None)
    }

    /// Call an explicitly bound provider. This is also the entry point used by
    /// a DSH Kernel provider; it never opens an arbitrary forwarding operation.
    pub async fn call_provider(&self, call: RoutedCall) -> Result<Value> {
        self.inner.route(call, None, None).await
    }

    /// Route through the same binding as [`Interop::call_provider`], but always
    /// dispatch to its worker even when that binding also has a Rust invoker.
    /// The consumer, parent, deadline, and reference direction stay unchanged.
    pub async fn call_remote(&self, call: RoutedCall) -> Result<Value> {
        self.inner.route_remote(call, None, None).await
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.inner.shutting_down.store(true, Ordering::Release);
        let workers: Vec<_> = self
            .inner
            .workers
            .write()
            .expect("workers poisoned")
            .drain()
            .map(|(_, worker)| worker)
            .collect();
        let mut first_error = None;
        for worker in workers {
            if let Err(error) = self.inner.stop_worker(&worker).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    }
}

impl std::fmt::Debug for WorkerHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkerHandle")
            .field("id", &self.id())
            .field("epoch", &self.epoch())
            .field("pid", &self.pid())
            .field("healthy", &self.healthy())
            .finish()
    }
}

impl WorkerHandle {
    pub fn id(&self) -> &str {
        &self.worker.id
    }

    pub fn epoch(&self) -> u64 {
        self.worker.epoch
    }

    pub fn pid(&self) -> u32 {
        self.worker.pid
    }

    pub fn healthy(&self) -> bool {
        self.worker.healthy.load(Ordering::Acquire)
    }

    /// Check the actual child process, not merely the interop channel state.
    /// A revoked transport can coexist with a live native SDK process.
    pub async fn process_exited(&self) -> Result<bool> {
        let mut child = self.worker.child.lock().await;
        Ok(child.try_wait().map_err(InteropError::from)?.is_some())
    }

    /// Take the process stdin when `pipe_stdio` was enabled. This stream is not
    /// used by either protocol channel.
    pub fn take_stdin(&self) -> Option<ChildStdin> {
        self.worker
            .stdio
            .lock()
            .expect("worker stdio poisoned")
            .stdin
            .take()
    }

    /// Take the process stdout when `pipe_stdio` was enabled.
    pub fn take_stdout(&self) -> Option<ChildStdout> {
        self.worker
            .stdio
            .lock()
            .expect("worker stdio poisoned")
            .stdout
            .take()
    }

    pub async fn call(
        &self,
        service: &str,
        version: &str,
        method: &str,
        payload: Value,
        options: CallOptions,
    ) -> Result<Value> {
        let interop = self
            .interop
            .upgrade()
            .ok_or_else(|| InteropError::unavailable("interop has been shut down"))?;
        let current = interop
            .workers
            .read()
            .expect("workers poisoned")
            .get(self.id())
            .cloned();
        if current
            .as_ref()
            .is_none_or(|current| !Arc::ptr_eq(current, &self.worker))
        {
            return Err(InteropError::new(
                "binding_retired",
                "worker handle belongs to a retired epoch",
            ));
        }
        if !self.healthy() {
            return Err(InteropError::unavailable(
                "consumer worker is not connected",
            ));
        }
        let timeout = options.timeout.unwrap_or(DEFAULT_TIMEOUT);
        let timeout_ms = u64::try_from(timeout.as_millis())
            .map_err(|_| InteropError::invalid("call deadline overflow"))?;
        let deadline = now_ms()
            .checked_add(timeout_ms)
            .ok_or_else(|| InteropError::invalid("call deadline overflow"))?;
        interop
            .route(
                RoutedCall {
                    consumer: self.id().into(),
                    provider: String::new(),
                    contract: Contract {
                        service: service.into(),
                        version: version.into(),
                        methods: Vec::new(),
                    },
                    method: method.into(),
                    payload,
                    parent: options.parent_request_id,
                    deadline: Some(deadline),
                },
                None,
                None,
            )
            .await
    }
}

impl InteropInner {
    fn worker_control(&self, id: &str) -> Result<Arc<WorkerControl>> {
        self.workers
            .read()
            .expect("workers poisoned")
            .get(id)
            .cloned()
            .ok_or_else(|| InteropError::unavailable(format!("unknown worker {id}")))
    }

    fn handle(self: &Arc<Self>, worker: Arc<WorkerControl>) -> WorkerHandle {
        WorkerHandle {
            worker,
            interop: Arc::downgrade(self),
        }
    }

    async fn spawn_worker(
        self: &Arc<Self>,
        id: String,
        epoch: u64,
        spec: WorkerSpec,
    ) -> Result<WorkerHandle> {
        let directory = self.root.join(&id);
        if directory.exists() {
            std::fs::remove_dir_all(&directory)?;
        }
        std::fs::create_dir(&directory)?;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
        let control_path = directory.join("control.sock");
        let sync_path = directory.join("sync.sock");
        let result = self
            .spawn_worker_in_directory(
                id.clone(),
                epoch,
                spec,
                &directory,
                &control_path,
                &sync_path,
            )
            .await;
        match result {
            Ok(worker) => Ok(worker),
            Err(error) => {
                let _ = std::fs::remove_file(&control_path);
                let _ = std::fs::remove_file(&sync_path);
                let _ = std::fs::remove_dir(&directory);
                Err(error)
            }
        }
    }

    async fn spawn_worker_in_directory(
        self: &Arc<Self>,
        id: String,
        epoch: u64,
        spec: WorkerSpec,
        directory: &Path,
        control_path: &Path,
        sync_path: &Path,
    ) -> Result<WorkerHandle> {
        let control_listener = UnixListener::bind(control_path)?;
        let sync_listener = UnixListener::bind(sync_path)?;
        let token = Uuid::new_v4().to_string();
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .envs(&spec.env)
            .env("AIOS_INTEROP_CONTROL", control_path)
            .env("AIOS_INTEROP_SYNC", sync_path)
            .env("AIOS_INTEROP_TOKEN", &token)
            .env("AIOS_INTEROP_WORKER", &id)
            .env("AIOS_INTEROP_EPOCH", epoch.to_string())
            .kill_on_drop(true);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        if spec.pipe_stdio {
            command.stdin(std::process::Stdio::piped());
            command.stdout(std::process::Stdio::piped());
        } else {
            command.stdin(std::process::Stdio::null());
            command.stdout(std::process::Stdio::null());
        }
        command.stderr(std::process::Stdio::inherit());
        let mut child = command.spawn().map_err(|error| {
            InteropError::unavailable(format!("cannot spawn {}: {error}", spec.program.display()))
        })?;
        let pid = child
            .id()
            .ok_or_else(|| InteropError::unavailable("spawned worker has no process id"))?;
        let stdio = WorkerStdio {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
        };
        let worker = Arc::new(WorkerControl {
            id: id.clone(),
            epoch,
            pid,
            spec: spec.clone(),
            directory: directory.into(),
            healthy: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            channels: RwLock::new(Channels::default()),
            pending: Mutex::new(HashMap::new()),
            incoming: Mutex::new(HashMap::new()),
            child: tokio::sync::Mutex::new(child),
            stdio: Mutex::new(stdio),
        });

        let startup = async {
            tokio::try_join!(
                accept_hello(
                    &control_listener,
                    Channel::Control,
                    &id,
                    epoch,
                    &token,
                    pid,
                    self.owner_uid,
                ),
                accept_hello(
                    &sync_listener,
                    Channel::Sync,
                    &id,
                    epoch,
                    &token,
                    pid,
                    self.owner_uid,
                ),
            )
        };
        let (control, sync) = match tokio::time::timeout(spec.startup_timeout, startup).await {
            Ok(result) => match result {
                Ok(channels) => channels,
                Err(error) => {
                    self.stop_worker(&worker).await.ok();
                    return Err(error);
                }
            },
            Err(_) => {
                self.stop_worker(&worker).await.ok();
                return Err(InteropError::new(
                    "deadline_exceeded",
                    "worker did not authenticate both channels before startup_timeout",
                ));
            }
        };

        let control_sender = start_channel(self, &worker, Channel::Control, control);
        let sync_sender = start_channel(self, &worker, Channel::Sync, sync);
        {
            let mut channels = worker.channels.write().expect("channels poisoned");
            channels.control = Some(control_sender);
            channels.sync = Some(sync_sender);
        }
        worker.healthy.store(true, Ordering::Release);
        self.workers
            .write()
            .expect("workers poisoned")
            .insert(id, worker.clone());
        worker.ready.store(true, Ordering::Release);
        self.monitor_process(worker.clone());
        Ok(self.handle(worker))
    }

    fn monitor_process(self: &Arc<Self>, worker: Arc<WorkerControl>) {
        let interop = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(25)).await;
                if worker.stopping.load(Ordering::Acquire) {
                    break;
                }
                let exited = {
                    let mut child = worker.child.lock().await;
                    match child.try_wait() {
                        Ok(Some(_)) => true,
                        Ok(None) => false,
                        Err(_) => true,
                    }
                };
                if exited {
                    if let Some(interop) = interop.upgrade() {
                        interop.revoke_worker(&worker);
                    }
                    break;
                }
            }
        });
    }

    async fn stop_worker(&self, worker: &Arc<WorkerControl>) -> Result<()> {
        worker.stopping.store(true, Ordering::Release);
        self.revoke_worker(worker);
        let process_result = {
            let mut child = worker.child.lock().await;
            match child.try_wait() {
                Ok(Some(_)) => Ok(()),
                Ok(None) => {
                    child.start_kill().map_err(InteropError::from)?;
                    child.wait().await.map(|_| ()).map_err(InteropError::from)
                }
                Err(error) => Err(InteropError::from(error)),
            }
        };
        cleanup_worker_directory(&worker.directory);
        process_result
    }

    fn revoke_worker(&self, worker: &Arc<WorkerControl>) {
        worker.healthy.store(false, Ordering::Release);
        if worker.revoked.swap(true, Ordering::AcqRel) {
            return;
        }
        let (control, sync) = {
            let mut channels = worker.channels.write().expect("channels poisoned");
            (channels.control.take(), channels.sync.take())
        };
        drop(control);
        drop(sync);
        let pending = std::mem::take(&mut *worker.pending.lock().expect("pending poisoned"));
        for (_, sender) in pending {
            let _ = sender.send(Err(InteropError::new(
                "outcome_unknown",
                "provider disconnected after the request may have executed",
            )
            .with_started(true)));
        }
        let incoming: Vec<_> = worker
            .incoming
            .lock()
            .expect("incoming poisoned")
            .values()
            .cloned()
            .collect();
        for request in incoming {
            if let Some(target) = request
                .target
                .lock()
                .expect("cancel target poisoned")
                .take()
            {
                send_cancel(
                    &target.worker,
                    &target.request_id,
                    target.channel,
                    CancelReason::Cancelled,
                );
            }
        }
        let replaced = self
            .workers
            .read()
            .expect("workers poisoned")
            .get(&worker.id)
            .is_some_and(|current| !Arc::ptr_eq(current, worker));
        if replaced {
            return;
        }
        self.references.revoke_worker(&worker.id);
        let mut waits = self.waits.lock().expect("wait graph poisoned");
        waits.remove(&worker.id);
        for providers in waits.values_mut() {
            providers.remove(&worker.id);
        }
        drop(waits);
        cleanup_worker_directory(&worker.directory);

        if !worker.stopping.load(Ordering::Acquire) && !self.shutting_down.load(Ordering::Acquire) {
            self.notify_worker_revoked(worker);
        }
    }

    fn notify_worker_revoked(&self, worker: &Arc<WorkerControl>) {
        let notice = WorkerRevocation {
            worker_id: worker.id.clone(),
            epoch: worker.epoch,
        };
        let listeners = {
            let mut registry = self
                .revocations
                .lock()
                .expect("revocation registry poisoned");
            if !registry.revoked.iter().any(|recorded| {
                recorded.worker_id == notice.worker_id && recorded.epoch == notice.epoch
            }) {
                registry.revoked.push(notice.clone());
            }
            let mut live = Vec::new();
            registry.listeners.retain(|weak| {
                if let Some(listener) = weak.upgrade() {
                    live.push(listener);
                    true
                } else {
                    false
                }
            });
            live
        };
        for listener in listeners {
            listener.worker_revoked(notice.clone());
        }
    }

    fn install_binding(
        &self,
        consumer: String,
        provider: String,
        contract: Contract,
        invoker: Option<Arc<dyn ContractInvoker>>,
    ) -> Result<()> {
        if consumer.is_empty()
            || provider.is_empty()
            || contract.service.is_empty()
            || contract.version.is_empty()
            || contract.methods.is_empty()
        {
            return Err(InteropError::invalid(
                "binding requires consumer, provider, service, version and methods",
            ));
        }
        if contract.methods.iter().any(|method| method.name.is_empty()) {
            return Err(InteropError::invalid("binding method name is empty"));
        }
        let mut bindings = self.bindings.write().expect("bindings poisoned");
        for method in &contract.methods {
            let key = BindingKey {
                consumer: consumer.clone(),
                provider: provider.clone(),
                service: contract.service.clone(),
                version: contract.version.clone(),
                method: method.name.clone(),
            };
            bindings.insert(
                key,
                Binding {
                    contract: contract.clone(),
                    sync: method.sync,
                    invoker: invoker.clone(),
                },
            );
        }
        Ok(())
    }

    fn current_epoch(&self, worker: &str) -> Option<u64> {
        self.workers
            .read()
            .expect("workers poisoned")
            .get(worker)
            .filter(|worker| worker.healthy.load(Ordering::Acquire))
            .map(|worker| worker.epoch)
    }

    fn route(
        self: &Arc<Self>,
        call: RoutedCall,
        channel: Option<Channel>,
        incoming: Option<Arc<IncomingRequest>>,
    ) -> RouteFuture {
        self.route_with_dispatch(call, channel, incoming, false)
    }

    fn route_remote(
        self: &Arc<Self>,
        call: RoutedCall,
        channel: Option<Channel>,
        incoming: Option<Arc<IncomingRequest>>,
    ) -> RouteFuture {
        self.route_with_dispatch(call, channel, incoming, true)
    }

    fn route_with_dispatch(
        self: &Arc<Self>,
        call: RoutedCall,
        channel: Option<Channel>,
        incoming: Option<Arc<IncomingRequest>>,
        force_remote: bool,
    ) -> RouteFuture {
        let this = self.clone();
        Box::pin(async move {
            let request_id = Uuid::new_v4().to_string();
            CURRENT_REQUEST_ID
                .scope(
                    request_id.clone(),
                    this.route_inner(request_id, call, channel, incoming, force_remote),
                )
                .await
        })
    }

    async fn route_inner(
        self: Arc<Self>,
        request_id: String,
        mut call: RoutedCall,
        requested_channel: Option<Channel>,
        incoming: Option<Arc<IncomingRequest>>,
        force_remote: bool,
    ) -> Result<Value> {
        let permit = self
            .call_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| InteropError::new("queue_full", "too many active interop calls"))?;
        let deadline = self.effective_deadline(&call)?;
        call.deadline = Some(deadline);
        self.active.lock().expect("active calls poisoned").insert(
            request_id.clone(),
            ActiveRequest {
                consumer: call.consumer.clone(),
                provider: call.provider.clone(),
                deadline,
            },
        );
        let active = ActiveGuard {
            interop: self.clone(),
            request_id: request_id.clone(),
        };
        let _permit = permit;
        if call.contract.service == "interop.reference" {
            return self
                .route_reference(request_id, call, requested_channel, incoming, &active)
                .await;
        }

        let binding = self.resolve_binding(&call)?;
        call.provider = binding.provider.clone();
        active.set_provider(&call.provider);
        let expected = if binding.binding.sync {
            Channel::Sync
        } else {
            Channel::Control
        };
        if requested_channel.is_some_and(|channel| channel != expected) {
            return Err(InteropError::invalid(
                "contract method used on the wrong protocol channel",
            ));
        }
        call.contract = binding.binding.contract.clone();
        let _wait = if binding.binding.sync && requested_channel == Some(Channel::Sync) {
            Some(WaitGuard::enter(
                self.clone(),
                &call.consumer,
                &call.provider,
            )?)
        } else {
            None
        };
        self.references.authorize_payload(
            &call.payload,
            &call.consumer,
            &call.provider,
            &|owner| self.current_epoch(owner),
        )?;
        self.references.upgrade_aborted_signals(&mut call.payload);
        let mut result = match (force_remote, binding.binding.invoker) {
            (false, Some(invoker)) => self.invoke_rust(invoker, call.clone(), deadline).await,
            _ => {
                self.invoke_remote(
                    &request_id,
                    &call,
                    expected,
                    deadline,
                    incoming,
                    binding.binding.sync,
                )
                .await
            }
        }?;
        self.references
            .authorize_payload(&result, &call.provider, &call.consumer, &|owner| {
                self.current_epoch(owner)
            })
            .map_err(|error| error.with_started(true))?;
        self.references.upgrade_aborted_signals(&mut result);
        Ok(result)
    }

    fn effective_deadline(&self, call: &RoutedCall) -> Result<u64> {
        let now = now_ms();
        let parent_deadline = if let Some(parent) = &call.parent {
            let active = self.active.lock().expect("active calls poisoned");
            let parent = active.get(parent).ok_or_else(|| {
                InteropError::invalid(format!(
                    "parent request {parent} is not active on this host for {}.{} ({} -> {})",
                    call.contract.service, call.method, call.consumer, call.provider
                ))
            })?;
            if call.consumer != parent.consumer && call.consumer != parent.provider {
                return Err(InteropError::permission(
                    "parent request belongs to a different route",
                ));
            }
            Some(parent.deadline)
        } else {
            None
        };
        if let (Some(parent), Some(deadline)) = (parent_deadline, call.deadline)
            && deadline > parent
        {
            return Err(InteropError::invalid(
                "nested deadline exceeds its parent deadline",
            ));
        }
        let deadline = match (call.deadline, parent_deadline) {
            (Some(deadline), Some(parent)) => deadline.min(parent),
            (Some(deadline), None) => deadline,
            (None, Some(parent)) => parent,
            (None, None) => now.saturating_add(DEFAULT_TIMEOUT.as_millis() as u64),
        };
        if deadline <= now {
            Err(
                InteropError::new("deadline_exceeded", "request deadline has already elapsed")
                    .with_started(false),
            )
        } else {
            Ok(deadline)
        }
    }

    fn resolve_binding(&self, call: &RoutedCall) -> Result<ResolvedBinding> {
        let bindings = self.bindings.read().expect("bindings poisoned");
        let binding = if call.provider.is_empty() {
            let mut matches = bindings.iter().filter(|(key, _)| {
                key.consumer == call.consumer
                    && key.service == call.contract.service
                    && key.version == call.contract.version
                    && key.method == call.method
            });
            let (key, binding) = matches.next().ok_or_else(|| {
                InteropError::permission("method is not present in the consumer binding")
            })?;
            if matches.next().is_some() {
                return Err(InteropError::invalid(
                    "consumer binding has ambiguous providers",
                ));
            }
            ResolvedBinding {
                provider: key.provider.clone(),
                binding: binding.clone(),
            }
        } else {
            let key = BindingKey {
                consumer: call.consumer.clone(),
                provider: call.provider.clone(),
                service: call.contract.service.clone(),
                version: call.contract.version.clone(),
                method: call.method.clone(),
            };
            let binding = bindings.get(&key).ok_or_else(|| {
                InteropError::permission("provider is not present in the consumer binding")
            })?;
            ResolvedBinding {
                provider: call.provider.clone(),
                binding: binding.clone(),
            }
        };
        Ok(binding)
    }

    async fn invoke_rust(
        &self,
        invoker: Arc<dyn ContractInvoker>,
        call: RoutedCall,
        deadline: u64,
    ) -> Result<Value> {
        match tokio::time::timeout(duration_until(deadline), invoker.call(call)).await {
            Ok(result) => result,
            Err(_) => Err(InteropError::new(
                "deadline_exceeded",
                "Rust provider exceeded its deadline",
            )
            .with_started(true)),
        }
    }

    async fn invoke_remote(
        &self,
        request_id: &str,
        call: &RoutedCall,
        channel: Channel,
        deadline: u64,
        incoming: Option<Arc<IncomingRequest>>,
        sync: bool,
    ) -> Result<Value> {
        let target = self.worker_control(&call.provider)?;
        if !target.healthy.load(Ordering::Acquire) {
            return Err(InteropError::unavailable(format!(
                "provider {} is not connected",
                call.provider
            )));
        }
        if let Some(incoming) = &incoming {
            *incoming.target.lock().expect("cancel target poisoned") = Some(CancelTarget {
                worker: target.clone(),
                request_id: request_id.into(),
                channel,
            });
        }
        let request = Request {
            v: 1,
            worker: target.id.clone(),
            epoch: target.epoch,
            request_id: request_id.into(),
            parent_request_id: call.parent.clone(),
            service: call.contract.service.clone(),
            method: call.method.clone(),
            version: call.contract.version.clone(),
            payload: call.payload.clone(),
            deadline: Some(deadline),
            sync,
        };
        send_request(&target, request, channel, deadline).await
    }

    async fn route_reference(
        self: Arc<Self>,
        request_id: String,
        mut call: RoutedCall,
        requested_channel: Option<Channel>,
        incoming: Option<Arc<IncomingRequest>>,
        active: &ActiveGuard,
    ) -> Result<Value> {
        if call.contract.version != "1" && call.contract.version != "1.0" {
            return Err(InteropError::new(
                "unsupported",
                "unsupported reference protocol version",
            ));
        }
        if call.method == "release" {
            if requested_channel == Some(Channel::Sync) {
                return Err(InteropError::invalid("release is asynchronous"));
            }
            let references = call
                .payload
                .get("references")
                .and_then(Value::as_array)
                .ok_or_else(|| InteropError::invalid("release requires a references array"))?;
            for value in references {
                let reference = reference_from_value(value)?;
                self.references
                    .authorize_invoke(&reference, &call.consumer, &|owner| {
                        self.current_epoch(owner)
                    })?;
                let remaining = self.references.release(&reference, &call.consumer);
                if call.consumer == reference.owner || !remaining {
                    call.provider = reference.owner.clone();
                    active.set_provider(&call.provider);
                    let forwarded = RoutedCall {
                        provider: call.provider.clone(),
                        payload: serde_json::json!({ "reference": value }),
                        ..call.clone()
                    };
                    match self
                        .invoke_remote(
                            &request_id,
                            &forwarded,
                            Channel::Control,
                            call.deadline.expect("deadline installed"),
                            incoming.clone(),
                            false,
                        )
                        .await
                    {
                        Ok(_) => self.references.complete_release(&reference),
                        Err(error) => {
                            if error.started() {
                                // Timeout or an unknown outcome may still destroy
                                // the object after a late owner response.
                                self.references.complete_release(&reference);
                            } else {
                                self.references.cancel_release(&reference);
                            }
                            return Err(error);
                        }
                    }
                }
            }
            return Ok(Value::Null);
        }
        let reference = reference_from_value(
            call.payload
                .get("reference")
                .ok_or_else(|| InteropError::invalid("reference payload is missing"))?,
        )?;
        self.references
            .authorize_invoke(&reference, &call.consumer, &|owner| {
                self.current_epoch(owner)
            })?;
        match call.method.as_str() {
            "invoke" => {
                if reference.kind == ReferenceKind::Signal {
                    return Err(InteropError::invalid("a signal is not invocable"));
                }
                if !call.payload.get("args").is_some_and(Value::is_array) {
                    return Err(InteropError::invalid("invoke requires an args array"));
                }
                if !call
                    .payload
                    .get("method")
                    .is_some_and(|method| method.is_null() || method.is_string())
                {
                    return Err(InteropError::invalid(
                        "invoke method must be a string or null",
                    ));
                }
            }
            "signalAbort" => {
                if reference.kind != ReferenceKind::Signal {
                    return Err(InteropError::invalid("signalAbort requires a signal"));
                }
            }
            _ => {
                return Err(InteropError::new(
                    "unsupported",
                    "unknown reference operation",
                ));
            }
        }
        if call.method == "signalAbort" {
            if call.consumer == reference.owner {
                self.references.record_owner_signal_abort(&reference);
            }
            let recipients = if call.consumer == reference.owner {
                self.references
                    .grantees(&reference)
                    .into_iter()
                    .filter(|grantee| grantee != &call.consumer)
                    .collect::<Vec<_>>()
            } else {
                vec![reference.owner.clone()]
            };
            let mut outcome = serde_json::json!({ "handled": "ignored" });
            let mut failure = None;
            for recipient in recipients {
                call.provider = recipient;
                active.set_provider(&call.provider);
                let forwarded = RoutedCall {
                    provider: call.provider.clone(),
                    ..call.clone()
                };
                match self
                    .invoke_remote(
                        &request_id,
                        &forwarded,
                        Channel::Control,
                        call.deadline.expect("deadline installed"),
                        incoming.clone(),
                        false,
                    )
                    .await
                {
                    Ok(value) => {
                        if value.get("handled").and_then(Value::as_str) != Some("ignored") {
                            outcome = value;
                        }
                    }
                    Err(error)
                        if error.code() == "dependency_unavailable"
                            || error.code() == "binding_retired" => {}
                    Err(error) => {
                        if failure.is_none() {
                            failure = Some(error);
                        }
                    }
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
            return Ok(outcome);
        }
        call.provider = reference.owner.clone();
        active.set_provider(&call.provider);
        let promise_method = call.method == "invoke"
            && call
                .payload
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|method| {
                    method == "then"
                        || method == "catch"
                        || method == "finally"
                        || method.ends_with(".then")
                        || method.ends_with(".catch")
                        || method.ends_with(".finally")
                });
        let method_sync = call
            .payload
            .get("methodSync")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| InteropError::invalid("reference methodSync must be a boolean"))
            })
            .transpose()?;
        let sync =
            call.method == "invoke" && !promise_method && method_sync.unwrap_or(reference.sync);
        let channel = if sync {
            Channel::Sync
        } else {
            Channel::Control
        };
        if requested_channel.is_some_and(|requested| requested != channel) {
            return Err(InteropError::invalid(
                "reference operation used on the wrong protocol channel",
            ));
        }
        // A nested reference callback may return to the ancestor that is
        // actively pumping it. Only independent synchronous reference calls
        // enter the wait graph; ordinary business calls keep the strict rule.
        let _wait = if sync && requested_channel == Some(Channel::Sync) && call.parent.is_none() {
            Some(WaitGuard::enter(
                self.clone(),
                &call.consumer,
                &call.provider,
            )?)
        } else {
            None
        };
        self.references.authorize_payload(
            &call.payload,
            &call.consumer,
            &call.provider,
            &|owner| self.current_epoch(owner),
        )?;
        self.references.upgrade_aborted_signals(&mut call.payload);
        let mut result = self
            .invoke_remote(
                &request_id,
                &call,
                channel,
                call.deadline.expect("deadline installed"),
                incoming,
                sync,
            )
            .await?;
        self.references
            .authorize_payload(&result, &call.provider, &call.consumer, &|owner| {
                self.current_epoch(owner)
            })
            .map_err(|error| error.with_started(true))?;
        self.references.upgrade_aborted_signals(&mut result);
        Ok(result)
    }
}

type RouteFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send>>;

struct ResolvedBinding {
    provider: String,
    binding: Binding,
}

struct ActiveGuard {
    interop: Arc<InteropInner>,
    request_id: String,
}

impl ActiveGuard {
    fn set_provider(&self, provider: &str) {
        if let Some(active) = self
            .interop
            .active
            .lock()
            .expect("active calls poisoned")
            .get_mut(&self.request_id)
        {
            active.provider = provider.into();
        }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.interop
            .active
            .lock()
            .expect("active calls poisoned")
            .remove(&self.request_id);
    }
}

struct WaitGuard {
    interop: Arc<InteropInner>,
    consumer: String,
    provider: String,
}

impl WaitGuard {
    fn enter(interop: Arc<InteropInner>, consumer: &str, provider: &str) -> Result<Self> {
        let mut waits = interop.waits.lock().expect("wait graph poisoned");
        if consumer == provider || has_wait_path(&waits, provider, consumer) {
            return Err(InteropError::new(
                "would_deadlock",
                "synchronous request would close a wait cycle",
            ));
        }
        *waits
            .entry(consumer.into())
            .or_default()
            .entry(provider.into())
            .or_insert(0) += 1;
        drop(waits);
        Ok(Self {
            interop,
            consumer: consumer.into(),
            provider: provider.into(),
        })
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let mut waits = self.interop.waits.lock().expect("wait graph poisoned");
        if let Some(providers) = waits.get_mut(&self.consumer) {
            if let Some(count) = providers.get_mut(&self.provider) {
                *count -= 1;
                if *count == 0 {
                    providers.remove(&self.provider);
                }
            }
            if providers.is_empty() {
                waits.remove(&self.consumer);
            }
        }
    }
}

fn has_wait_path(waits: &HashMap<String, HashMap<String, usize>>, from: &str, to: &str) -> bool {
    let mut pending = vec![from];
    let mut visited = HashSet::new();
    while let Some(node) = pending.pop() {
        if node == to {
            return true;
        }
        if !visited.insert(node.to_string()) {
            continue;
        }
        if let Some(next) = waits.get(node) {
            pending.extend(next.keys().map(String::as_str));
        }
    }
    false
}

async fn accept_hello(
    listener: &UnixListener,
    channel: Channel,
    worker: &str,
    epoch: u64,
    token: &str,
    pid: u32,
    owner_uid: u32,
) -> Result<(
    BufReader<tokio::net::unix::OwnedReadHalf>,
    tokio::net::unix::OwnedWriteHalf,
)> {
    let (stream, _) = listener.accept().await?;
    let peer_uid = stream.peer_cred()?.uid();
    if peer_uid != owner_uid {
        return Err(InteropError::permission(
            "worker peer UID does not match host",
        ));
    }
    let (reader, writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let hello = read_frame(&mut reader)
        .await?
        .ok_or_else(|| InteropError::invalid("worker closed before hello"))?;
    let Frame::Hello(Hello {
        v,
        worker: hello_worker,
        epoch: hello_epoch,
        token: hello_token,
        pid: hello_pid,
        channel: hello_channel,
    }) = hello
    else {
        return Err(InteropError::invalid("first frame must be hello"));
    };
    if v != 1 || hello_worker != worker || hello_epoch != epoch || hello_channel != channel {
        return Err(InteropError::permission(
            "hello identity does not match worker",
        ));
    }
    if hello_token != token || hello_pid != pid {
        return Err(InteropError::permission(
            "hello token or pid does not match spawn",
        ));
    }
    Ok((reader, writer))
}

fn start_channel(
    interop: &Arc<InteropInner>,
    worker: &Arc<WorkerControl>,
    channel: Channel,
    stream: (
        BufReader<tokio::net::unix::OwnedReadHalf>,
        tokio::net::unix::OwnedWriteHalf,
    ),
) -> mpsc::Sender<Frame> {
    let (reader, writer) = stream;
    let (sender, receiver) = mpsc::channel(WRITER_CAPACITY);
    spawn_writer(interop, worker, writer, receiver);
    spawn_reader(interop, worker, channel, reader, sender.clone());
    sender
}

fn spawn_writer(
    interop: &Arc<InteropInner>,
    worker: &Arc<WorkerControl>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    mut receiver: mpsc::Receiver<Frame>,
) -> JoinHandle<()> {
    let interop = Arc::downgrade(interop);
    let worker = worker.clone();
    tokio::spawn(async move {
        while let Some(frame) = receiver.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                if let Some(interop) = interop.upgrade() {
                    interop.revoke_worker(&worker);
                }
                break;
            }
        }
    })
}

fn spawn_reader(
    interop: &Arc<InteropInner>,
    worker: &Arc<WorkerControl>,
    channel: Channel,
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    sender: mpsc::Sender<Frame>,
) -> JoinHandle<()> {
    let interop = Arc::downgrade(interop);
    let worker = worker.clone();
    tokio::spawn(async move {
        while !worker.ready.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        loop {
            match read_frame(&mut reader).await {
                Ok(Some(frame)) => {
                    if handle_frame(&interop, &worker, channel, &sender, frame)
                        .await
                        .is_err()
                    {
                        if let Some(interop) = interop.upgrade() {
                            interop.revoke_worker(&worker);
                        }
                        break;
                    }
                }
                Ok(None) => {
                    if let Some(interop) = interop.upgrade() {
                        interop.revoke_worker(&worker);
                    }
                    break;
                }
                Err(_) => {
                    if let Some(interop) = interop.upgrade() {
                        interop.revoke_worker(&worker);
                    }
                    break;
                }
            }
        }
    })
}

async fn handle_frame(
    interop: &Weak<InteropInner>,
    worker: &Arc<WorkerControl>,
    channel: Channel,
    sender: &mpsc::Sender<Frame>,
    frame: Frame,
) -> Result<()> {
    match frame {
        Frame::Request(request) => {
            validate_common(request.v, &request.worker, request.epoch, worker)?;
            if let Some(interop) = interop.upgrade() {
                let current = interop
                    .workers
                    .read()
                    .expect("workers poisoned")
                    .get(&worker.id)
                    .cloned();
                if current.is_none_or(|current| !Arc::ptr_eq(&current, worker))
                    || !worker.healthy.load(Ordering::Acquire)
                {
                    return Err(InteropError::new(
                        "binding_retired",
                        "request arrived on a retired worker epoch",
                    ));
                }
            }
            Uuid::parse_str(&request.request_id)
                .map_err(|_| InteropError::invalid("requestId must be a UUID"))?;
            if request.sync != (channel == Channel::Sync) {
                return Err(InteropError::invalid(
                    "request sync flag does not match its channel",
                ));
            }
            let incoming = Arc::new(IncomingRequest {
                target: Mutex::new(None),
            });
            {
                let mut active = worker.incoming.lock().expect("incoming poisoned");
                if active.contains_key(&request.request_id) {
                    let response = response(
                        &worker.id,
                        worker.epoch,
                        request.request_id,
                        Err(InteropError::invalid("duplicate request id")),
                    );
                    let _ = sender.try_send(response);
                    return Ok(());
                }
                active.insert(request.request_id.clone(), incoming.clone());
            }
            let Some(interop) = interop.upgrade() else {
                return Err(InteropError::unavailable("interop is shutting down"));
            };
            let worker = worker.clone();
            let sender = sender.clone();
            tokio::spawn(async move {
                let call = RoutedCall {
                    consumer: worker.id.clone(),
                    provider: String::new(),
                    contract: request.routed_contract(),
                    method: request.method.clone(),
                    payload: request.payload.clone(),
                    parent: request.parent_request_id.clone(),
                    deadline: request.deadline,
                };
                let result = interop.route(call, Some(channel), Some(incoming)).await;
                worker
                    .incoming
                    .lock()
                    .expect("incoming poisoned")
                    .remove(&request.request_id);
                let _ = sender.try_send(response(
                    &worker.id,
                    worker.epoch,
                    request.request_id,
                    result,
                ));
            });
            Ok(())
        }
        Frame::Response(response) => {
            validate_common(response.v, &response.worker, response.epoch, worker)?;
            let pending = worker
                .pending
                .lock()
                .expect("pending poisoned")
                .remove(&response.request_id);
            let Some(pending) = pending else {
                return Ok(());
            };
            let result = match response.status {
                ResponseStatus::Ok => Ok(response.payload.unwrap_or(Value::Null)),
                ResponseStatus::Error => Err(response
                    .error
                    .ok_or_else(|| InteropError::invalid("error response has no error"))?
                    .into_error()),
            };
            let _ = pending.send(result);
            Ok(())
        }
        Frame::Cancel(cancel) => {
            validate_common(cancel.v, &cancel.worker, cancel.epoch, worker)?;
            let incoming = worker
                .incoming
                .lock()
                .expect("incoming poisoned")
                .get(&cancel.request_id)
                .cloned();
            if let Some(incoming) = incoming
                && let Some(target) = incoming
                    .target
                    .lock()
                    .expect("cancel target poisoned")
                    .as_ref()
            {
                send_cancel(
                    &target.worker,
                    &target.request_id,
                    target.channel,
                    cancel.reason.unwrap_or(CancelReason::Cancelled),
                );
            }
            Ok(())
        }
        Frame::Bye(common) => {
            validate_common(common.v, &common.worker, common.epoch, worker)?;
            Err(InteropError::unavailable(
                "worker closed the protocol channel",
            ))
        }
        Frame::Hello(_) => Err(InteropError::invalid("duplicate hello")),
    }
}

fn validate_common(v: u32, id: &str, epoch: u64, worker: &WorkerControl) -> Result<()> {
    if v != 1 || id != worker.id || epoch != worker.epoch {
        Err(InteropError::permission(
            "frame identity does not match the connection epoch",
        ))
    } else {
        Ok(())
    }
}

async fn send_request(
    worker: &Arc<WorkerControl>,
    request: Request,
    channel: Channel,
    deadline: u64,
) -> Result<Value> {
    let request_id = request.request_id.clone();
    let frame = Frame::Request(request);
    validate_frame(&frame)?;
    let (sender, receiver) = oneshot::channel();
    let writer = channel_sender(worker, channel)?;
    worker
        .pending
        .lock()
        .expect("pending poisoned")
        .insert(request_id.clone(), sender);
    if worker.revoked.load(Ordering::Acquire) {
        worker
            .pending
            .lock()
            .expect("pending poisoned")
            .remove(&request_id);
        return Err(InteropError::new(
            "outcome_unknown",
            "provider was revoked while the request was being admitted",
        )
        .with_started(true));
    }
    if let Err(error) = writer.try_send(frame) {
        worker
            .pending
            .lock()
            .expect("pending poisoned")
            .remove(&request_id);
        return Err(match error {
            mpsc::error::TrySendError::Full(_) => {
                InteropError::new("queue_full", "worker protocol writer is full")
            }
            mpsc::error::TrySendError::Closed(_) => {
                InteropError::unavailable("worker protocol writer is closed")
            }
        });
    }
    match tokio::time::timeout(duration_until(deadline), receiver).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(InteropError::new(
            "outcome_unknown",
            "provider connection closed without an outcome",
        )
        .with_started(true)),
        Err(_) => {
            worker
                .pending
                .lock()
                .expect("pending poisoned")
                .remove(&request_id);
            send_cancel(worker, &request_id, channel, CancelReason::DeadlineExceeded);
            Err(InteropError::new(
                "deadline_exceeded",
                "provider did not respond before its deadline",
            )
            .with_started(true))
        }
    }
}

fn channel_sender(worker: &WorkerControl, channel: Channel) -> Result<mpsc::Sender<Frame>> {
    let channels = worker.channels.read().expect("channels poisoned");
    let sender = match channel {
        Channel::Control => &channels.control,
        Channel::Sync => &channels.sync,
    };
    sender
        .clone()
        .ok_or_else(|| InteropError::unavailable("worker channel is closed"))
}

fn send_cancel(
    worker: &Arc<WorkerControl>,
    request_id: &str,
    channel: Channel,
    reason: CancelReason,
) {
    if let Ok(sender) = channel_sender(worker, channel) {
        let _ = sender.try_send(Frame::Cancel(Cancel {
            v: 1,
            worker: worker.id.clone(),
            epoch: worker.epoch,
            request_id: request_id.into(),
            reason: Some(reason),
        }));
    }
}

fn cleanup_worker_directory(directory: &Path) {
    let _ = std::fs::remove_file(directory.join("control.sock"));
    let _ = std::fs::remove_file(directory.join("sync.sock"));
    let _ = std::fs::remove_dir(directory);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

fn duration_until(deadline: u64) -> Duration {
    Duration::from_millis(deadline.saturating_sub(now_ms()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Method;

    #[tokio::test]
    async fn synchronous_self_reentry_is_rejected_before_dispatch() {
        let root = tempfile::tempdir().expect("temporary root");
        let interop = Interop::new(root.path()).expect("interop");
        interop
            .bind_remote(
                "a",
                "a",
                Contract {
                    service: "sync.test".into(),
                    version: "1".into(),
                    methods: vec![Method {
                        name: "wait".into(),
                        sync: true,
                    }],
                },
            )
            .expect("binding");
        let error = interop
            .inner
            .route(
                RoutedCall {
                    consumer: "a".into(),
                    provider: "a".into(),
                    contract: Contract {
                        service: "sync.test".into(),
                        version: "1".into(),
                        methods: Vec::new(),
                    },
                    method: "wait".into(),
                    payload: Value::Null,
                    parent: None,
                    deadline: None,
                },
                Some(Channel::Sync),
                None,
            )
            .await
            .expect_err("self re-entry must fail");
        assert_eq!(error.code(), "would_deadlock");
        assert!(!error.started());
    }

    #[tokio::test]
    async fn active_calls_are_bounded_before_dispatch() {
        let root = tempfile::tempdir().expect("temporary root");
        let interop = Interop::new(root.path()).expect("interop");
        let _permits = interop
            .inner
            .call_slots
            .acquire_many(MAX_ACTIVE_CALLS as u32)
            .await
            .expect("all call permits");
        let error = interop
            .inner
            .route(
                RoutedCall {
                    consumer: "a".into(),
                    provider: "b".into(),
                    contract: Contract {
                        service: "queue.test".into(),
                        version: "1".into(),
                        methods: Vec::new(),
                    },
                    method: "call".into(),
                    payload: Value::Null,
                    parent: None,
                    deadline: None,
                },
                None,
                None,
            )
            .await
            .expect_err("the active-call bound must fail closed");
        assert_eq!(error.code(), "queue_full");
        assert!(!error.started());
    }

    #[tokio::test]
    async fn parent_identity_cannot_be_forged_by_an_unrelated_consumer() {
        let root = tempfile::tempdir().expect("temporary root");
        let interop = Interop::new(root.path()).expect("interop");
        let parent = Uuid::new_v4().to_string();
        interop
            .inner
            .active
            .lock()
            .expect("active calls poisoned")
            .insert(
                parent.clone(),
                ActiveRequest {
                    consumer: "B".into(),
                    provider: "A".into(),
                    deadline: now_ms() + 60_000,
                },
            );
        let error = interop
            .inner
            .route(
                RoutedCall {
                    consumer: "forged-consumer".into(),
                    provider: "B".into(),
                    contract: Contract {
                        service: "fixture.rpc".into(),
                        version: "1".into(),
                        methods: Vec::new(),
                    },
                    method: "echo".into(),
                    payload: Value::Null,
                    parent: Some(parent),
                    deadline: None,
                },
                None,
                None,
            )
            .await
            .expect_err("an unrelated consumer cannot claim the active parent");
        assert_eq!(error.code(), "permission_denied");
        assert!(!error.started());
    }
}
