//! Recheck the live queue around memory probes and distribute new slots.
//! Drop the queue guard before the wake batch can notify another caller.

use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use super::super::{ServicePool, State, WakeBatch, memory};
use super::growth::affordable;
use super::{Cold, FIRST_COLD_GROUPS, MAX_IDLE, PollProfile, Probe, Ramp, Stage, Trial};
use crate::ServiceKey;

impl ServicePool {
    pub(super) fn cold_wait(
        &self,
        key: Option<ServiceKey>,
        delay: Duration,
        active: Duration,
        end: Instant,
    ) {
        self.try_cold(key, delay, active, end, memory::growth_room);
    }

    pub(super) fn try_cold(
        &self,
        key: Option<ServiceKey>,
        delay: Duration,
        active: Duration,
        end: Instant,
        room: impl FnOnce() -> u64,
    ) {
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("service queue");
        if self.ramping.load(Relaxed) != Stage::Cold as u8 {
            return;
        }
        let base = self.policy.max_in_flight;
        let width = state.window;
        let full = state.load.running == width;
        let Some(control) = &mut state.feedback else {
            return;
        };
        let Some(key) = key else {
            self.stop_cold(&mut state);
            return;
        };
        let cold = control.cold.get_or_insert(Cold {
            key,
            delay,
            started: end,
            active: Duration::ZERO,
            seen: 0,
            ceiling: crate::rules::cold_ceiling(
                self.policy.per_replica,
                base.saturating_mul(FIRST_COLD_GROUPS),
                self.policy.window == crate::scheduling::WindowPolicy::Bounded,
            ),
        });
        if !cold.record(key, delay, active, end, base) {
            self.stop_cold(&mut state);
            return;
        }
        if !full || cold.seen < width {
            return;
        }
        if control.ramp.as_ref().is_none_or(|r| r.target == width) {
            // At the checkpoint every admitted call, including the last
            // one, must have supplied its own matching timer observation.
            // Neither the elapsed-time nor the cumulative poll budget resets.
            // The last qualifying wait owns this probe until it returns.
            if control.checking_memory {
                return;
            }
            control.checking_memory = true;
            let (started, delay) = (cold.started, cold.delay);
            let mean = delay.as_nanos();
            drop(state);
            let room = room();
            state = self.state.lock().expect("service queue");
            // Completion and cancellation both disarm this trial. This
            // permit is still live so a new burst cannot have started.
            let Some(control) = &mut state.feedback else {
                return;
            };
            control.checking_memory = false;
            if self.ramping.load(Relaxed) != Stage::Cold as u8 {
                return;
            }
            let cold = control.cold.as_mut().expect("active cold probe");
            let target = cold.target(base, width, room);
            if target <= width || started.elapsed() >= delay {
                if room == 0 {
                    control.memory_limited = true;
                    control.ramp = None;
                    control.trial = None;
                }
                self.stop_cold(&mut state);
                return;
            }
            if let Some(ramp) = &mut control.ramp {
                // Keep the original rollback width and count of real grants.
                ramp.target = target;
            } else {
                control.trial = Some(Trial::Growth(Probe {
                    width: base,
                    mean,
                    confirming: false,
                    accelerated: true,
                    retry: None,
                }));
                control.ramp = Some(Ramp::new(target, mean, end, Some(key), Stage::Clock));
            }
        }
        self.advance(&mut state, &mut wakes, Stage::Cold);
    }

    // A qualifying suspension can release one more waiter within an approved
    // probe. A single future that repeatedly yields cannot fill the window.
    // Return true when this wait must be evaluated under the cold rules.
    pub(super) fn stage(
        &self,
        stage: Stage,
        spent: Duration,
        end: Instant,
        key: Option<ServiceKey>,
    ) -> bool {
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("service queue");
        // Another timer can expire the history while we wait for the lock.
        // All calls which read the old hint still owe their own fresh vote.
        let current = self.ramping.load(Relaxed);
        if current != stage as u8 {
            return stage == Stage::Clock && current == Stage::Cold as u8;
        }
        let base = self.policy.max_in_flight;
        let width = state.window;
        let full = state.load.running == width;
        let Some(control) = &mut state.feedback else {
            return false;
        };
        if let Some(history) = &control.history {
            let eligible = std::mem::take(&mut control.cold_on_expiry);
            let same = Some(history.key) == key;
            if !same || end.saturating_duration_since(history.end) > MAX_IDLE {
                let cold = eligible && same && spent <= stage.poll_limit();
                control.history = None;
                self.ramping.store(
                    if cold { Stage::Cold } else { Stage::Stopped } as u8,
                    Relaxed,
                );
                return cold;
            }
        }
        if control
            .ramp
            .as_ref()
            .is_some_and(|r| r.key != key || end.saturating_duration_since(r.end) > MAX_IDLE)
        {
            control.ramp = None;
            self.ramping.store(Stage::Stopped as u8, Relaxed);
            return false;
        }
        if spent > stage.poll_limit()
            && !(stage == Stage::Clock
                && control.ramp.as_mut().is_some_and(|r| {
                    r.interruptions += 1;
                    r.interruptions <= r.staged / 32
                        && spent.as_nanos() <= r.mean / 8
                        && spent <= Duration::from_millis(1)
                }))
        {
            control.history = None;
            self.ramping.store(Stage::Stopped as u8, Relaxed);
            return false;
        }
        if !full || control.checking_memory {
            return false;
        }
        if control.history.is_some() {
            control.checking_memory = true;
            drop(state);
            let room = memory::growth_room();
            state = self.state.lock().expect("service queue");
            let full = state.load.running == width;
            let Some(control) = &mut state.feedback else {
                return false;
            };
            control.checking_memory = false;
            control.memory_limited = room == 0;
            // A concurrent completion or slow poll invalidates the hint.
            let Some(history) = control.history.take() else {
                return false;
            };
            let target =
                crate::rules::probe_width(base, history.width, usize::MAX, self.policy.per_replica);
            let target = target.min(affordable(base, room));
            if !full || target <= width {
                self.ramping.store(Stage::Stopped as u8, Relaxed);
                return false;
            }
            control.trial = Some(Trial::Growth(Probe {
                width: base,
                mean: history.mean,
                confirming: false,
                accelerated: true,
                retry: None,
            }));
            control.ramp = Some(Ramp::new(target, history.mean, end, key, history.stage));
        }
        self.advance(&mut state, &mut wakes, stage);
        false
    }

    fn advance(&self, state: &mut State, wakes: &mut WakeBatch, stage: Stage) {
        let width = state.window;
        let Some(control) = &mut state.feedback else {
            return;
        };
        let Some(ramp) = &mut control.ramp else {
            return;
        };
        let next = width.saturating_add(1).min(ramp.target);
        if next == ramp.target
            && !(stage == Stage::Cold && control.cold.as_ref().is_some_and(|c| next < c.ceiling))
        {
            self.ramping.store(Stage::Stopped as u8, Relaxed);
        }
        if next > width {
            ramp.staged += 1;
            state.adjust_window(next);
            state.distribute(&self.policy, wakes);
        }
    }

    pub(super) fn observe(
        &self,
        key: Option<ServiceKey>,
        elapsed: u128,
        active: u128,
        end: Instant,
        poll: PollProfile,
    ) {
        let base = self.policy.max_in_flight;
        let mut state = self.state.lock().expect("service queue");
        let width = state.window;
        let running = state.load.running;
        let busy = running == width && state.load.pending() != 0;
        self.stop_cold(&mut state);
        let Some(control) = &mut state.feedback else {
            return;
        };
        if control.history.take().is_some() {
            self.ramping.store(Stage::Stopped as u8, Relaxed);
        }
        // Stop staging at the first completion. Also check the tail after
        // the queue empties so an untested reservation cannot seed a replay.
        if let Some(ramp) = &mut control.ramp {
            if ramp.peak == 0 {
                self.ramping.store(Stage::Stopped as u8, Relaxed);
            }
            if key == ramp.key {
                ramp.record(running, elapsed, active, end, poll);
            } else {
                control.ramp = None;
            }
        }
        if !busy && !control.suspicious_reply(elapsed) {
            return;
        }
        let Some(proposal) = control.sample(width, base, elapsed, active, end, poll) else {
            return;
        };
        let next = crate::rules::probe_width(base, width, proposal, self.policy.per_replica);
        let next = control.retry_target(width, next);
        if next <= width {
            // Drain excess admissions naturally. Never cancel running work.
            state.adjust_window(next);
            return;
        }
        control.checking_memory = true;
        let stage = control.stage;
        let repeat = control.repeat_growth;
        drop(state);
        // Never access the OS under a provider or runtime lock.
        let room = memory::growth_room();
        let mut widened = next;
        for shift in 2..=stage.doublings(repeat) {
            if room < (1 << shift) - 1 {
                break;
            }
            widened = crate::rules::probe_width(base, widened, proposal, self.policy.per_replica);
        }
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("service queue");
        let pending = state.load.pending() > 0;
        let Some(control) = &mut state.feedback else {
            return;
        };
        control.checking_memory = false;
        if room == 0 {
            control.memory_limited = true;
            control.trial = None;
            state.adjust_window(base);
            return;
        }
        if pending {
            // Extra clock credits must honor the same refusal boundary as
            // the ordinary doubling, even after the preceding queue drained.
            let widened = control.retry_target(width, widened);
            if widened > next
                && let Some(Trial::Growth(probe)) = &mut control.trial
            {
                probe.accelerated = true;
                control.ramp = Some(Ramp::new(widened, probe.mean, end, key, stage));
                self.ramping.store(stage as u8, Relaxed);
            }
            state.adjust_window(next);
            state.distribute(&self.policy, &mut wakes);
        }
    }
}
