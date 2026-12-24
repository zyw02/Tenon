//! Diagnostic adapter only. Called on the finite blocking turn workers in
//! this specific experiment. Not for an executor thread or reentrant IPC.
use aios_kernel::{CallContext, CallError, DependencyMember, Service, ServiceContinuation};
use std::{
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread,
    time::{Duration, Instant},
};

static SWITCH: OnceLock<(bool, bool)> = OnceLock::new();

pub fn select(mode: &str) {
    let flags = match mode {
        "mount-off" | "mount-on" | "front-on" | "front-pool-on" | "off" | "auto" | "both"
        | "notice" => (false, false),
        "mount-catalog" => (true, false),
        "mount-tool" => (false, true),
        "mount-both" => (true, true),
        _ => panic!("unrecognized diagnostic control"),
    };
    SWITCH.set(flags).unwrap();
}

// The baseline drops the error from spawn_task. Count it without logging on
// any request path or altering the Work completion recorded by the agent.
static LIMIT: AtomicUsize = AtomicUsize::new(0);
static OTHER: AtomicUsize = AtomicUsize::new(0);

pub(super) fn record(err: &CallError) {
    let key = if matches!(err, CallError::TaskLimit(64)) {
        &LIMIT
    } else {
        &OTHER
    };
    key.fetch_add(1, Ordering::Relaxed);
}

pub fn errors() -> [usize; 2] {
    [LIMIT.load(Ordering::Relaxed), OTHER.load(Ordering::Relaxed)]
}

struct Worker(thread::Thread);
impl Wake for Worker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

pub(super) fn call<S: Service, R: Send + 'static>(
    member: &DependencyMember<'_, S>,
    catalog: bool,
    parent: Option<&ServiceContinuation<'_>>,
    run: impl for<'c> FnOnce(&'c S::Api, CallContext<'c>) -> R,
) -> Result<R, CallError> {
    let &(list, execute) = SWITCH.get().expect("select mode before assembly");
    let wait = if catalog { list } else { execute };
    // Never queue a nested tool behind its own around-hook reservation.
    if !wait || parent.is_some() {
        return member.call_continued(parent, run);
    }
    // Keep non-Send inputs on this blocking thread. The existing service
    // channel owns admission, the wait queue, wakeup, accounting and release.
    let mut admission = std::pin::pin!(
        member.call_async(|api, ctx| { Box::pin(std::future::ready(run(api, ctx))) })
    );
    let waker = Waker::from(Arc::new(Worker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match admission.as_mut().poll(&mut cx) {
            Poll::Ready(answer) => return answer,
            Poll::Pending => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "diagnostic admission stalled");
                thread::park_timeout(remaining);
            }
        }
    }
}
