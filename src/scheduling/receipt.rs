//! A single task has at most one notification waiter. No runtime dependency.
use crate::message::WakeBatch;
use crate::task::TaskPool;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Instant;

/// Resolves once the callback and its captures are gone, including cancellation
/// and failure. Read the service's result separately. Drop only stops waiting.
#[derive(Debug)]
pub struct TaskReceipt {
    signal: Arc<Signal>,
}

/// A separate cancellation authority. It neither waits for completion nor
/// keeps the job, plugin or kernel alive. It cannot target a later job.
#[derive(Clone, Debug)]
pub struct TaskCancelHandle(Weak<Signal>);

// A group cancellation cannot nominate an individual job. Only a
// tracked job has a slot hint, which can outlive reuse of that slot.
#[derive(Debug)]
enum Owner {
    Group(u64),
    Job {
        id: u64,
        pool: Weak<TaskPool>,
        cell: AtomicUsize,
    },
}

#[derive(Debug)]
pub(crate) struct Signal {
    owner: Owner,
    deadline: Option<Instant>,
    cancelled: AtomicBool,
    state: Mutex<(bool, Option<Waker>)>,
}

impl Signal {
    pub(super) fn for_group(id: u64) -> Arc<Self> {
        Arc::new(Self {
            owner: Owner::Group(id),
            deadline: None,
            cancelled: AtomicBool::new(false),
            state: Mutex::default(),
        })
    }

    pub(super) fn group(&self) -> Option<u64> {
        match self.owner {
            Owner::Group(id) => Some(id),
            Owner::Job { .. } => None,
        }
    }

    pub(crate) fn task_id(&self) -> Option<u64> {
        match self.owner {
            Owner::Job { id, .. } => Some(id),
            Owner::Group(_) => None,
        }
    }

    pub(super) fn cell(&self) -> &AtomicUsize {
        let Owner::Job { cell, .. } = &self.owner else {
            unreachable!("groups have no individual receipt")
        };
        cell
    }

    pub(super) fn stop_group(&self) {
        debug_assert!(self.group().is_some());
        self.cancelled.store(true, Ordering::Release);
    }

    fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::AcqRel)
            && let Owner::Job { pool, .. } = &self.owner
            && let Some(pool) = pool.upgrade()
        {
            pool.notify_cancellation(Some(self));
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn finish(&self) {
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("task receipt");
        state.0 = true;
        if let Some(waker) = state.1.take() {
            wakes.push(waker);
        }
    }
}

impl TaskReceipt {
    pub(crate) fn new(
        pool: &Arc<TaskPool>,
        deadline: Option<Instant>,
        id: u64,
    ) -> (Self, Arc<Signal>) {
        let signal = Arc::new(Signal {
            owner: Owner::Job {
                id,
                pool: Arc::downgrade(pool),
                cell: AtomicUsize::new(usize::MAX),
            },
            deadline,
            cancelled: AtomicBool::new(false),
            state: Mutex::default(),
        });
        (
            Self {
                signal: signal.clone(),
            },
            signal,
        )
    }

    pub(super) fn index_job(&self, index: usize) {
        self.signal.cell().store(index, Ordering::Relaxed);
    }

    pub fn cancel_handle(&self) -> TaskCancelHandle {
        TaskCancelHandle(Arc::downgrade(&self.signal))
    }

    /// Request cancellation. A running task keeps its slot until it exits.
    pub fn cancel(&self) {
        self.signal.cancel();
    }
}

impl TaskCancelHandle {
    /// Stop queued work promptly. Running code must cooperate.
    pub fn cancel(&self) {
        if let Some(signal) = self.0.upgrade() {
            signal.cancel();
        }
    }

    /// Effective deadline while the signal is live.
    pub fn deadline(&self) -> Option<Instant> {
        self.0.upgrade()?.deadline
    }
}

impl Future for TaskReceipt {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let next = cx.waker().clone();
        let mut state = self.signal.state.lock().expect("task receipt");
        if state.0 {
            return Poll::Ready(());
        }
        let old = state.1.replace(next);
        drop(state);
        drop(old);
        Poll::Pending
    }
}

impl Drop for TaskReceipt {
    fn drop(&mut self) {
        let old = self.signal.state.lock().expect("task receipt").1.take();
        drop(old);
    }
}
