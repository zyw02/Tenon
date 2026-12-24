//! Disjoint credits for independent calls to one multiplexed handler.
//! No worker affinity is required. A future can be dropped on any executor.
//! Lock order is provider -> stripes in index order. A single-stripe path
//! never holds its lock when retrying through the provider.
use super::{Load, Mutex, Replication, ServiceSchedule, State};
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const PARTS: usize = 4;
static NEXT: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    // A starting hint, never an entitlement or part of a routing key.
    static FIRST: usize = NEXT.fetch_add(1, Ordering::Relaxed) % PARTS;
}

#[repr(align(64))]
struct Stripe(Mutex<Window>);

struct Window {
    limit: usize,
    used: usize,
    admitted: u64,
    peak: usize,
}

pub(super) struct Shards {
    central: AtomicBool,
    // Statistics only. Admission itself depends on a local credit.
    running: AtomicUsize,
    parts: [Stripe; PARTS],
}

impl Shards {
    pub(super) fn supported(policy: &ServiceSchedule) -> bool {
        policy.replication == Replication::Singleton && policy.initial_concurrency().get() >= PARTS
    }

    pub(super) fn new(policy: &ServiceSchedule) -> Box<Self> {
        debug_assert!(Self::supported(policy));
        let budget = policy.initial_concurrency().get();
        let (a, b, c, d) = crate::rules::credit_windows(budget);
        Box::new(Self {
            central: AtomicBool::new(false),
            running: AtomicUsize::new(0),
            parts: [a, b, c, d].map(|limit| {
                Stripe(Mutex::new(Window {
                    limit,
                    used: 0,
                    admitted: 0,
                    peak: 0,
                }))
            }),
        })
    }

    #[inline]
    pub(super) fn take(&self) -> Option<u8> {
        if self.central.load(Ordering::Acquire) {
            return None;
        }
        let first = FIRST.with(|i| *i);
        for offset in 0..PARTS {
            let index = (first + offset) % PARTS;
            let mut local = self.parts[index].0.lock().expect("service stripe");
            // Closing the windows takes every stripe. This check, unlike the
            // first hint, is serialized with its transfer to the central queue.
            if self.central.load(Ordering::Relaxed) {
                return None;
            }
            if local.used < local.limit {
                local.used += 1;
                local.admitted = local.admitted.saturating_add(1);
                let active = self.running.fetch_add(1, Ordering::Relaxed) + 1;
                local.peak = local.peak.max(active);
                return Some(index as u8);
            }
        }
        None
    }

    #[inline]
    pub(super) fn give_back(&self, index: u8) -> bool {
        let mut local = self.parts[index as usize].0.lock().expect("service stripe");
        if self.central.load(Ordering::Relaxed) {
            return false;
        }
        local.used -= 1;
        self.running.fetch_sub(1, Ordering::Relaxed);
        true
    }

    fn lock_all(&self) -> [MutexGuard<'_, Window>; PARTS] {
        self.parts
            .each_ref()
            .map(|s| s.0.lock().expect("service stripe"))
    }

    fn add_to(load: &mut Load, parts: &[MutexGuard<'_, Window>; PARTS]) {
        for w in parts {
            load.running += w.used;
            load.admitted = load.admitted.saturating_add(w.admitted);
            load.peak_running = load.peak_running.max(w.peak);
        }
    }

    // Called with the provider locked, like all transitions from now on.
    pub(super) fn snapshot(&self, load: &mut Load) {
        if !self.central.load(Ordering::Relaxed) {
            Self::add_to(load, &self.lock_all());
        }
    }

    /// Move all live reservations to the canonical counter before even
    /// attempting to enqueue. A return either happened before this snapshot
    /// or must pass through the fair handoff. No mixed ownership.
    pub(super) fn collect(&self, state: &mut State) {
        if self.central.load(Ordering::Relaxed) {
            return;
        }
        let mut windows = self.lock_all();
        debug_assert_eq!((state.load.running, state.load.pending()), (0, 0));
        Self::add_to(&mut state.load, &windows);
        state.slots[0] = state.load.running;
        self.central.store(true, Ordering::Release);
        let previous = self.running.swap(0, Ordering::Relaxed);
        debug_assert_eq!(previous, state.load.running);
        for window in &mut windows {
            window.used = 0;
            window.admitted = 0;
            window.peak = 0;
        }
    }

    pub(super) fn reopen(&self) {
        self.central.store(false, Ordering::Release);
    }
}
