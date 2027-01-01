//! Feedback for a reentrant async singleton with a dynamic admission window.
//! Measure handler residence and time spent inside poll. Neither waiting
//! for admission nor executing the caller is part of a sample. No worker,
//! timer, or service instance is created by this controller.
use super::{Permit, ServicePool, ServiceSchedule, State, WakeBatch};
use crate::ServiceKey;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

// Sampling the same number of recent groups at every retry prevents a
// longer backoff from biasing the reference toward rare fast responses.
const MIN_COOLDOWN: u8 = 4;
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

impl Stage {
    fn poll_limit(self) -> Duration {
        match self {
            Self::Clock | Self::Cold => MAX_CLOCK_POLL,
            _ => MAX_LIGHT_POLL,
        }
    }

    // The ordinary doubling is already included. Each additional window
    // requires another resident working set of visible memory headroom.
    fn doublings(self, repeat: bool) -> u32 {
        match self {
            Self::Stopped | Self::Cold => 1,
            Self::FirstPoll if repeat => 3,
            Self::FirstPoll => 2,
            Self::Clock => 6,
        }
    }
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

impl Cold {
    fn record(
        &mut self,
        key: ServiceKey,
        delay: Duration,
        spent: Duration,
        end: Instant,
        base: usize,
    ) -> bool {
        self.active = self.active.saturating_add(spent);
        self.seen += 1;
        self.key == key
            && (MAX_CLOCK_POLL * 32..=MAX_IDLE).contains(&delay)
            && delay.abs_diff(self.delay) <= self.delay / 4
            // A single thread start or preemption can cost more than
            // 128 us. Keep a cumulative CPU budget even on noisy hosts.
            && spent <= (self.delay / 8).min(Duration::from_millis(1))
            && self.active.as_micros() <= 512 + self.seen as u128 * MAX_LIGHT_POLL.as_micros()
            && end.saturating_duration_since(self.started) < self.delay
            && self.started.elapsed() < self.delay
            && self.active.as_nanos() <= self.delay.as_nanos() * base as u128
    }

    // The first sample can fund up to 256 CPU groups. At each full
    // checkpoint recheck the entire footprint, then at most double.
    fn target(&mut self, base: usize, width: usize, room: u64) -> usize {
        self.ceiling = self.ceiling.min(affordable(base, room));
        let step = if width == base { FIRST_COLD_GROUPS } else { 2 };
        self.ceiling.min(width.saturating_mul(step))
    }
}

// One working set per additional CPU-sized group, including partial groups.
fn affordable(base: usize, room: u64) -> usize {
    usize::try_from(room)
        .unwrap_or(usize::MAX)
        .saturating_add(1)
        .saturating_mul(base)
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

impl Ramp {
    fn new(target: usize, mean: u128, end: Instant, key: Option<ServiceKey>, stage: Stage) -> Self {
        Self {
            key,
            stage,
            target,
            staged: 0,
            interruptions: 0,
            peak: 0,
            matched: 0,
            missed: 0,
            completed_clocks: 0,
            delayed_polls: 0,
            unsuitable_reply: false,
            mean,
            end,
        }
    }

    fn record(
        &mut self,
        running: usize,
        elapsed: u128,
        active: u128,
        end: Instant,
        poll: PollProfile,
    ) {
        self.peak = self.peak.max(running);
        self.end = end;
        let matches = match self.stage {
            Stage::Clock => poll.uses_clock() && active <= elapsed / 32,
            _ => poll == PollProfile::Light && active <= elapsed / 128,
        };
        if matches && elapsed.abs_diff(self.mean) <= self.mean / 4 {
            self.matched = self.matched.saturating_add(1);
        } else {
            self.missed = self.missed.saturating_add(1);
            self.unsuitable_reply |=
                !matches || elapsed < self.mean || elapsed >= self.mean.saturating_mul(2);
        }
        if let PollProfile::SingleClock(micros) | PollProfile::DelayedClock(micros) = poll {
            let expected = u128::from(micros) * 1_000;
            if expected.abs_diff(self.mean) <= self.mean / 4 && active <= expected / 32 {
                self.completed_clocks = self.completed_clocks.saturating_add(1);
                if matches!(poll, PollProfile::DelayedClock(_)) {
                    self.delayed_polls = self.delayed_polls.saturating_add(1);
                }
            }
        }
    }

    fn can_retry_cold(&self, base: usize) -> bool {
        // Recheck at CPU width after a complete clock wave with either
        // bounded reply times or directly observed matching waits.
        let replies = self.matched.saturating_add(self.missed);
        self.stage == Stage::Clock
            && self.key.is_some()
            && replies >= self.peak
            && ((self.matched > base
                && self.matched >= self.peak.div_ceil(2)
                && !self.unsuitable_reply)
                // Every handler completed a single matching clock wait.
                // Late polling can still discard the recorded width.
                // Allow at most one delayed poll per 32 simultaneous
                // handlers. These replies never seed a history or promote
                // a sample. Re-probe from CPU width with fresh memory checks.
                || (self.peak > base
                    && self.completed_clocks == replies
                    && self.delayed_polls <= self.peak / 32))
    }

    fn history(self, base: usize) -> Option<History> {
        // A delayed wake need not discard hundreds of good observations.
        // Count only matching calls, and require a complete wave of replies.
        let width = self.peak.min(self.matched);
        (width > base
            && self.missed <= self.peak / 8
            && self.matched.saturating_add(self.missed) >= self.peak)
            .then_some(History {
                key: self.key?,
                stage: self.stage,
                width,
                mean: self.mean,
                end: self.end,
            })
    }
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

enum Outcome {
    Confirm,
    RollBack,
    Improved,
}

impl Probe {
    // With no throughput gain, mean latency grows in proportion to width.
    // Express the observed slowdown on the same scale, without division by
    // a small change in width or assuming that every probe doubles it.
    fn assess(&self, width: usize, mean: u128, after_backoff: bool) -> Outcome {
        // A slow group immediately before a retry can make a FIFO look
        // faster at twice the width. Only compare with a rate attained
        // at least twice near the end of cooldown, and only on a FIFO-like
        // confirmation. Keep the original mean for pacing later retries.
        let baseline = match &self.retry {
            Some(r) if r.span > mean / 4 => r.reference,
            _ => self.mean,
        };
        let added = width - self.width;
        let serial = baseline.saturating_mul(added as u128);
        let cost = mean
            .saturating_sub(baseline)
            .saturating_mul(self.width as u128);
        // A delayed wake can affect a whole window. Conversely, old calls
        // can make a serial downstream look fast, especially when adding
        // just one credit. Only fast-track a clear gain on a fresh doubling.
        if !self.confirming && (after_backoff || added < self.width || cost > serial / 4) {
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

struct RetrySample {
    reference: u128,
    first: Option<Instant>,
    span: u128,
    previous_lead: u128,
}

impl RetrySample {
    fn record(&mut self, first: bool, end: Instant, elapsed: u128) {
        if first {
            self.first = Some(end);
            self.previous_lead = elapsed;
            return;
        }
        let Some(first_end) = self.first else {
            return;
        };
        // For a saturated FIFO the calls were already in flight at the
        // first completion and finish in start order. Measure how long
        // before that completion each call started. This lead cannot grow.
        if let Some(gap) = end.checked_duration_since(first_end)
            && gap.as_nanos() >= self.span
            && let Some(lead) = elapsed.checked_sub(gap.as_nanos())
            && lead > 0
            && lead <= self.previous_lead
        {
            self.previous_lead = lead;
            self.span = gap.as_nanos();
        } else {
            self.first = None;
            self.span = 0;
        }
    }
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

impl Feedback {
    fn suspicious_reply(&self, elapsed: u128) -> bool {
        matches!(&self.trial, Some(Trial::Growth(p))
            if (p.accelerated || self.faster_veto) && elapsed < p.mean / 8)
    }

    fn back_off(&mut self, probe: &Probe) {
        // For short calls, space out OS memory checks by 8, 16, then 32
        // windows. For slow calls, aim for about 64 ms at the prior rate,
        // keeping at least four windows between probes. This is a sample
        // budget, not a timer or a deadline.
        self.backoff = self.backoff.saturating_mul(2).clamp(8, 32);
        let windows = Duration::from_millis(64).as_nanos() / probe.mean;
        self.cooldown = windows.clamp(u128::from(MIN_COOLDOWN), u128::from(self.backoff)) as u8;
    }

    #[cfg(test)]
    fn propose(
        &mut self,
        current: usize,
        base: usize,
        elapsed: u128,
        active: u128,
        end: Instant,
    ) -> Option<usize> {
        self.sample(current, base, elapsed, active, end, PollProfile::Other)
    }

    fn sample(
        &mut self,
        current: usize,
        base: usize,
        elapsed: u128,
        active: u128,
        end: Instant,
        poll: PollProfile,
    ) -> Option<usize> {
        // A cold renewal keeps the previous trial active while sampling
        // memory. Its first refusal must still retract the staged credits.
        let refusal = self.suspicious_reply(elapsed);
        if self.checking_memory && !(self.ramp.is_some() && refusal) {
            return None;
        }
        if refusal && let Some(Trial::Growth(probe)) = self.trial.take() {
            // Even a rejection can suspend on a dynamic library round trip.
            // After the first retreat, protect ordinary retries too. A wave
            // of refusals otherwise looks like a sudden throughput gain.
            self.completed = 0;
            self.elapsed = 0;
            self.active = 0;
            self.light_samples = 0;
            self.clock_samples = 0;
            self.stage = Stage::Stopped;
            self.faster_veto = true;
            self.refused_at = Some(current);
            // A first refusal can arrive after many other handlers reached
            // the clock. Keep at most half the window, and never count the
            // speculative starting slots as evidence of progress.
            let keep = self
                .ramp
                .take()
                .filter(|r| r.stage == Stage::Clock && r.matched == 0 && r.missed == 1)
                .map_or(0, |r| r.staged.min(current / 2));
            self.back_off(&probe);
            return Some(probe.width.max(keep));
        }
        self.completed += 1;
        if self.completed == 1 {
            self.shortest = elapsed;
            self.longest = elapsed;
        } else {
            self.shortest = self.shortest.min(elapsed);
            self.longest = self.longest.max(elapsed);
        }
        self.clock_samples += usize::from(poll.uses_clock());
        self.light_samples += usize::from(poll == PollProfile::Light);
        if let Some(Trial::Growth(probe)) = &mut self.trial
            && probe.confirming
            && let Some(retry) = &mut probe.retry
        {
            retry.record(self.completed == 1, end, elapsed);
        }
        self.elapsed = self.elapsed.saturating_add(elapsed.max(1));
        self.active = self.active.saturating_add(active.max(1));
        // One sample per current credit before changing the window.
        if self.completed < current {
            return None;
        }
        self.completed = 0;
        let elapsed = std::mem::take(&mut self.elapsed);
        let active = std::mem::take(&mut self.active);
        // Require every handler to suspend and the group to have similar
        // residence times. A short poll by itself can be a downstream wait.
        let consistent = self.longest - self.shortest <= self.shortest / 4;
        let clock = std::mem::take(&mut self.clock_samples) == current
            && consistent
            && active <= elapsed / 32;
        let light = std::mem::take(&mut self.light_samples) == current
            && consistent
            && active <= elapsed / 128;
        self.stage = Stage::Stopped;
        self.repeat_growth = false;
        let ramp = self.ramp.take();
        if self.memory_limited {
            // Nested waits may have prevented the last contraction.
            return (current > base).then_some(base);
        }
        let estimate =
            (elapsed.saturating_mul(base as u128) / active).min(usize::MAX as u128) as usize;
        let (probe, history) = match self.trial.take() {
            Some(Trial::Growth(probe)) if probe.width < current => (Some(probe), None),
            Some(Trial::Cooldown { fastest, second }) => (None, Some((fastest, second))),
            _ => (None, None),
        };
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
        let mut stable = current == base && self.backoff == 0;
        if let Some(mut probe) = probe {
            // A queue in front of the clock can improve throughput while
            // still stranding part of the wave. Keep the calls that matched
            // the reference latency, then let ordinary retries recheck it.
            if let Some(ramp) = ramp
                && ramp.stage == Stage::Clock
                && (probe.width..current).contains(&ramp.matched)
                && !consistent
                && (mean.saturating_sub(probe.mean) > probe.mean / 4
                    || (ramp.missed >= current.div_ceil(10)
                        && self.longest.saturating_sub(probe.mean) > probe.mean / 2))
            {
                self.back_off(&probe);
                self.faster_veto = true;
                return Some(ramp.matched);
            }
            match probe.assess(current, mean, self.backoff != 0) {
                Outcome::Confirm => {
                    if probe.width.checked_mul(2) != Some(current) {
                        probe.retry = None;
                    }
                    probe.confirming = true;
                    self.trial = Some(Trial::Growth(probe));
                    return None;
                }
                Outcome::RollBack => {
                    self.back_off(&probe);
                    return Some(probe.width);
                }
                Outcome::Improved => {
                    if self.refused_at.is_some_and(|limit| current >= limit) {
                        self.refused_at = None;
                    }
                    self.repeat_growth = probe.accelerated;
                    stable = !probe.confirming
                        && self.backoff == 0
                        && current >= probe.width.saturating_mul(2)
                        && mean.abs_diff(probe.mean) <= probe.mean / 8;
                    if light && !self.faster_veto && stable {
                        self.stage = Stage::FirstPoll;
                    }
                    self.backoff = 0;
                }
            }
        }
        if self.cooldown > 0 {
            self.cooldown -= 1;
            // One quick request can dominate a group of one or two.
            // Use the lower median of the last four larger groups. Ties
            // count separately, but one fast group alone cannot set it.
            if current < 3 || self.cooldown >= MIN_COOLDOWN {
                return None;
            }
            let (fastest, second) = match history {
                Some((fastest, second)) => (fastest.min(mean), second.min(fastest.max(mean))),
                None if self.cooldown + 1 == MIN_COOLDOWN => (mean, u128::MAX),
                // A contraction interrupted the four groups.
                None => return None,
            };
            self.trial = Some(Trial::Cooldown { fastest, second });
            return None;
        }
        if estimate == current {
            return None;
        }
        let retry = match history {
            Some((_, second)) if second < mean => Some(RetrySample {
                reference: second,
                first: None,
                span: 0,
                previous_lead: 0,
            }),
            _ => None,
        };
        if clock && stable && !self.faster_veto {
            self.stage = Stage::Clock;
        }
        self.trial = Some(Trial::Growth(Probe {
            width: current,
            mean,
            confirming: false,
            accelerated: self.stage == Stage::Clock,
            retry,
        }));
        Some(estimate)
    }

    fn retry_target(&self, current: usize, target: usize) -> usize {
        // Reapproach a suspected refusal boundary normally, then
        // cross it by one. A successful confirmation lifts the guard.
        self.refused_at.map_or(target, |limit| {
            target.min((limit - 1).max(current.saturating_add(1)))
        })
    }
}

// Manual budgets and non-reentrant services skip timing entirely. Borrow the
// existing service or guarded listener future. An aborted future never supplies a sample.
impl Permit<'_> {
    pub(crate) fn run<T>(
        permit: Option<&Self>,
        key: Option<&ServiceKey>,
        mut work: impl std::future::Future<Output = T> + Unpin,
    ) -> impl std::future::Future<Output = T> {
        let permit =
            permit.filter(|p| matches!(p.inline.credit, crate::scheduling::Credit::Adaptive));
        let mut started = None;
        let mut active = Duration::ZERO;
        let mut longest_poll = Duration::ZERO;
        let mut suspended = false;
        let mut timed = false;
        let mut staged = false;
        let mut cold = false;
        let mut single_clock = 0;
        std::future::poll_fn(move |cx| {
            let Some(permit) = permit else {
                return std::pin::Pin::new(&mut work).poll(cx);
            };
            let key = key.copied();
            let begin = Instant::now();
            let start = *started.get_or_insert(begin);
            let answer = std::pin::Pin::new(&mut work).poll(cx);
            let end = Instant::now();
            let spent = end.saturating_duration_since(begin);
            active = active.saturating_add(spent);
            longest_poll = longest_poll.max(spent);
            if answer.is_pending() {
                use crate::scheduling::DispatchSlot;
                let clock = !timed && permit.inline.clock_waits.load(Relaxed) != 0;
                let micros = if clock || cold || single_clock != 0 {
                    permit.inline.clock_micros.load(Relaxed)
                } else {
                    0
                };
                if !suspended && (1..DispatchSlot::CLOCK_FINISHED).contains(&micros) {
                    single_clock = micros;
                } else if single_clock != micros {
                    single_clock = 0;
                }
                if cold && micros >= DispatchSlot::CLOCK_FINISHED {
                    // A losing timer branch must not fund another admission.
                    if permit.pool.ramping.load(Relaxed) == Stage::Cold as u8 {
                        let _guard = permit.pool.state.lock().expect("service queue");
                        permit.pool.stop_cold();
                    }
                    cold = false;
                }
                if !staged && (!suspended || clock) {
                    let hint = permit.pool.ramping.load(Relaxed);
                    if clock && hint == Stage::Cold as u8 {
                        cold = true;
                        permit.pool.cold_wait(
                            key,
                            Duration::from_micros(micros.into()),
                            active,
                            end,
                        );
                        staged = true;
                    } else if clock && hint == Stage::Clock as u8 {
                        permit.pool.stage(Stage::Clock, longest_poll, end, key);
                        staged = true;
                    } else if !suspended && hint == Stage::FirstPoll as u8 {
                        permit.pool.stage(Stage::FirstPoll, spent, end, key);
                        staged = true;
                    }
                }
                timed |= clock;
                suspended = true;
                return answer;
            }
            let elapsed = end.saturating_duration_since(start);
            permit.pool.observe(
                key,
                elapsed.as_nanos(),
                active.as_nanos(),
                end,
                if !suspended {
                    PollProfile::Ready
                } else if timed
                    && single_clock != 0
                    && permit.inline.clock_micros.load(Relaxed)
                        == crate::scheduling::DispatchSlot::CLOCK_FINISHED
                {
                    if longest_poll <= MAX_CLOCK_POLL {
                        PollProfile::SingleClock(single_clock)
                    } else if longest_poll <= Duration::from_millis(1) {
                        PollProfile::DelayedClock(single_clock)
                    } else {
                        PollProfile::Other
                    }
                } else if timed && longest_poll <= MAX_CLOCK_POLL {
                    PollProfile::Clock
                } else if longest_poll <= MAX_LIGHT_POLL {
                    PollProfile::Light
                } else {
                    PollProfile::Other
                },
            );
            answer
        })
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
