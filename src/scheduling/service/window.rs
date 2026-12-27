//! Feedback for a reentrant singleton with no explicit deployment budget.
//! Measure handler residence and time spent inside poll. Neither waiting
//! for admission nor executing the caller is part of a sample. No worker,
//! timer, or service instance is created by this controller.
use super::{Permit, ServicePool, ServiceSchedule, State, WakeBatch};
use std::time::{Duration, Instant};

struct Probe {
    width: usize,
    mean: u128,
    confirming: bool,
}

enum Outcome {
    Confirm,
    RollBack,
    Improved,
}

impl Probe {
    // With no throughput gain, mean latency grows in proportion to width.
    // Express the observed slowdown on the same scale, without division by
    // a small change in width or assuming that every probe doubles it.
    fn assess(&self, width: usize, mean: u128, retry: bool) -> Outcome {
        let added = width - self.width;
        let serial = self.mean.saturating_mul(added as u128);
        let cost = mean
            .saturating_sub(self.mean)
            .saturating_mul(self.width as u128);
        // A delayed wake can affect a whole window. Conversely, old calls
        // can make a serial downstream look fast, especially when adding
        // just one credit. Only fast-track a clear gain on a fresh doubling.
        if !self.confirming && (retry || added < self.width || cost > serial / 4) {
            return Outcome::Confirm;
        }
        // Allow for timing noise around the serial rate on confirmation.
        if cost >= serial - serial / 8 {
            Outcome::RollBack
        } else {
            Outcome::Improved
        }
    }
}

#[derive(Default)]
pub(super) struct Feedback {
    completed: usize,
    elapsed: u128,
    active: u128,
    probe: Option<Probe>,
    backoff: u8,
    cooldown: u8,
    checking_memory: bool,
    memory_limited: bool,
}

impl Feedback {
    fn back_off(&mut self, probe: &Probe) {
        // For short calls, space out OS memory checks by 8, 16, then 32
        // windows. For slow calls, aim for about 64 ms at the prior rate,
        // keeping at least four windows between probes. This is a sample
        // budget, not a timer or a deadline.
        self.backoff = self.backoff.saturating_mul(2).clamp(8, 32);
        let windows = Duration::from_millis(64).as_nanos() / probe.mean;
        self.cooldown = windows.clamp(4, u128::from(self.backoff)) as u8;
    }

    fn propose(
        &mut self,
        current: usize,
        base: usize,
        elapsed: u128,
        active: u128,
    ) -> Option<usize> {
        if self.checking_memory {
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
        if self.memory_limited {
            // Nested waits may have prevented the last contraction.
            return (current > base).then_some(base);
        }
        let estimate =
            (elapsed.saturating_mul(base as u128) / active).min(usize::MAX as u128) as usize;
        let probe = self.probe.take().filter(|p| p.width < current);
        // Shrink immediately on a long poll. Let one interrupted probe
        // retry at once, but avoid checking memory on every alternation
        // between suspended and compute-bound calls.
        if estimate < current {
            if let Some(probe) = probe {
                if self.backoff == 0 {
                    self.backoff = 4;
                } else {
                    self.back_off(&probe);
                }
            }
            return Some(estimate.max(base));
        }
        let mean = (elapsed / current as u128).max(1);
        if let Some(mut probe) = probe {
            match probe.assess(current, mean, self.backoff != 0) {
                Outcome::Confirm => {
                    probe.confirming = true;
                    self.probe = Some(probe);
                    return None;
                }
                Outcome::RollBack => {
                    self.back_off(&probe);
                    return Some(probe.width);
                }
                Outcome::Improved => self.backoff = 0,
            }
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return None;
        }
        if estimate == current {
            return None;
        }
        self.probe = Some(Probe {
            width: current,
            mean,
            confirming: false,
        });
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
        control.checking_memory = true;
        drop(state);
        // Never access the OS under a provider or runtime lock.
        let room = super::memory::growth_allowed();
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("service queue");
        let Some(control) = &mut state.feedback else {
            return;
        };
        control.checking_memory = false;
        if !room {
            control.memory_limited = true;
            control.probe = None;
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
            // batch, including during cooldown. These are source futures,
            // not extra execution permits.
            let state = self.state.lock().expect("service queue");
            if state.feedback.as_ref().is_none_or(|f| f.memory_limited) {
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

    // Feed one saturated window of completions without depending on timers,
    // host CPU count or the availability of cgroup metrics.
    fn round(c: &mut Feedback, width: usize, elapsed: u128, active: u128) -> Option<usize> {
        for _ in 1..width {
            assert_eq!(c.propose(width, 2, elapsed, active), None);
        }
        c.propose(width, 2, elapsed, active)
    }

    #[test]
    fn a_slow_probe_recovers_without_draining_the_service() {
        for samples in [[500, 100, 100, 100], [900; 4]] {
            let mut c = Feedback::default();
            assert_eq!(round(&mut c, 2, 100, 10), Some(20));
            for elapsed in samples {
                assert_eq!(c.propose(4, 2, elapsed, 10), None);
            }
            // Verify at four, then keep growing from the recovered rate.
            assert_eq!(round(&mut c, 4, 100, 10), Some(20));
            assert_eq!(round(&mut c, 8, 100, 10), Some(20));
        }
    }

    #[test]
    fn one_blocking_poll_can_retry_immediately_but_repeated_contractions_back_off() {
        let mut c = Feedback::default();
        assert_eq!(round(&mut c, 2, 100, 10), Some(20));
        assert_eq!(round(&mut c, 4, 300, 300), Some(2));
        assert_eq!(round(&mut c, 2, 100, 10), Some(20));
        assert_eq!(round(&mut c, 4, 300, 300), Some(2));
        for _ in 0..8 {
            assert_eq!(round(&mut c, 2, 100, 10), None);
        }
        assert_eq!(round(&mut c, 2, 100, 10), Some(20));
    }

    #[test]
    fn slow_serial_calls_do_not_require_32_long_windows_to_retry() {
        let ms = Duration::from_millis(1).as_nanos();
        for (latency, skip) in [(10 * ms, 6), (50 * ms, 4)] {
            let mut c = Feedback::default();
            for _ in 0..3 {
                assert!(round(&mut c, 2, latency, ms).is_some());
                assert_eq!(round(&mut c, 4, 2 * latency, ms), None);
                assert_eq!(round(&mut c, 4, 2 * latency, ms), Some(2));
                for _ in 0..skip {
                    assert_eq!(round(&mut c, 2, latency, ms), None);
                }
            }
            assert!(round(&mut c, 2, latency, ms).is_some());
        }
    }

    #[test]
    fn width_scales_with_cores_and_wait_ratio_within_the_provider_contract() {
        for base in [1, 2, 4, 19, 64, 256] {
            let mut c = Feedback::default();
            let mut width = base;
            let maximum = base * 3;
            // Four units of elapsed time per active unit. The first
            // sample set permits one extra credit per completed handler.
            let target = Some(base * 4);
            for (expected, proposal) in [
                (base * 2, target),
                (maximum, target),
                (maximum, None), // Confirm the partial step from 2C to 3C.
                (maximum, target),
            ] {
                for _ in 1..width {
                    assert_eq!(c.propose(width, base, 40, 10), None);
                }
                let estimate = c.propose(width, base, 40, 10);
                assert_eq!(estimate, proposal);
                width = crate::rules::probe_width(base, width, estimate.unwrap_or(width), maximum);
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
    fn probe_reacts_to_suspension_and_backs_off_on_a_serial_downstream() {
        let mut c = Feedback::default();
        for _ in 0..2 {
            assert_eq!(c.propose(2, 2, 10, 10), None);
        }
        assert_eq!(c.propose(2, 2, 100, 10), None);
        assert_eq!(c.propose(2, 2, 100, 10), Some(20));
        assert_eq!(round(&mut c, 4, 200, 10), None);
        assert_eq!(round(&mut c, 4, 200, 10), Some(2));
        for delay in [8, 16, 32, 32] {
            for _ in 0..delay {
                assert_eq!(round(&mut c, 2, 100, 10), None);
            }
            assert_eq!(round(&mut c, 2, 100, 10), Some(20));
            // Requests already in flight make the first window look fast.
            // The next window only beats serial scaling by timer noise.
            for elapsed in [100, 100, 150, 200] {
                assert_eq!(c.propose(4, 2, elapsed, 10), None);
            }
            assert_eq!(round(&mut c, 4, 199, 10), Some(2));
        }
    }

    #[test]
    fn a_sustained_slowdown_can_clear_while_the_queue_stays_full() {
        let mut c = Feedback::default();
        assert_eq!(round(&mut c, 2, 100, 10), Some(20));
        assert_eq!(round(&mut c, 4, 500, 10), None);
        assert_eq!(round(&mut c, 4, 300, 10), Some(2));
        for _ in 0..8 {
            assert_eq!(round(&mut c, 2, 100, 10), None);
        }
        assert_eq!(round(&mut c, 2, 100, 10), Some(20));
        assert_eq!(round(&mut c, 4, 100, 10), None);
        assert_eq!(round(&mut c, 4, 100, 10), Some(20));
        // After a successful retry use normal growth again.
        assert_eq!(round(&mut c, 8, 100, 10), Some(20));
    }

    #[test]
    fn a_serial_queue_cannot_use_transitional_completions_to_keep_growing() {
        let mut c = Feedback::default();
        assert_eq!(c.propose(1, 1, 10, 1), Some(10));
        // With only one downstream slot the first call at width two
        // did not have to wait for its peer. Subsequent calls do.
        for elapsed in [10, 20, 20] {
            assert_eq!(c.propose(2, 1, elapsed, 1), None);
        }
        assert_eq!(c.propose(2, 1, 20, 1), Some(1));
    }

    #[test]
    fn a_partial_probe_at_the_declared_limit_still_checks_steady_state() {
        let mut c = Feedback::default();
        let estimate = round(&mut c, 4, 40, 1).unwrap();
        let width = crate::rules::probe_width(2, 4, estimate, 5);
        assert_eq!(width, 5);
        // Only one completion reflects the depth of the new queue.
        for elapsed in [40, 40, 40, 40, 50] {
            assert_eq!(c.propose(width, 2, elapsed, 1), None);
        }
        assert_eq!(round(&mut c, width, 50, 1), Some(4));
    }

    #[test]
    fn memory_pressure_retries_a_contraction_deferred_by_nested_waits() {
        let mut c = Feedback {
            memory_limited: true,
            ..Feedback::default()
        };
        assert_eq!(round(&mut c, 4, 100, 10), Some(2));
        assert_eq!(round(&mut c, 3, 100, 10), Some(2));
        assert_eq!(round(&mut c, 2, 100, 10), None);
    }

    #[test]
    fn feedback_survives_handoff_until_the_last_reservation_is_cancelled() {
        use super::super::ChannelScope;
        use std::task::{Context, Waker};

        let pool = ServicePool::new(ServiceSchedule {
            per_replica: 8,
            automatic: true,
            backpressure: true,
            ..ServiceSchedule::default()
        });
        let permit = pool.try_enter().unwrap();
        let scope = ChannelScope {
            name: "caller",
            grant: None,
        };
        let mut waiting =
            Box::pin(pool.enter(scope, "caller", Default::default(), None, || Ok(())));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        {
            let mut state = pool.state.lock().unwrap();
            let c = state.feedback.as_mut().unwrap();
            c.memory_limited = true;
            c.backoff = 8;
        }
        drop(permit);
        // The queue is empty but the woken caller still owns its slot.
        {
            let state = pool.state.lock().unwrap();
            assert_eq!(state.load.pending(), 0);
            assert_eq!(state.load.running, 1);
            let c = state.feedback.as_ref().unwrap();
            assert!(c.memory_limited);
            assert_eq!(c.backoff, 8);
        }
        drop(waiting);
        let mut state = pool.state.lock().unwrap();
        assert_eq!(state.load.running, 0);
        let c = state.feedback.as_mut().unwrap();
        assert!(!c.memory_limited);
        assert_eq!(c.backoff, 0);
        assert_eq!(c.propose(1, 1, 100, 10), Some(10));
    }

    #[test]
    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
    fn only_memory_pressure_disables_prefetch_until_drain() {
        let pool = ServicePool::new(ServiceSchedule {
            max_in_flight: 2,
            per_replica: 8,
            automatic: true,
            ..ServiceSchedule::default()
        });
        let permit = pool.try_enter().unwrap();
        {
            let mut state = pool.state.lock().unwrap();
            let c = state.feedback.as_mut().unwrap();
            assert_eq!(round(c, 2, 100, 10), Some(20));
            assert_eq!(round(c, 4, 200, 10), None);
            assert_eq!(round(c, 4, 200, 10), Some(2));
        }
        // A sender can still supply the backlog needed for another probe.
        assert_eq!(pool.transport_window(), 4);
        {
            let mut state = pool.state.lock().unwrap();
            let c = state.feedback.as_mut().unwrap();
            c.memory_limited = true;
            for _ in 0..64 {
                assert_eq!(round(c, 2, 100, 10), None);
            }
        }
        assert_eq!(pool.transport_window(), 2);
        drop(permit);
        assert_eq!(pool.transport_window(), 4);
        let mut state = pool.state.lock().unwrap();
        assert_eq!(
            round(state.feedback.as_mut().unwrap(), 2, 100, 10),
            Some(20)
        );
    }
}
