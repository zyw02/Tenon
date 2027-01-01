//! Runs the instance table and owner-bound futures. A queued service call
//! holds the selected implementation until completion or cancellation.
use crate::{
    Reply, Request, Result, gate,
    image::{Handle, Image},
};
#[cfg(feature = "services")]
use plugin_abi::services::Description;
use plugin_abi::{
    Context, Stop,
    bridge::{Factory, Hook, Job, Registrar},
};
use std::{
    future::{Future, poll_fn},
    panic::{self, AssertUnwindSafe},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context as TaskContext, Poll, Wake, Waker},
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Clone, Copy)]
enum Kind {
    Call,
    Future,
    Hook,
    Job,
    Instance,
}

#[derive(Default)]
pub(super) struct Counts {
    active: [AtomicUsize; 5],
    // Allocated only if an admitted caller ever finds the inbox full.
    #[cfg(feature = "shared-runtime")]
    room: std::sync::OnceLock<Arc<tokio::sync::Notify>>,
}
impl Counts {
    #[cfg(feature = "shared-runtime")]
    pub(super) fn room(&self) -> Arc<tokio::sync::Notify> {
        self.room.get_or_init(Arc::default).clone()
    }
    #[cfg(feature = "shared-runtime")]
    pub(super) fn close_inbox(&self) {
        if let Some(ready) = self.room.get() {
            ready.notify_waiters();
        }
    }
    pub fn snapshot(&self) -> [usize; 5] {
        self.active
            .each_ref()
            .map(|slot| slot.load(Ordering::Acquire))
    }
    pub fn empty(&self) -> bool {
        let [calls, futures, hooks, jobs, instances] = self.snapshot();
        gate::empty(calls, futures, hooks, jobs, instances)
    }
}

/// No public lease, Weak reference, Deref or way to extract a raw plugin object.
/// The only root remains in the controller once the execution thread exits.
#[derive(Default, Clone)]
pub(super) struct Root {
    pub counts: Arc<Counts>,
    pub leases: Arc<()>,
}

struct Hold {
    kind: Kind,
    root: Root,
}
impl Drop for Hold {
    fn drop(&mut self) {
        let before = self.root.counts.active[self.kind as usize].fetch_sub(1, Ordering::AcqRel);
        assert_ne!(before, 0);
    }
}
/// Rust drops fields in declaration order. Keep the lease through T's destructor.
struct Owned<T> {
    value: T,
    _hold: Hold,
}

impl Root {
    #[cfg(feature = "services")]
    pub(super) fn enter_image(&self, hook: bool) -> impl Send + Sync + 'static + use<> {
        (
            self.pin(Kind::Call, ()),
            self.pin(if hook { Kind::Hook } else { Kind::Future }, ()),
        )
    }
    fn pin<T>(&self, kind: Kind, value: T) -> Owned<T> {
        self.counts.active[kind as usize].fetch_add(1, Ordering::AcqRel);
        Owned {
            value,
            _hold: Hold {
                kind,
                root: self.clone(),
            },
        }
    }
}

pub(super) enum Op {
    Call(Request),
    After(Reply),
    Activate(crate::host::Activation),
    #[cfg(feature = "services")]
    Service(Box<crate::services::Delivery>),
    #[cfg(feature = "services")]
    Rollback,
}
pub(super) type Outcome = Result<Option<Reply>>;
pub(super) enum ReplyTo {
    Sync(mpsc::SyncSender<Outcome>),
    #[cfg(feature = "shared-runtime")]
    Async(tokio::sync::oneshot::Sender<Outcome>),
}
impl ReplyTo {
    fn send(self, value: Outcome) {
        match self {
            Self::Sync(tx) => {
                let _ = tx.send(value);
            }
            #[cfg(feature = "shared-runtime")]
            Self::Async(tx) => {
                let _ = tx.send(value);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Cancellation {
    flag: AtomicBool,
    #[cfg(feature = "shared-runtime")]
    waiter: std::sync::Mutex<Option<Waker>>,
}
#[cfg(feature = "services")]
impl plugin_abi::view::Cancel for Cancellation {
    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}
impl Cancellation {
    pub fn request(&self) {
        if !self.flag.swap(true, Ordering::AcqRel) {
            #[cfg(feature = "shared-runtime")]
            {
                let waiter = self.waiter.lock().unwrap().take();
                if let Some(w) = waiter {
                    w.wake();
                }
            }
        }
    }
    fn cancelled(&self, _cx: &TaskContext<'_>) -> bool {
        #[cfg(feature = "shared-runtime")]
        {
            let mut slot = self.waiter.lock().unwrap();
            if slot.as_ref().is_none_or(|w| !w.will_wake(_cx.waker())) {
                *slot = Some(_cx.waker().clone());
            }
        }
        self.flag.load(Ordering::Acquire)
    }
}
pub(super) struct Command {
    pub op: Op,
    pub cancelled: Arc<Cancellation>,
    pub reply: ReplyTo,
}

pub(super) enum Inbox {
    Dedicated(mpsc::Receiver<Command>),
    #[cfg(feature = "shared-runtime")]
    Shared(tokio::sync::mpsc::Receiver<Command>),
}
impl Inbox {
    // The host cannot submit calls before Ready. Dropping the candidate on
    // timeout or cancellation closes this same channel, even if apply never
    // wakes itself. Dedicated owners poll on their normal parking interval.
    #[cfg(feature = "services")]
    fn startup_stopped(&mut self, cx: &mut TaskContext<'_>) -> bool {
        match self {
            Self::Dedicated(rx) => !matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            Self::Shared(rx) => rx.poll_recv(cx).is_ready(),
        }
    }
    async fn recv(&mut self) -> Option<Command> {
        match self {
            Self::Dedicated(rx) => rx.recv().ok(),
            #[cfg(feature = "shared-runtime")]
            Self::Shared(rx) => rx.recv().await,
        }
    }
}

pub(super) struct End {
    pub handle: Option<Handle>,
    pub stopped: Result<()>,
}

#[derive(Clone)]
pub(super) struct Declared {
    pub hooks: bool,
    pub jobs: bool,
    #[cfg(feature = "services")]
    pub services: Option<Description>,
    #[cfg(feature = "services")]
    pub routes: Option<std::sync::Weak<plugin_abi::services::Routes>>,
}
pub(super) struct Status {
    pub(super) output: Signal,
    #[cfg(feature = "services")]
    pub(super) config_format: plugin_abi::services::ConfigFormat,
    #[cfg(feature = "services")]
    pub(super) replica: usize,
    #[cfg(feature = "services")]
    pub(super) expected: Option<Arc<Description>>,
    #[cfg(feature = "services")]
    pub(super) discovered: Arc<[plugin_abi::services::Shape]>,
    #[cfg(feature = "services")]
    pub(super) identity: plugin_abi::InstanceId,
}
pub(super) enum Signal {
    Sync(mpsc::SyncSender<Result<Declared>>),
    #[cfg(feature = "services")]
    Async(
        Option<tokio::sync::oneshot::Sender<Result<Declared>>>,
        Option<Box<plugin_abi::services::ReturnPath>>,
    ),
}
impl Status {
    fn send(&mut self, result: Result<Declared>) -> std::result::Result<(), ()> {
        match &mut self.output {
            Signal::Sync(tx) => tx.send(result).map_err(|_| ()),
            #[cfg(feature = "services")]
            Signal::Async(tx, _) => tx.take().ok_or(())?.send(result).map_err(|_| ()),
        }
    }
}

struct Park(thread::Thread);
impl Wake for Park {
    fn wake(self: Arc<Self>) {
        self.0.unpark()
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark()
    }
}

struct Registrations {
    #[cfg(feature = "services")]
    expected: Option<Arc<Description>>,
    #[cfg(feature = "services")]
    cleanup: plugin_abi::scope::CleanupStatus,
    shared: bool,
    root: Root,
    hooks: Vec<Owned<Hook>>,
    staged: Vec<Owned<Job>>,
    stop: Arc<AtomicBool>,
    running: Vec<JoinHandle<Result<()>>>,
}
impl Registrar for Registrations {
    #[cfg(feature = "services")]
    fn check_description(&self, description: &Description) -> Result<()> {
        let expected = self
            .expected
            .as_deref()
            .ok_or("cannot bind a service image as a text tool")?;
        if description != expected {
            return Err(format!(
                "loaded image does not match registered plugin {}",
                expected.name
            ));
        }
        Ok(())
    }
    #[cfg(feature = "services")]
    fn cleanup_status(&self) -> plugin_abi::scope::CleanupStatus {
        self.cleanup.clone()
    }
    fn timer(&self) -> Option<plugin_abi::bridge::Sleep> {
        #[cfg(feature = "shared-runtime")]
        if self.shared {
            return Some(|delay| Box::pin(tokio::time::sleep(delay)));
        }
        None
    }
    fn after(&mut self, hook: Hook) {
        self.hooks.push(self.root.pin(Kind::Hook, hook));
    }
    fn spawn(&mut self, job: Job) {
        self.staged.push(self.root.pin(Kind::Job, job));
    }
}
impl Registrations {
    #[cfg(feature = "services")]
    async fn rollback(&self) {
        while let Some(undo) = self.cleanup.next_rollback() {
            let mut pending = self.root.pin(Kind::Future, undo);
            if let Err(e) = pending.value.as_mut().await {
                let _ = self.cleanup.set(e);
            }
        }
    }
    fn checked(&self, result: Result<()>) -> Result<()> {
        #[cfg(feature = "services")]
        if let Some(reason) = self.cleanup.get() {
            return Err(format!("plugin cleanup failed: {reason}"));
        }
        result
    }
    fn activate(&mut self, activation: crate::host::Activation) -> Result<()> {
        for task in self.staged.drain(..) {
            // Once issued, a job may have effects. A late activation may
            // neither start a queued job nor authorize the next one.
            activation.check()?;
            let stop = Stop::new(self.stop.clone());
            let thread = thread::Builder::new()
                .name("rust-plugin-job".into())
                .spawn(move || {
                    // Keep the ticket in this closure until the job returns.
                    let Owned { value, _hold } = task;
                    let result = value(stop);
                    drop(_hold);
                    result
                })
                .map_err(|e| e.to_string())?;
            self.running.push(thread);
        }
        Ok(())
    }
    fn drain(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        let mut result = Ok(());
        for task in self.running.drain(..) {
            match task.join() {
                Ok(Ok(())) => (),
                Ok(Err(e)) => result = Err(e),
                Err(_) => result = Err("plugin task panicked".into()),
            }
        }
        self.staged.clear();
        while let Some(callback) = self.hooks.pop() {
            drop(callback);
        }
        self.checked(result)
    }
}
impl Drop for Registrations {
    fn drop(&mut self) {
        // Unwinding never authorizes close, even after best-effort cleanup.
        let _ = self.drain();
    }
}

// Also release pending senders when the actor panics or its future is
// dropped. Its receiver must be gone before the final notification.
#[cfg(feature = "shared-runtime")]
struct InboxClosed<'a>(&'a Counts);
#[cfg(feature = "shared-runtime")]
impl Drop for InboxClosed<'_> {
    fn drop(&mut self) {
        self.0.close_inbox();
    }
}

async fn run(
    factory: Factory,
    root: Root,
    config: String,
    rx: Inbox,
    ready: &mut Status,
) -> Result<()> {
    #[cfg(feature = "shared-runtime")]
    let _closed = InboxClosed(&root.counts);
    let mut rx = rx;
    let mut ctx = Registrations {
        #[cfg(feature = "services")]
        expected: ready.expected.take(),
        #[cfg(feature = "services")]
        cleanup: plugin_abi::effects::Cleanup::new(
            crate::services::prepare_group,
            ready.identity.clone(),
            ready.replica,
            ready.discovered.clone(),
            ready.config_format,
            match &mut ready.output {
                Signal::Async(_, startup) => startup.take(),
                Signal::Sync(_) => None,
            },
        ),
        shared: !matches!(rx, Inbox::Dedicated(_)),
        root: root.clone(),
        hooks: Vec::new(),
        staged: Vec::new(),
        stop: Arc::default(),
        running: Vec::new(),
    };
    let plugin = factory(&mut Context::new(&mut ctx), config);
    let mut plugin = match plugin {
        Ok(plugin) => root.pin(Kind::Instance, plugin),
        Err(e) => {
            #[cfg(feature = "services")]
            ctx.rollback().await;
            let _ = ready.send(Err(e));
            return ctx.drain();
        }
    };
    #[cfg(feature = "services")]
    if let Some(future) = plugin.value.initialize() {
        let mut future = root.pin(Kind::Future, future);
        let result = poll_fn(|cx| {
            if rx.startup_stopped(cx) {
                return Poll::Ready(Err("plugin initialization cancelled".into()));
            }
            future.value.as_mut().poll(cx)
        })
        .await;
        drop(future);
        if let Err(error) = result {
            ctx.rollback().await;
            let _ = ready.send(Err(error));
            return ctx.checked(Ok(()));
        }
    }
    if ctx.shared && !ctx.staged.is_empty() {
        let _ = ready.send(Err("shared owner cannot start private jobs".into()));
        ctx.drain()?;
        return plugin.value.stop();
    }
    let _ = ready.send(Ok(Declared {
        hooks: !ctx.hooks.is_empty(),
        jobs: !ctx.staged.is_empty(),
        #[cfg(feature = "services")]
        services: plugin.value.services().map(|t| t.description().clone()),
        #[cfg(feature = "services")]
        routes: plugin.value.services().map(|t| t.routes()),
    }));
    while let Some(cmd) = rx.recv().await {
        #[cfg(feature = "shared-runtime")]
        if let Some(ready) = root.counts.room.get() {
            ready.notify_one();
        }
        let _call = root.pin(Kind::Call, ());
        let result = match cmd.op {
            #[cfg(feature = "services")]
            Op::Rollback => Ok(None),
            #[cfg(feature = "services")]
            Op::Service(delivery) => {
                if cmd.cancelled.flag.load(Ordering::Acquire) {
                    Err("call cancelled".into())
                } else if let Some(table) = plugin.value.services() {
                    let crate::services::Delivery {
                        binding_hold,
                        execution,
                        service,
                        implementation,
                        method,
                        payload,
                        mut path,
                        reply,
                    } = *delivery;
                    let deadline = path.info.deadline;
                    path.cancellation = Some(cmd.cancelled.clone());
                    let mut fut = root.pin(
                        Kind::Future,
                        Box::pin(table.invoke(
                            service,
                            implementation.as_deref(),
                            &method,
                            payload,
                            path,
                        )),
                    );
                    let answer = poll_fn(|cx| {
                        if cmd.cancelled.cancelled(cx) {
                            return Poll::Ready(Err("call cancelled".into()));
                        }
                        // The caller may not have been scheduled to cancel
                        // yet. Do not re-enter the image after its deadline.
                        if deadline.is_some_and(|at| std::time::Instant::now() >= at) {
                            return Poll::Ready(Err(
                                kernel::ScheduleError::DeadlineExceeded.to_string()
                            ));
                        }
                        fut.value.as_mut().poll(cx)
                    })
                    .await;
                    drop(fut);
                    // Cancellation of the waiting host future does not
                    // imply that an in-progress image poll has returned.
                    drop(binding_hold);
                    drop(execution);
                    let _ = reply.send(answer);
                    Ok(None)
                } else {
                    Err("expected a service plugin".into())
                }
            }
            Op::Activate(timer) => ctx.activate(timer).map(|()| None),
            Op::After(mut reply) => ctx
                .hooks
                .iter_mut()
                .try_for_each(|hook| (hook.value)(&mut reply))
                .map(|()| Some(reply)),
            Op::Call(request) => {
                if cmd.cancelled.flag.load(Ordering::Acquire) {
                    Err("call cancelled".into())
                } else {
                    let mut fut = root.pin(Kind::Future, plugin.value.call(request));
                    poll_fn(|cx| {
                        if cmd.cancelled.cancelled(cx) {
                            return Poll::Ready(Err("call cancelled".into()));
                        }
                        fut.value.as_mut().poll(cx).map(|v| v.map(Some))
                    })
                    .await
                }
            }
        };
        // This send cannot carry a future, vtable, borrowed data or panic payload.
        #[cfg(feature = "services")]
        ctx.rollback().await;
        cmd.reply.send(result);
    }
    let jobs = ctx.drain();
    let stopped = plugin.value.stop();
    drop(plugin);
    #[cfg(feature = "services")]
    ctx.rollback().await;
    ctx.checked(jobs.and(stopped))
}

/// # Safety
/// The host accepted a digest for audited code obeying the SDK contract.
pub(super) unsafe fn execute(
    image: Arc<Image>,
    root: Root,
    config: String,
    rx: mpsc::Receiver<Command>,
    mut ready: Status,
) -> End {
    // SAFETY: private sealed image stays alive through the supervised join.
    let handle = match unsafe { Handle::open(&image) } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e));
            return End {
                handle: None,
                stopped: Ok(()),
            };
        }
    };
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| match handle.factory(&image) {
        Ok(factory) => {
            let waker = Waker::from(Arc::new(Park(thread::current())));
            let mut cx = TaskContext::from_waker(&waker);
            let mut run =
                std::pin::pin!(run(factory, root, config, Inbox::Dedicated(rx), &mut ready));
            loop {
                match run.as_mut().poll(&mut cx) {
                    Poll::Ready(result) => break result,
                    Poll::Pending => thread::park_timeout(Duration::from_millis(5)),
                }
            }
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            Ok(())
        }
    }));
    // Drop the original panic payload here, while its destructor is still mapped.
    let stopped = outcome.unwrap_or_else(|_| Err("plugin panicked".into()));
    End {
        handle: Some(handle),
        stopped,
    }
}

/// # Safety
/// The host admits only approved, cooperative images with no plugin TLS.
/// Each actor owns all plugin values on one local thread for its entire life.
#[cfg(feature = "shared-runtime")]
pub(super) async unsafe fn execute_shared(
    image: Arc<Image>,
    root: Root,
    config: String,
    inbox: tokio::sync::mpsc::Receiver<Command>,
    mut ready: Status,
) -> End {
    // SAFETY: the controller pins the sealed image until the task has joined.
    let handle = match unsafe { Handle::open(&image) } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e));
            return End {
                handle: None,
                stopped: Ok(()),
            };
        }
    };
    let stopped = match handle.factory(&image) {
        Ok(factory) => run(factory, root, config, Inbox::Shared(inbox), &mut ready).await,
        Err(e) => {
            let _ = ready.send(Err(e));
            Ok(())
        }
    };
    End {
        handle: Some(handle),
        stopped,
    }
}
