//! Fast paths for providers that need no route lookup. Before queueing,
//! delegation or joint placement, transfer ALL outstanding reservations
//! to State. The provider remains there until the last reservation exits.
//! Only ServicePool::local_permit and Permit::drop run outside its lock.
use super::{Load, Replication, ServiceSchedule, State, shards::Shards};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) enum Ready {
    Central,
    // Empty until the first reservation or transfer. Reads of load() never
    // allocate. Collection must initialize the same cell as a racing caller.
    Striped(OnceLock<Box<Shards>>),
    Serial(Bitmap),
}

impl Ready {
    pub(super) fn new(policy: ServiceSchedule) -> Self {
        if policy.automatic() {
            return Self::Central;
        }
        let n = policy.replicas;
        if policy.replication == Replication::Stateless
            && !policy.elastic()
            && policy.per_replica == 1
            && (2..=32).contains(&n)
            && policy.max_in_flight >= n
        {
            return Self::Serial(Bitmap {
                value: AtomicU64::new(0),
                width: n as u32,
            });
        }
        if Shards::supported(&policy) {
            Self::Striped(OnceLock::new())
        } else {
            Self::Central
        }
    }

    #[inline]
    pub(super) fn take(&self, policy: &ServiceSchedule) -> Option<(u8, usize)> {
        match self {
            Self::Central => None,
            Self::Striped(w) => w.get_or_init(|| Shards::new(policy)).take().map(|i| (i, 0)),
            Self::Serial(s) => s.take().map(|i| (i, i as usize)),
        }
    }

    #[inline]
    pub(super) fn give_back(&self, index: u8) -> bool {
        match self {
            Self::Central => unreachable!("no local permits"),
            Self::Striped(w) => w.get().expect("issued striped permit").give_back(index),
            Self::Serial(s) => s.give_back(index),
        }
    }

    pub(super) fn snapshot(&self, load: &mut Load) {
        match self {
            Self::Central => (),
            Self::Striped(w) => {
                if let Some(windows) = w.get() {
                    windows.snapshot(load);
                }
            }
            Self::Serial(s) => s.add_to(load, s.value.load(Ordering::Acquire)),
        }
    }

    pub(super) fn collect(&self, policy: &ServiceSchedule, state: &mut State) {
        match self {
            Self::Central => (),
            Self::Striped(w) => w.get_or_init(|| Shards::new(policy)).collect(state),
            Self::Serial(s) => s.collect(state),
        }
    }

    pub(super) fn reopen(&self, state: &State) {
        #[cfg(feature = "joint-scheduling")]
        if state.joint.is_some() {
            return;
        }
        if !crate::rules::can_delegate(state.delegated(), state.load.running, state.load.pending())
        {
            return;
        }
        match self {
            Self::Central => (),
            Self::Striped(w) => w.get().expect("previously collected stripes").reopen(),
            Self::Serial(s) => {
                let next = state.levels.as_ref().unwrap().least(&state.slots).unwrap();
                s.value.store((next as u64) << CURSOR, Ordering::Release);
            }
        }
    }
}

// Fixed serial replicas. From high to low: closed (1), rotating cursor (5),
// peak (6), admissions (52 - width), busy mask (width <= 32). Changes to
// these fields have a single linearization point, including for snapshots.
// A full tally transfers to wide counters before it can wrap.
const CLOSED: u64 = 1 << 63;
const CURSOR: u32 = 58;
const PEAK: u32 = 52;
const LOW: u64 = (1 << PEAK) - 1;

pub(super) struct Bitmap {
    value: AtomicU64,
    width: u32,
}

impl Bitmap {
    fn take(&self) -> Option<u8> {
        let step = 1u64 << self.width;
        let mask = step - 1;
        let mut old = self.value.load(Ordering::Relaxed);
        loop {
            let available = !old & mask;
            if old & CLOSED != 0 || available == 0 || old & LOW > LOW - step {
                return None;
            }
            let after = available & (u64::MAX << (old >> CURSOR));
            let slot = if after != 0 { after } else { available }.trailing_zeros();
            let cursor = if slot + 1 == self.width { 0 } else { slot + 1 };
            let active = self.width - available.count_ones() + 1;
            let peak = (old >> PEAK & 63).max(active as u64);
            let updated =
                ((old & LOW) + step) | (1 << slot) | (peak << PEAK) | ((cursor as u64) << CURSOR);
            match self.value.compare_exchange_weak(
                old,
                updated,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(slot as u8),
                Err(observed) => old = observed,
            }
        }
    }

    fn give_back(&self, index: u8) -> bool {
        let bit = 1 << index;
        let old = self.value.fetch_and(!bit, Ordering::AcqRel);
        debug_assert_ne!(old & (bit | CLOSED), 0);
        old & CLOSED == 0
    }

    fn add_to(&self, load: &mut Load, value: u64) {
        let mask = (1u64 << self.width) - 1;
        load.running += (value & mask).count_ones() as usize;
        load.peak_running = load.peak_running.max((value >> PEAK & 63) as usize);
        load.admitted = load.admitted.saturating_add((value & LOW) >> self.width);
    }

    fn collect(&self, state: &mut State) {
        if self.value.load(Ordering::Relaxed) == CLOSED {
            return;
        }
        let old = self.value.swap(CLOSED, Ordering::AcqRel);
        debug_assert_eq!((state.load.running, state.load.pending()), (0, 0));
        self.add_to(&mut state.load, old);
        for (i, slot) in state.slots.iter_mut().enumerate() {
            *slot = ((old >> i) & 1) as usize;
        }
        state
            .levels
            .as_mut()
            .unwrap()
            .reset_serial(&state.slots, (old >> CURSOR) as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unused_multiplexed_services_pay_for_stripes_only_on_demand() {
        use crate::{Concurrency, QueueLimits};
        use std::num::NonZeroUsize;
        let policy = ServiceSchedule::new(
            Concurrency::Unlimited,
            Replication::Singleton,
            NonZeroUsize::MIN,
            NonZeroUsize::new(13).unwrap(),
            QueueLimits::NONE,
        )
        .unwrap();
        let ready = Ready::new(policy);
        let Ready::Striped(w) = &ready else {
            panic!("no stripes");
        };
        let mut load = Load::default();
        ready.snapshot(&mut load);
        assert!(w.get().is_none());
        let (stripe, _) = ready.take(&policy).unwrap();
        ready.snapshot(&mut load);
        assert_eq!((load.admitted, load.running), (1, 1));
        assert!(ready.give_back(stripe));
    }

    #[test]
    fn near_wrap_collects_without_confusing_tally_peak_or_occupied_bits() {
        for width in [2u32, 7, 16, 31, 32] {
            let step = 1u64 << width;
            let last = LOW / step;
            let bitmap = Bitmap {
                width,
                value: AtomicU64::new((last - 1) * step),
            };
            assert_eq!(bitmap.take(), Some(0));
            assert_eq!(bitmap.take(), None);
            let mut sample = Load::default();
            bitmap.add_to(&mut sample, bitmap.value.load(Ordering::Acquire));
            assert_eq!(
                (sample.running, sample.peak_running, sample.admitted),
                (1, 1, last)
            );
            assert!(bitmap.give_back(0));
            assert_eq!(bitmap.take(), None);
        }
    }
}
