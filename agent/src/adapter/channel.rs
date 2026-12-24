//! Admission for a shared request/reply transport. No plug-in or session data
//! enters the scheduler. Sync and async requests share the same capacity,
//! byte budget, dispatch order and release lane.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use aios_kernel::transport::DispatchQueue;
use serde::Deserialize;

use crate::Result;

const MAX_DEPTH: usize = 16;

#[cfg(test)]
#[path = "channel_tests.rs"]
mod tests;

/// Operator-approved capacity of a worker connection. The adapter must also
/// negotiate multiplexing before two independent calls can use one connection.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerChannel {
    pub max_in_flight: NonZeroUsize,
    pub queue_capacity: usize,
    pub queue_bytes: usize,
    /// Mounted plugins which can safely accept overlapping calls. Others are serial.
    #[serde(default)]
    pub plugin_limits: BTreeMap<String, NonZeroUsize>,
}

impl Default for WorkerChannel {
    fn default() -> Self {
        Self {
            max_in_flight: NonZeroUsize::MIN,
            queue_capacity: 1024,
            queue_bytes: 8 * 1024 * 1024,
            plugin_limits: BTreeMap::new(),
        }
    }
}

impl WorkerChannel {
    /// Apply only explicit per-mount concurrency declarations. Never derive
    /// a plugin's safety limit from a shared connection's width.
    #[cfg(feature = "scheduling")]
    pub fn declare_mounts(&self, builder: &mut aios_kernel::KernelBuilder) -> Result<()> {
        self.validate()?;
        for (id, width) in &self.plugin_limits {
            builder.declare_service_schedule(id, self.schedule(*width)?)?;
        }
        Ok(())
    }

    #[cfg(feature = "scheduling")]
    pub(super) fn schedule(&self, width: NonZeroUsize) -> Result<aios_kernel::ServiceSchedule> {
        use aios_kernel::{Concurrency, QueueLimits, Replication, ServiceSchedule};
        Ok(ServiceSchedule::new(
            Concurrency::Limited(width),
            Replication::Singleton,
            NonZeroUsize::MIN,
            width,
            QueueLimits::new(self.queue_capacity, self.queue_bytes)?,
        )?)
    }

    pub(super) fn validate(&self) -> Result<()> {
        if (self.queue_capacity == 0) != (self.queue_bytes == 0)
            || self.max_in_flight.get() > 4096
            || self
                .plugin_limits
                .iter()
                .any(|(name, n)| name.is_empty() || *n > self.max_in_flight)
        {
            return Err("invalid worker channel configuration".into());
        }
        Ok(())
    }
}

type Target = Option<&'static str>;

#[cfg(feature = "async-ipc")]
mod cooperative;
#[cfg(feature = "async-ipc")]
pub(super) use cooperative::{AsyncPermit, Parent};

#[derive(Clone)]
enum Wake {
    Thread(Arc<Condvar>),
    #[cfg(feature = "async-ipc")]
    Task(Arc<tokio::sync::Notify>),
}

impl Wake {
    fn notify_one(&self) {
        match self {
            Self::Thread(s) => s.notify_one(),
            #[cfg(feature = "async-ipc")]
            Self::Task(s) => s.notify_one(),
        }
    }
}

// Two readiness classes in one queue. A callback needs its destination
// but already owns a root. A new request needs both resources.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Lane {
    Root(Target),
    #[cfg(feature = "async-ipc")]
    Callback(Target),
}

struct Waiting {
    id: u64,
    wake: Wake,
}

struct State {
    closed: bool,
    next: u64,
    // A continuation is allowed to re-enter a worker while its parent waits
    // for a host callback. Independent callers never share that privilege.
    callers: HashMap<ThreadId, Vec<(u64, Target)>>,
    roots: usize,
    running: BTreeMap<Target, usize>,
    queue: DispatchQueue<Lane, Waiting>,
    #[cfg(feature = "async-ipc")]
    waiting_roots: BTreeMap<Target, usize>,
    // Index pending child calls by destination, then by request. A late
    // arrival cannot overtake a signalled waiter for the same destination.
    #[cfg(feature = "async-ipc")]
    suspended: BTreeMap<(Target, u64), Vec<Target>>,
    roots_masked: bool,
    // Only the host can enqueue releases, one per retiring mounted instance.
    // They never consume data queue space and still need a connection slot.
    releases: VecDeque<Waiting>,
}

impl State {
    fn issue_id(&mut self) -> Result<u64> {
        if self.closed {
            return Err("plugin worker is unavailable".into());
        }
        self.next = self
            .next
            .checked_add(1)
            .filter(|id| *id < (1 << 53))
            .ok_or("plugin call IDs exhausted")?;
        Ok(self.next)
    }
}

pub(super) struct Admission {
    pub(super) limits: WorkerChannel,
    state: Mutex<State>,
}

pub(super) struct Permit<'a> {
    gate: &'a Admission,
    owner: ThreadId,
    pub(super) id: u64,
    pub(super) parent: Option<u64>,
}

impl Admission {
    pub(super) fn new(limits: WorkerChannel) -> Self {
        Self {
            state: Mutex::new(State {
                closed: false,
                next: 0,
                callers: HashMap::new(),
                roots: 0,
                running: BTreeMap::new(),
                #[cfg(feature = "async-ipc")]
                waiting_roots: BTreeMap::new(),
                #[cfg(feature = "async-ipc")]
                suspended: BTreeMap::new(),
                roots_masked: false,
                queue: DispatchQueue::balanced(
                    limits.max_in_flight,
                    limits.queue_capacity,
                    limits.queue_bytes,
                ),
                releases: VecDeque::new(),
            }),
            limits,
        }
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock().expect("worker admission");
        state.closed = true;
        let wakes: Vec<_> = state
            .releases
            .iter()
            .chain(state.queue.iter())
            .map(|w| w.wake.clone())
            .collect();
        drop(state);
        for wake in wakes {
            wake.notify_one();
        }
    }

    fn width(&self, target: Target) -> NonZeroUsize {
        match target {
            None => self.limits.max_in_flight,
            Some(key) => self
                .limits
                .plugin_limits
                .get(key)
                .copied()
                .unwrap_or(NonZeroUsize::MIN),
        }
    }

    fn available(&self, state: &State, target: Target) -> bool {
        target.is_none()
            || state.running.get(&target).copied().unwrap_or(0) < self.width(target).get()
    }

    fn refresh(&self, state: &mut State, target: Target) {
        if state.queue.waiting() != 0 {
            let ready = self.available(state, target);
            state
                .queue
                .set_ready(&Lane::Root(target), ready && !state.roots_masked);
            #[cfg(feature = "async-ipc")]
            state.queue.set_ready(&Lane::Callback(target), ready);
        }
        #[cfg(feature = "async-ipc")]
        self.refresh_roots(state);
    }

    #[cfg(feature = "async-ipc")]
    fn refresh_roots(&self, state: &mut State) {
        // Only touch the active root destinations when a waiting callback
        // must make progress on a full connection. Never scan queued frames.
        let mask = !state.suspended.is_empty() && state.roots >= self.limits.max_in_flight.get();
        if mask != state.roots_masked {
            state.roots_masked = mask;
            for &key in state.waiting_roots.keys() {
                let ready = !mask && self.available(state, key);
                state.queue.set_ready(&Lane::Root(key), ready);
            }
        }
    }

    fn queued_root(
        &self,
        state: &mut State,
        target: Target,
        bytes: usize,
        waiter: Waiting,
    ) -> Result<aios_kernel::transport::QueueTicket> {
        let ready = !state.roots_masked && self.available(state, target);
        let ticket = state
            .queue
            .try_push(Lane::Root(target), self.width(target), ready, bytes, waiter)
            .map_err(|_| "queue_full")?;
        #[cfg(feature = "async-ipc")]
        {
            *state.waiting_roots.entry(target).or_default() += 1;
        }
        Ok(ticket)
    }

    #[cfg(feature = "async-ipc")]
    fn unqueue_root(&self, state: &mut State, target: Target) {
        let count = state
            .waiting_roots
            .get_mut(&target)
            .expect("waiting destination");
        *count -= 1;
        if *count == 0 {
            state.waiting_roots.remove(&target);
        }
    }

    fn eligible<'a>(&self, state: &'a State) -> Option<&'a Waiting> {
        if state.roots >= self.limits.max_in_flight.get() {
            if !state.roots_masked {
                return None;
            }
        } else if let Some(first) = state.releases.front() {
            return Some(first);
        }
        state.queue.next_ready()
    }

    // A host is allowed to poll immediately when its waker fires.
    // Finish all accounting and release the lock first.
    fn wake_one(&self, state: std::sync::MutexGuard<'_, State>) {
        let next = self.eligible(&state).map(|next| next.wake.clone());
        drop(state);
        if let Some(wake) = next {
            wake.notify_one();
        }
    }

    fn would_wait(&self, state: &State, target: Target) -> bool {
        state.roots >= self.limits.max_in_flight.get()
            || !self.available(state, target)
            || self.eligible(state).is_some()
    }

    fn occupy(&self, state: &mut State, target: Target, root: bool) {
        state.roots += usize::from(root);
        *state.running.entry(target).or_default() += 1;
        self.refresh(state, target);
    }

    fn leave(&self, state: &mut State, target: Target, root: bool) {
        state.roots -= usize::from(root);
        let running = state.running.get_mut(&target).expect("active target");
        *running -= 1;
        if *running == 0 {
            state.running.remove(&target);
        }
        self.refresh(state, target);
    }

    pub(super) fn enter(
        &self,
        target: Target,
        bytes: usize,
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Permit<'_>> {
        self.reserve(target, bytes, deadline, cancelled, false)
    }

    pub(super) fn release_instance(&self, deadline: Instant) -> Result<Permit<'_>> {
        self.reserve(None, 0, deadline, &|| false, true)
    }

    fn reserve(
        &self,
        target: Target,
        bytes: usize,
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
        releasing: bool,
    ) -> Result<Permit<'_>> {
        let owner = thread::current().id();
        let mut state = self.state.lock().expect("worker admission");
        let id = state.issue_id()?;
        let parent = state
            .callers
            .get(&owner)
            .and_then(|stack| stack.last())
            .map(|(id, _)| *id);
        if parent.is_some() {
            if releasing {
                return Err("would_deadlock".into());
            }
            if state.callers[&owner].len() >= MAX_DEPTH {
                return Err("plugin callback depth exceeded".into());
            }
            // Preserve legacy single-stream callback nesting. A multiplexed
            // caller must never wait for a slot it may itself be holding.
            if target.is_some()
                && self.limits.max_in_flight.get() > 1
                && !self.available(&state, target)
            {
                return Err("would_deadlock".into());
            }
        } else if self.would_wait(&state, target) {
            if !releasing && self.limits.queue_capacity == 0 {
                return Err("busy".into());
            }
            let wake = Arc::new(Condvar::new());
            let ticket = Waiting {
                id,
                wake: Wake::Thread(wake.clone()),
            };
            let queued = if releasing {
                state.releases.push_back(ticket);
                None
            } else {
                let queued = self.queued_root(&mut state, target, bytes, ticket)?;
                // New pressure can change which existing waiter should run.
                self.wake_one(state);
                state = self.state.lock().expect("worker admission");
                Some(queued)
            };
            let mut panic = None;
            let outcome = loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if state.closed {
                    break Err("plugin worker is unavailable");
                }
                if left.is_zero() {
                    break Err("timed out waiting for plugin worker admission");
                }
                if self.eligible(&state).is_some_and(|next| next.id == id) {
                    break Ok(());
                }
                (state, _) = wake
                    .wait_timeout(state, left.min(Duration::from_millis(25)))
                    .expect("worker admission");
                drop(state);
                // User cancellation code must not run under the scheduling
                // lock. Even a panic must withdraw the ticket and byte charge.
                let stop = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cancelled));
                state = self.state.lock().expect("worker admission");
                match stop {
                    Ok(false) => {}
                    Ok(true) => break Err("plugin request cancelled"),
                    Err(payload) => {
                        panic = Some(payload);
                        break Err("cancellation check panicked");
                    }
                }
            };
            if let Err(error) = outcome {
                if let Some(queued) = queued {
                    state
                        .queue
                        .withdraw(&Lane::Root(target), queued)
                        .expect("queued ticket");
                    #[cfg(feature = "async-ipc")]
                    self.unqueue_root(&mut state, target);
                } else {
                    state.releases.retain(|w| w.id != id);
                }
                self.wake_one(state);
                if let Some(payload) = panic {
                    std::panic::resume_unwind(payload);
                }
                return Err(error.into());
            }
            let granted = if releasing {
                state.releases.pop_front()
            } else {
                #[cfg(feature = "async-ipc")]
                self.unqueue_root(&mut state, target);
                state.queue.take_ready()
            }
            .expect("eligible head");
            debug_assert_eq!(granted.id, id);
        }
        state.callers.entry(owner).or_default().push((id, target));
        self.occupy(&mut state, target, parent.is_none());
        self.wake_one(state);
        Ok(Permit {
            gate: self,
            owner,
            id,
            parent,
        })
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().expect("worker admission");
        let stack = state.callers.get_mut(&self.owner).expect("active caller");
        let (id, target) = stack.pop().expect("active frame");
        debug_assert_eq!(id, self.id);
        if stack.is_empty() {
            state.callers.remove(&self.owner);
        }
        self.gate.leave(&mut state, target, self.parent.is_none());
        self.gate.wake_one(state);
    }
}
