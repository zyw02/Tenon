//! Feedback for a reentrant singleton with no explicit deployment budget.
//! Measure handler residence and time spent inside poll. Neither waiting
//! for admission nor executing the caller is part of a sample. No worker,
//! timer, or service instance is created by this controller.
use super::{Permit, ServicePool, ServiceSchedule, State, WakeBatch};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Feedback {
    completed: usize,
    elapsed: u128,
    active: u128,
    previous: Option<(usize, u128)>,
    probing: bool,
    paused: bool,
}

impl Feedback {
    fn propose(
        &mut self,
        current: usize,
        base: usize,
        elapsed: u128,
        active: u128,
    ) -> Option<usize> {
        if self.probing {
            return None;
        }
        self.completed += 1;
        self.elapsed = self.elapsed.saturating_add(elapsed.max(1));
        self.active = self.active.saturating_add(active.max(1));
        // One sample per current credit before changing the window.
        if self.completed < current {
            return None;
        }
        self.completed = 0;
        let elapsed = std::mem::take(&mut self.elapsed);
        let active = std::mem::take(&mut self.active);
        let mean = (elapsed / current as u128).max(1);
        // A service that serializes internally can spend most of its life
        // suspended. Roll back a probe if width / mean service time has
        // not improved. Do not keep probing a stalled downstream.
        if let Some((before, latency)) = self.previous.take()
            && before < current
            && mean.saturating_mul(before as u128) >= latency.saturating_mul(current as u128)
        {
            self.paused = true;
            return Some(before);
        }
        let estimate =
            (elapsed.saturating_mul(base as u128) / active).min(usize::MAX as u128) as usize;
        if estimate <= current {
            return (estimate < current).then_some(estimate.max(base));
        }
        if self.paused {
            return None;
        }
        self.previous = Some((current, mean));
        Some(estimate)
    }
}

// Manual budgets and non-reentrant services skip timing entirely. Borrow the
// existing service or guarded listener future. An aborted future never supplies a sample.
impl Permit<'_> {
    pub(crate) async fn run<T>(
        permit: Option<&Self>,
        mut work: impl std::future::Future<Output = T> + Unpin,
    ) -> T {
        let Some(permit) = permit.filter(|p| p.pool.policy.automatic) else {
            return work.await;
        };
        let start = Instant::now();
        let mut active = Duration::ZERO;
        let mut suspended = false;
        let result = std::future::poll_fn(|cx| {
            let begin = if suspended { Instant::now() } else { start };
            let answer = std::pin::Pin::new(&mut work).poll(cx);
            active = active.saturating_add(begin.elapsed());
            suspended |= answer.is_pending();
            answer
        })
        .await;
        let elapsed = if suspended { start.elapsed() } else { active };
        permit.pool.observe(elapsed.as_nanos(), active.as_nanos());
        result
    }
}

impl State {
    pub(super) fn adjust_window(&mut self, next: usize) {
        if self.window != next {
            self.window = self
                .destination
                .as_ref()
                .map_or(next, |d| d.adjust_window(next));
        }
    }
}

impl ServicePool {
    fn observe(&self, elapsed: u128, active: u128) {
        let base = self.policy.max_in_flight;
        let mut state = self.state.lock().expect("service queue");
        let width = state.window;
        if state.load.running != width || state.load.pending() == 0 {
            return;
        }
        let Some(control) = &mut state.feedback else {
            return;
        };
        let Some(proposal) = control.propose(width, base, elapsed, active) else {
            return;
        };
        let next = crate::rules::probe_width(base, width, proposal, self.policy.per_replica);
        if next <= width {
            // Drain excess admissions naturally. Never cancel running work.
            state.adjust_window(next);
            return;
        }
        control.probing = true;
        drop(state);
        // Never access the OS under a provider or runtime lock.
        let room = super::memory::growth_allowed();
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("service queue");
        let Some(control) = &mut state.feedback else {
            return;
        };
        control.probing = false;
        if !room {
            control.paused = true;
            control.previous = None;
            state.adjust_window(base);
            return;
        }
        if state.load.pending() > 0 {
            state.adjust_window(next);
            state.distribute(&self.policy, &mut wakes);
        }
    }

    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
    pub(crate) fn transport_window(&self) -> usize {
        if self.policy.automatic {
            // Let one further cohort reach admission so the controller
            // sees continuous backlog even when completions arrive in a
            // batch. These are source futures, not extra execution permits.
            let state = self.state.lock().expect("service queue");
            if state.feedback.as_ref().is_none_or(|f| f.paused) {
                return state.window;
            }
            crate::rules::probe_width(
                self.policy.max_in_flight,
                state.window,
                self.policy.per_replica,
                self.policy.per_replica,
            )
        } else {
            self.policy.initial_concurrency().get()
        }
    }
}

impl ServiceSchedule {
    pub(super) fn feedback(&self) -> Option<Box<Feedback>> {
        self.automatic.then(Box::default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn width_scales_with_cores_and_wait_ratio_within_the_provider_contract() {
        for base in [1, 2, 4, 19, 64, 256] {
            let mut c = Feedback::default();
            let mut width = base;
            let maximum = base * 3;
            // Four units of elapsed time per active unit. The first
            // sample set permits one extra credit per completed handler.
            for expected in [base * 2, maximum, maximum] {
                for _ in 1..width {
                    assert_eq!(c.propose(width, base, 40, 10), None);
                }
                let estimate = c.propose(width, base, 40, 10).unwrap();
                width = crate::rules::probe_width(base, width, estimate, maximum);
                assert_eq!(width, expected);
            }
            // A change to synchronous work must remove the speculative
            // capacity even when the downstream no longer suspends us.
            for _ in 1..width {
                assert_eq!(c.propose(width, base, 10, 10), None);
            }
            assert_eq!(c.propose(width, base, 10, 10), Some(base));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn probe_budget_fails_closed_under_pressure_and_never_overflows() {
        assert!(!crate::rules::growth_room(0, 1));
        assert!(!crate::rules::growth_room(u64::MAX, 0));
        assert!(!crate::rules::growth_room(99, 100));
        assert!(crate::rules::growth_room(100, 100));
        let limit = usize::MAX;
        assert_eq!(crate::rules::probe_width(1, limit - 1, limit, limit), limit);
        assert_eq!(crate::rules::probe_width(1, 1, limit, limit), 2);
    }

    #[test]
    fn probe_reacts_to_suspension_and_stops_on_a_serial_downstream() {
        let mut c = Feedback::default();
        for _ in 0..2 {
            assert_eq!(c.propose(2, 2, 10, 10), None);
        }
        assert_eq!(c.propose(2, 2, 100, 10), None);
        assert_eq!(c.propose(2, 2, 100, 10), Some(20));
        for _ in 1..4 {
            assert_eq!(c.propose(4, 2, 200, 10), None);
        }
        assert_eq!(c.propose(4, 2, 200, 10), Some(2));
        for _ in 0..10 {
            assert_eq!(c.propose(2, 2, 100, 10), None);
        }
    }
}
