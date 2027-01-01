//! Feedback for a reentrant async singleton with a dynamic admission window.
//! Measure handler residence and time spent inside poll. Neither waiting
//! for admission nor executing the caller is part of a sample. No worker,
//! timer, or service instance is created by this controller.

mod growth;
mod observation;

use super::{ServicePool, ServiceSchedule, State, WakeBatch};
use crate::ServiceKey;
use growth::affordable;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

const FIRST_COLD_GROUPS: usize = 256;
const MAX_LIGHT_POLL: Duration = Duration::from_micros(32);
// An owner handoff can suspend before the handler reaches the host clock.
// Use the stronger signal only for waves that actually registered timers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
enum Stage {
    #[default]
    Stopped,
    Cold,
    FirstPoll,
    Clock,
}

const MAX_CLOCK_POLL: Duration = Duration::from_micros(128);
const MAX_IDLE: Duration = Duration::from_millis(250);

// No throughput estimate exists before the first reply. Require all
// initial slots to reach comparable, single, finite host waits. Afterwards
// each additional suspension can fund only the next admission.
struct Cold {
    key: ServiceKey,
    delay: Duration,
    started: Instant,
    active: Duration,
    seen: usize,
    // May tighten on a later memory sample, never increase within a burst.
    ceiling: usize,
}

// A cooldown and a growth probe never overlap. Keep two low-width
// observations, then use their storage for the next probe.
enum Trial {
    Cooldown { fastest: u128, second: u128 },
    Growth(Probe),
}

struct Probe {
    width: usize,
    mean: u128,
    confirming: bool,
    accelerated: bool,
    retry: Option<RetrySample>,
}

// A recent fully observed wave on this instance is a hint, never a permit.
struct History {
    stage: Stage,
    key: ServiceKey,
    width: usize,
    mean: u128,
    end: Instant,
}

struct Ramp {
    stage: Stage,
    key: Option<ServiceKey>,
    target: usize,
    staged: usize,
    interruptions: usize,
    peak: usize,
    matched: usize,
    missed: usize,
    completed_clocks: usize,
    delayed_polls: usize,
    unsuitable_reply: bool,
    mean: u128,
    end: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PollProfile {
    Ready,
    Light,
    Clock,
    SingleClock(u32),
    DelayedClock(u32),
    Other,
}

impl PollProfile {
    fn uses_clock(self) -> bool {
        matches!(self, Self::Clock | Self::SingleClock(_))
    }
}

struct RetrySample {
    reference: u128,
    first: Option<Instant>,
    span: u128,
    previous_lead: u128,
}

#[derive(Default)]
pub(super) struct Feedback {
    completed: usize,
    elapsed: u128,
    active: u128,
    light_samples: usize,
    clock_samples: usize,
    stage: Stage,
    shortest: u128,
    longest: u128,
    repeat_growth: bool,
    faster_veto: bool,
    refused_at: Option<usize>,
    history: Option<History>,
    cold: Option<Cold>,
    ramp: Option<Ramp>,
    trial: Option<Trial>,
    backoff: u8,
    cooldown: u8,
    checking_memory: bool,
    memory_limited: bool,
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
    pub(super) fn reset_feedback(&self, control: &mut Feedback) {
        let blocked = control.memory_limited
            || control.faster_veto
            || control.backoff != 0
            || control
                .ramp
                .as_ref()
                .is_some_and(|r| !r.can_retry_cold(self.policy.max_in_flight));
        let history = control
            .ramp
            .take()
            .and_then(|r| r.history(self.policy.max_in_flight));
        self.ramping.store(
            history
                .as_ref()
                .map_or(if blocked { Stage::Stopped } else { Stage::Cold }, |h| {
                    h.stage
                }) as u8,
            Relaxed,
        );
        *control = Feedback {
            history,
            ..Feedback::default()
        };
    }

    // Called under the provider lock, including for cancelled reservations.
    pub(super) fn stop_cold(&self) {
        if self.ramping.load(Relaxed) == Stage::Cold as u8 {
            self.ramping.store(Stage::Stopped as u8, Relaxed);
        }
    }

    fn cold_wait(&self, key: Option<ServiceKey>, delay: Duration, active: Duration, end: Instant) {
        self.try_cold(key, delay, active, end, super::memory::growth_room);
    }

    fn try_cold(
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
            self.stop_cold();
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
            self.stop_cold();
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
                self.stop_cold();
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
    fn stage(&self, stage: Stage, spent: Duration, end: Instant, key: Option<ServiceKey>) {
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("service queue");
        // The first completion can close the ramp while we wait for the lock.
        if self.ramping.load(Relaxed) != stage as u8 {
            return;
        }
        let base = self.policy.max_in_flight;
        let width = state.window;
        let full = state.load.running == width;
        let Some(control) = &mut state.feedback else {
            return;
        };
        if control
            .history
            .as_ref()
            .is_some_and(|h| Some(h.key) != key || end.saturating_duration_since(h.end) > MAX_IDLE)
            || control
                .ramp
                .as_ref()
                .is_some_and(|r| r.key != key || end.saturating_duration_since(r.end) > MAX_IDLE)
        {
            control.history = None;
            control.ramp = None;
            self.ramping.store(Stage::Stopped as u8, Relaxed);
            return;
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
            return;
        }
        if !full || control.checking_memory {
            return;
        }
        if control.history.is_some() {
            control.checking_memory = true;
            drop(state);
            let room = super::memory::growth_room();
            state = self.state.lock().expect("service queue");
            let full = state.load.running == width;
            let Some(control) = &mut state.feedback else {
                return;
            };
            control.checking_memory = false;
            control.memory_limited = room == 0;
            // A concurrent completion or slow poll invalidates the hint.
            let Some(history) = control.history.take() else {
                return;
            };
            let target =
                crate::rules::probe_width(base, history.width, usize::MAX, self.policy.per_replica);
            let target = target.min(affordable(base, room));
            if !full || target <= width {
                self.ramping.store(Stage::Stopped as u8, Relaxed);
                return;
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

    fn observe(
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
        let Some(control) = &mut state.feedback else {
            return;
        };
        self.stop_cold();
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
        let room = super::memory::growth_room();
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

    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
    pub(crate) fn transport_window(&self) -> usize {
        if self.policy.automatic() {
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
    pub(super) fn initial_stage(&self) -> std::sync::atomic::AtomicU8 {
        let stage = if self.automatic() && self.max_in_flight < self.per_replica {
            Stage::Cold
        } else {
            Stage::Stopped
        };
        std::sync::atomic::AtomicU8::new(stage as u8)
    }

    pub(super) fn feedback(&self) -> Option<Box<Feedback>> {
        self.automatic().then(Box::default)
    }
}

#[cfg(test)]
mod tests;
