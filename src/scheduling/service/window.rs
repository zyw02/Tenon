//! Feedback for a reentrant async singleton with a dynamic admission window.
//! Measure handler residence and time spent inside poll. Neither waiting
//! for admission nor executing the caller is part of a sample. No worker,
//! timer, or service instance is created by this controller.

mod growth;
mod handoff;
mod observation;

use super::{ServicePool, ServiceSchedule, State};
use crate::ServiceKey;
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
    // Only the first clock wait after a clean drain may change a replay
    // into a fresh clock probe. A reservation ending disarms it too.
    cold_on_expiry: bool,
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
        let veto = control.memory_limited || control.faster_veto || control.backoff != 0;
        let blocked = veto
            || control
                .ramp
                .as_ref()
                .is_some_and(|r| !r.can_retry_cold(self.policy.max_in_flight));
        let history = control
            .ramp
            .take()
            .and_then(|r| r.history(self.policy.max_in_flight));
        let fallback = if blocked { Stage::Stopped } else { Stage::Cold };
        let stage = history.as_ref().map_or(fallback, |h| h.stage);
        self.ramping.store(stage as u8, Relaxed);
        *control = Feedback {
            // A retained wave already passed its complete-wave check.
            // can_retry_cold is for waves that could not retain a width.
            cold_on_expiry: !veto && stage == Stage::Clock,
            history,
            // A fast refusal can end a cold probe before the next burst.
            // Keep the suspected boundary for that burst, not the veto.
            // A clean drain or successful confirmation clears the hint.
            refused_at: control.refused_at.filter(|_| {
                control.faster_veto
                    && self.policy.window == crate::scheduling::WindowPolicy::Automatic
            }),
            ..Feedback::default()
        };
    }

    // Called under the provider lock. A cancellation can precede the
    // first poll and hand off its slot before we notice an expired hint.
    pub(super) fn stop_cold(&self, state: &mut State) {
        let stage = self.ramping.load(Relaxed);
        if stage == Stage::Cold as u8 {
            self.ramping.store(Stage::Stopped as u8, Relaxed);
        } else if stage == Stage::Clock as u8
            && let Some(control) = &mut state.feedback
        {
            control.cold_on_expiry = false;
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
