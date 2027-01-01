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
mod tests {
    use super::*;
    use crate::scheduling::WindowPolicy;

    const KEY: ServiceKey = ServiceKey::unnamed(crate::ServiceId {
        name: "io",
        major: 1,
    });

    fn cold_pool() -> std::sync::Arc<ServicePool> {
        ServicePool::new(ServiceSchedule {
            max_in_flight: 2,
            per_replica: 10,
            window: WindowPolicy::Automatic,
            backpressure: true,
            ..ServiceSchedule::default()
        })
    }

    #[test]
    fn a_discarded_clock_cannot_help_another_call_start_a_cold_probe() {
        use std::task::{Context, Poll, Waker};
        let pool = cold_pool();
        let a = pool.try_enter().unwrap();
        let _b = pool.try_enter().unwrap();
        a.inline.clock_waits.store(1, Relaxed);
        a.inline.clock_micros.store(10_000, Relaxed);
        let mut task = std::pin::pin!(Permit::run(
            Some(&a),
            Some(&KEY),
            std::future::poll_fn(|_| Poll::<()>::Pending)
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(std::future::Future::poll(task.as_mut(), &mut cx).is_pending());
        assert_eq!(pool.ramping.load(Relaxed), Stage::Cold as u8);
        a.inline.clock_micros.store(u32::MAX, Relaxed);
        a.inline.clock_waits.store(0, Relaxed);
        assert!(std::future::Future::poll(task.as_mut(), &mut cx).is_pending());
        assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
        assert_eq!(pool.load().concurrency_limit, 2);
    }

    #[test]
    fn a_retry_crosses_the_last_refusal_by_one_until_confirmed() {
        let mut c = Feedback {
            faster_veto: true,
            refused_at: Some(33),
            ..Feedback::default()
        };
        assert_eq!(c.retry_target(8, 16), 16);
        assert_eq!(c.retry_target(24, 48), 32);
        assert_eq!(c.retry_target(32, 64), 33);
        assert_eq!(c.retry_target(32, 8), 8);
        assert_eq!(round(&mut c, 32, 10_000_000, 5000), Some(4000));
        assert_eq!(round(&mut c, 33, 10_000_000, 5000), None);
        assert_eq!(round(&mut c, 33, 10_000_000, 5000), Some(4000));
        assert!(c.refused_at.is_none());
    }

    #[test]
    fn cold_waits_need_every_initial_slot_then_add_one_until_the_first_reply() {
        let pool = cold_pool();
        let now = Instant::now();
        let delay = Duration::from_millis(200);
        let vote = || pool.try_cold(Some(KEY), delay, Duration::from_micros(3), now, || 50);
        let a = pool.try_enter().unwrap();
        vote();
        assert_eq!(pool.load().concurrency_limit, 2);
        let b = pool.try_enter().unwrap();
        vote();
        assert_eq!(pool.load().concurrency_limit, 3);
        let c = pool.try_enter().unwrap();
        vote();
        assert_eq!(pool.load().concurrency_limit, 4);
        let d = pool.try_enter().unwrap();
        pool.observe(
            Some(KEY),
            delay.as_nanos(),
            3000,
            now + delay,
            PollProfile::Clock,
        );
        vote();
        assert_eq!(pool.load().concurrency_limit, 4);
        drop((a, b, c, d));
        assert_eq!(pool.load().concurrency_limit, 2);
        assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
    }

    #[test]
    fn a_saturated_cold_checkpoint_rechecks_room_before_one_more_admission() {
        const BASE: usize = 4;
        const CHECKPOINT: usize = BASE * 256;
        use WindowPolicy::{Automatic, Bounded};
        for (window, maximum, room, expected) in [
            (Automatic, usize::MAX, u64::MAX, CHECKPOINT),
            (Automatic, 4097, u64::MAX, CHECKPOINT),
            (Bounded, 4097, u64::MAX, 4097),
            (Bounded, usize::MAX, 256, 1028),
            (Bounded, 1025, u64::MAX, 1025),
            (Bounded, usize::MAX, 255, 1024),
            (Bounded, usize::MAX, 0, 1024),
            (Bounded, 1024, u64::MAX, 1024),
        ] {
            let pool = ServicePool::new(ServiceSchedule {
                max_in_flight: BASE,
                per_replica: maximum,
                window,
                backpressure: true,
                ..ServiceSchedule::default()
            });
            let mut live = Vec::new();
            let delay = Duration::from_millis(200);
            let now = Instant::now();
            let mut checks = Vec::new();
            for width in 1..=expected {
                live.push(pool.try_enter().unwrap());
                pool.try_cold(Some(KEY), delay, Duration::from_micros(1), now, || {
                    checks.push(width);
                    if width == BASE { u64::MAX } else { room }
                });
                assert_eq!(
                    pool.load().concurrency_limit,
                    (width + 1).clamp(BASE, expected)
                );
            }
            let mut expected_checks = vec![BASE];
            let mut width = CHECKPOINT;
            while window == Bounded && width < maximum && width <= expected {
                expected_checks.push(width);
                width *= 2;
            }
            assert_eq!(checks, expected_checks);
            assert!(pool.try_enter().is_err());
            assert_eq!(pool.load().peak_running, expected);
            drop(live);
            assert_eq!(pool.load().concurrency_limit, BASE);
            assert_eq!(pool.load().running, 0);
        }
    }

    #[test]
    fn adaptive_admission_never_exceeds_either_declared_limit() {
        use crate::{ChannelLimits, Concurrency, QueueLimits, Scheduling};
        use std::num::NonZeroUsize;
        let cpu = std::thread::available_parallelism()
            .unwrap_or(NonZeroUsize::MIN)
            .get();
        for (product, provider) in [(cpu + 1, cpu + 3), (cpu + 3, cpu + 2)] {
            let limits = ChannelLimits::new(NonZeroUsize::new(product).unwrap(), QueueLimits::NONE)
                .with_adaptive_admission()
                .unwrap();
            let mut schedule = Scheduling {
                concurrency: Concurrency::Limited(NonZeroUsize::new(provider).unwrap()),
                ..Scheduling::SINGLE
            }
            .resolve(Some(limits))
            .unwrap();
            schedule.backpressure = true;
            assert_eq!(schedule.window, WindowPolicy::Bounded);
            let pool = ServicePool::new(schedule);
            let mut live = Vec::new();
            let now = Instant::now();
            for _ in 0..product.min(provider) {
                live.push(pool.try_enter().unwrap());
                pool.try_cold(
                    Some(KEY),
                    Duration::from_millis(200),
                    Duration::ZERO,
                    now,
                    || u64::MAX,
                );
            }
            assert!(pool.try_enter().is_err());
            assert_eq!(pool.load().concurrency_limit, product.min(provider));
            drop(live);
            assert_eq!(pool.load().concurrency_limit, cpu);
        }
    }

    #[test]
    fn a_cold_recheck_cannot_override_a_cancellation_reply_or_refusal() {
        for (interrupt, expected) in [("cancel", 256), ("reply", 256), ("refusal", 128)] {
            let pool = ServicePool::new(ServiceSchedule {
                max_in_flight: 1,
                per_replica: 1024,
                window: WindowPolicy::Bounded,
                ..ServiceSchedule::default()
            });
            let mut live = Vec::new();
            let delay = Duration::from_millis(200);
            let now = Instant::now();
            for width in 1..=256 {
                live.push(pool.try_enter().unwrap());
                pool.try_cold(Some(KEY), delay, Duration::from_micros(2), now, || {
                    if width == 256 {
                        // Simulate another task during the unlocked sample.
                        match interrupt {
                            "cancel" => drop(live.pop().unwrap()),
                            "reply" => pool.observe(
                                Some(KEY),
                                delay.as_nanos(),
                                1000,
                                now + delay,
                                PollProfile::Clock,
                            ),
                            _ => pool.observe(Some(KEY), 1000, 500, now, PollProfile::Ready),
                        }
                    }
                    1024
                });
            }
            assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
            assert_eq!(pool.load().concurrency_limit, expected, "{interrupt}");
            assert_eq!(pool.load().running, live.len());
            if interrupt != "cancel" {
                assert!(pool.try_enter().is_err());
            }
            drop(live);
            assert_eq!(pool.load().concurrency_limit, 1);
        }
    }

    #[test]
    fn cold_checks_can_only_tighten_the_resource_ceiling() {
        let mut cold = Cold {
            key: KEY,
            delay: Duration::from_millis(100),
            started: Instant::now(),
            active: Duration::ZERO,
            seen: 0,
            ceiling: usize::MAX,
        };
        assert_eq!(cold.target(4, 4, 1023), 1024);
        assert_eq!(cold.target(4, 1024, 600), 2048);
        assert_eq!(cold.target(4, 2048, u64::MAX), 2404);
    }

    #[test]
    fn cold_evidence_must_match_and_stay_within_cost_and_resource_limits() {
        assert_eq!(affordable(4, 0), 4);
        assert_eq!(affordable(4, 2), 12);
        assert_eq!(affordable(usize::MAX, u64::MAX), usize::MAX);
        let now = Instant::now();
        let delay = Duration::from_millis(10);
        for (key, wait, poll, age, room) in [
            (None, 10, 5, 0, 100),
            (Some(ServiceKey::named(KEY.service, "other")), 10, 5, 0, 100),
            (Some(KEY), 0, 5, 0, 100),
            (Some(KEY), 4, 5, 0, 100),
            (Some(KEY), 13, 5, 0, 100),
            (Some(KEY), 10, 1200, 0, 100),
            (Some(KEY), 10, 5, 10, 100),
            (Some(KEY), 10, 5, 0, 0),
        ] {
            let pool = cold_pool();
            let _a = pool.try_enter().unwrap();
            let _b = pool.try_enter().unwrap();
            pool.try_cold(Some(KEY), delay, Duration::ZERO, now, || {
                panic!("one wait is insufficient")
            });
            pool.try_cold(
                key,
                Duration::from_millis(wait),
                Duration::from_micros(poll),
                now + Duration::from_millis(age),
                || room,
            );
            assert_eq!(pool.load().concurrency_limit, 2);
            assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
        }
    }

    #[test]
    fn only_one_cold_probe_can_check_memory_and_install_a_ramp() {
        let pool = cold_pool();
        let _a = pool.try_enter().unwrap();
        let _b = pool.try_enter().unwrap();
        let now = Instant::now();
        let delay = Duration::from_millis(200);
        pool.try_cold(Some(KEY), delay, Duration::ZERO, now, || unreachable!());
        pool.try_cold(Some(KEY), delay, Duration::ZERO, now, || {
            // Exercise the unlocked interval without relying on thread timing.
            pool.try_cold(Some(KEY), delay, Duration::ZERO, now, || {
                panic!("duplicate memory probe")
            });
            assert_eq!(pool.load().concurrency_limit, 2);
            1
        });
        assert_eq!(pool.load().concurrency_limit, 3);
        let state = pool.state.lock().unwrap();
        let control = state.feedback.as_ref().unwrap();
        assert!(!control.checking_memory);
        let ramp = control.ramp.as_ref().unwrap();
        assert_eq!((ramp.target, ramp.staged), (4, 1));
    }

    #[test]
    fn cancellation_during_the_memory_check_disarms_the_cold_probe() {
        let pool = cold_pool();
        let a = pool.try_enter().unwrap();
        let _b = pool.try_enter().unwrap();
        let now = Instant::now();
        let delay = Duration::from_millis(10);
        pool.try_cold(Some(KEY), delay, Duration::ZERO, now, || unreachable!());
        pool.try_cold(Some(KEY), delay, Duration::ZERO, now, || {
            drop(a);
            256
        });
        assert_eq!(pool.load().concurrency_limit, 2);
        assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
        assert!(
            !pool
                .state
                .lock()
                .unwrap()
                .feedback
                .as_ref()
                .unwrap()
                .checking_memory
        );
    }

    #[test]
    fn a_clock_probe_requires_a_full_stable_wave_and_retreats_on_quick_replies() {
        let now = Instant::now();
        for (last, elapsed, active, stage) in [
            (PollProfile::Clock, 10_000_000, 5_000, Stage::Clock),
            (PollProfile::Light, 10_000_000, 5_000, Stage::Stopped),
            (PollProfile::Clock, 20_000_000, 5_000, Stage::Stopped),
            (PollProfile::Clock, 10_000_000, 900_000, Stage::Stopped),
        ] {
            let mut c = Feedback::default();
            assert_eq!(
                c.sample(2, 2, 10_000_000, 5_000, now, PollProfile::Clock),
                None
            );
            assert_eq!(c.stage, Stage::Stopped);
            c.sample(2, 2, elapsed, active, now, last);
            assert_eq!(c.stage, stage);
            if stage == Stage::Clock {
                // Even if memory only allowed an ordinary doubling.
                assert_eq!(c.sample(4, 2, 1000, 100, now, PollProfile::Light), Some(2));
                assert!(c.faster_veto);
            }
        }
    }

    #[test]
    fn first_refusal_never_keeps_more_than_half_or_the_observed_clock_progress() {
        let now = Instant::now();
        for (width, staged, expected) in [(9, 1, 4), (14, 6, 6), (24, 16, 12)] {
            let mut c = Feedback::default();
            for _ in 0..4 {
                c.sample(4, 4, 10_000_000, 5000, now, PollProfile::Clock);
            }
            let mut ramp = Ramp::new(256, 10_000_000, now, Some(KEY), Stage::Clock);
            ramp.staged = staged;
            ramp.record(width, 1000, 100, now, PollProfile::Light);
            c.ramp = Some(ramp);
            assert_eq!(
                c.sample(width, 4, 1000, 100, now, PollProfile::Light),
                Some(expected)
            );
            assert!(c.faster_veto && c.cooldown > 0);
        }
    }

    #[test]
    fn a_silent_queue_reuses_only_the_part_that_kept_up() {
        for width in [9, 12] {
            let mut c = Feedback::default();
            let now = Instant::now();
            for _ in 0..4 {
                c.sample(4, 4, 10_000_000, 5000, now, PollProfile::Clock);
            }
            c.ramp = Some(Ramp::new(256, 10_000_000, now, Some(KEY), Stage::Clock));
            for i in 0..width {
                let elapsed = if i < 8 { 10_000_000 } else { 20_000_000 };
                c.ramp
                    .as_mut()
                    .unwrap()
                    .record(width, elapsed, 5000, now, PollProfile::Clock);
                let proposal = c.sample(width, 4, elapsed, 5000, now, PollProfile::Clock);
                assert_eq!(proposal, (i + 1 == width).then_some(8));
            }
            assert!(c.cooldown > 0);
            assert!(c.ramp.is_none());
            while c.cooldown > 0 {
                assert_eq!(round(&mut c, 8, 10_000_000, 5000), None);
            }
            assert!(round(&mut c, 8, 10_000_000, 5000).unwrap() >= 16);
            assert_eq!(c.sample(16, 4, 1000, 100, now, PollProfile::Light), Some(8));
        }
    }

    #[test]
    fn an_owner_handoff_cannot_spend_a_clock_credit() {
        let pool = staged_pool(Stage::Clock);
        let a = pool.try_enter().unwrap();
        pool.stage(Stage::FirstPoll, Duration::ZERO, Instant::now(), Some(KEY));
        assert_eq!(pool.load().concurrency_limit, 1);
        pool.stage(Stage::Clock, Duration::ZERO, Instant::now(), Some(KEY));
        let b = pool.try_enter().unwrap();
        pool.observe(
            Some(KEY),
            10_000_000,
            1000,
            Instant::now(),
            PollProfile::Clock,
        );
        drop(a);
        pool.observe(
            Some(KEY),
            10_000_000,
            1000,
            Instant::now(),
            PollProfile::Clock,
        );
        drop(b);
        let _next = pool.try_enter().unwrap();
        assert_eq!(pool.ramping.load(Relaxed), Stage::Clock as u8);
        pool.stage(Stage::FirstPoll, Duration::ZERO, Instant::now(), Some(KEY));
        assert_eq!(pool.load().concurrency_limit, 1);
    }

    fn staged_pool(stage: Stage) -> std::sync::Arc<ServicePool> {
        let pool = ServicePool::new(ServiceSchedule {
            max_in_flight: 1,
            per_replica: 4,
            window: WindowPolicy::Automatic,
            backpressure: true,
            ..ServiceSchedule::default()
        });
        pool.state.lock().unwrap().feedback.as_mut().unwrap().ramp =
            Some(Ramp::new(4, 10_000_000, Instant::now(), Some(KEY), stage));
        pool.ramping.store(stage as u8, Relaxed);
        pool
    }

    #[test]
    fn staging_needs_full_occupancy_and_stops_on_the_first_completion() {
        let pool = staged_pool(Stage::FirstPoll);
        let step = || pool.stage(Stage::FirstPoll, Duration::ZERO, Instant::now(), Some(KEY));
        let a = pool.try_enter().unwrap();
        step();
        assert_eq!(pool.load().concurrency_limit, 2);
        step();
        assert_eq!(pool.load().concurrency_limit, 2);
        let b = pool.try_enter().unwrap();
        pool.observe(
            Some(KEY),
            10_000_000,
            1000,
            Instant::now(),
            PollProfile::Light,
        );
        // A first poll read the hint before observe(), then waited for the lock.
        step();
        assert_eq!(pool.load().concurrency_limit, 2);
        drop(a);
        drop(b);
        assert_eq!(pool.load().concurrency_limit, 1);
        assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8); // cancelled before enough evidence
    }

    #[test]
    fn only_matching_light_completions_can_seed_the_next_burst() {
        for (key, elapsed, active, expected) in [
            (Some(KEY), 10_000_000, 1000, true),
            (Some(KEY), 10_000_000, 500_000, false),
            (Some(KEY), 20_000_000, 1000, false),
            (None, 10_000_000, 1000, false),
        ] {
            let pool = staged_pool(Stage::FirstPoll);
            let a = pool.try_enter().unwrap();
            pool.stage(Stage::FirstPoll, Duration::ZERO, Instant::now(), Some(KEY));
            let b = pool.try_enter().unwrap();
            pool.observe(
                Some(KEY),
                10_000_000,
                1000,
                Instant::now(),
                PollProfile::Light,
            );
            drop(a);
            pool.observe(key, elapsed, active, Instant::now(), PollProfile::Light);
            drop(b);
            let state = pool.state.lock().unwrap();
            assert_eq!(state.window, 1);
            let history = state.feedback.as_ref().unwrap().history.as_ref();
            assert_eq!(history.map(|h| h.width), expected.then_some(2));
        }
    }

    #[test]
    fn history_counts_only_the_stable_part_of_a_complete_wave() {
        let now = Instant::now();
        for (completed, misses, expected) in
            [(7, 0, None), (8, 0, Some(8)), (8, 1, Some(7)), (8, 2, None)]
        {
            let mut ramp = Ramp::new(16, 1_000_000, now, Some(KEY), Stage::FirstPoll);
            for i in 0..completed {
                let elapsed = if i < misses { 2_000_000 } else { 1_000_000 };
                ramp.record(8 - i, elapsed, 1000, now, PollProfile::Light);
            }
            assert_eq!(ramp.history(2).map(|h| h.width), expected);
        }
    }

    #[test]
    fn cold_retry_requires_more_matching_clock_replies_than_the_initial_width() {
        let now = Instant::now();
        let mean = 10_000_000;
        let base = 8;
        for (peak, matched, retry) in [(9, 5, false), (9, 8, false), (11, 8, false), (11, 9, true)]
        {
            let mut ramp = Ramp::new(16, mean, now, Some(KEY), Stage::Clock);
            for i in 0..peak {
                let elapsed = if i < matched { mean } else { 3 * mean / 2 };
                ramp.record(peak - i, elapsed, 1000, now, PollProfile::Clock);
            }
            assert_eq!(
                ramp.can_retry_cold(base),
                retry,
                "peak={peak}, matched={matched}"
            );
            assert!(ramp.history(base).is_none());
        }
    }

    #[test]
    fn late_clock_replies_retry_from_cpu_width_without_reusing_history() {
        let pool = cold_pool();
        let now = Instant::now();
        let mean = 10_000_000;
        for (late, count, poll, veto, expected) in [
            (5 * mean / 4 + 1, 8, PollProfile::Clock, false, Stage::Cold),
            (mean / 2, 8, PollProfile::Clock, false, Stage::Stopped),
            (2 * mean, 8, PollProfile::Clock, false, Stage::Stopped),
            (3 * mean / 2, 7, PollProfile::Clock, false, Stage::Stopped),
            (3 * mean / 2, 8, PollProfile::Other, false, Stage::Stopped),
            (3 * mean / 2, 8, PollProfile::Clock, true, Stage::Stopped),
        ] {
            let mut ramp = Ramp::new(10, mean, now, Some(KEY), Stage::Clock);
            for index in 0..count {
                let (elapsed, poll) = if index < 4 {
                    (mean, PollProfile::Clock)
                } else {
                    (late, poll)
                };
                ramp.record(8 - index, elapsed, 1000, now, poll);
            }
            let mut feedback = Feedback {
                ramp: Some(ramp),
                faster_veto: veto,
                ..Feedback::default()
            };
            pool.reset_feedback(&mut feedback);
            assert!(feedback.history.is_none());
            assert!(feedback.ramp.is_none());
            assert_eq!(pool.ramping.load(Relaxed), expected as u8);
            assert_eq!(pool.load().concurrency_limit, 2);
        }
    }

    #[test]
    fn a_clock_wave_delayed_after_the_wait_can_retry_when_every_wait_is_known() {
        let pool = cold_pool();
        let now = Instant::now();
        for (count, last, active, expected) in [
            (8, PollProfile::SingleClock(10_000), 1_000, Stage::Cold),
            (7, PollProfile::SingleClock(10_000), 1_000, Stage::Stopped),
            (8, PollProfile::Clock, 1_000, Stage::Stopped),
            (8, PollProfile::SingleClock(19_000), 1_000, Stage::Stopped),
            (8, PollProfile::SingleClock(10_000), 400_000, Stage::Stopped),
        ] {
            let mut ramp = Ramp::new(10, 10_000_000, now, Some(KEY), Stage::Clock);
            for index in 0..count {
                let profile = if index == count - 1 {
                    last
                } else {
                    PollProfile::SingleClock(10_000)
                };
                ramp.record(8 - index, 25_000_000, active, now, profile);
            }
            let mut feedback = Feedback {
                ramp: Some(ramp),
                ..Feedback::default()
            };
            pool.reset_feedback(&mut feedback);
            assert_eq!(pool.ramping.load(Relaxed), expected as u8);
            assert!(feedback.history.is_none());
        }
    }

    #[test]
    fn isolated_delayed_clock_polls_can_only_restart_from_cpu_width() {
        let now = Instant::now();
        let mean = 10_000_000;
        for (peak, delayed, active, retry) in [
            (31, 1, 200_000, false),
            (32, 1, 200_000, true),
            (32, 2, 200_000, false),
            (64, 2, 200_000, true),
            (32, 1, 312_501, false),
        ] {
            let mut ramp = Ramp::new(128, mean, now, Some(KEY), Stage::Clock);
            for i in 0..peak {
                let (poll, spent) = if i < delayed {
                    (PollProfile::DelayedClock(10_000), active)
                } else {
                    (PollProfile::SingleClock(10_000), 1000)
                };
                ramp.record(peak - i, 3 * mean, spent, now, poll);
            }
            assert_eq!(ramp.can_retry_cold(4), retry);
            assert!(ramp.history(4).is_none());
        }
        assert!(!PollProfile::DelayedClock(10_000).uses_clock());
    }

    #[test]
    fn a_quick_async_reply_can_retreat_even_when_the_last_waiter_was_admitted() {
        let pool = staged_pool(Stage::FirstPoll);
        let a = pool.try_enter().unwrap();
        let now = Instant::now();
        pool.stage(Stage::FirstPoll, Duration::ZERO, now, Some(KEY));
        let b = pool.try_enter().unwrap();
        {
            let mut state = pool.state.lock().unwrap();
            state.feedback.as_mut().unwrap().trial = Some(Trial::Growth(Probe {
                width: 1,
                mean: 10_000_000,
                confirming: false,
                accelerated: true,
                retry: None,
            }));
        }
        pool.observe(Some(KEY), 80_000, 2_000, now, PollProfile::Light);
        assert_eq!(pool.load().concurrency_limit, 1);
        assert_eq!(pool.load().running, 2);
        drop(a);
        assert!(pool.try_enter().is_err());
        drop(b);
        assert_eq!(pool.load().running, 0);
        assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
    }

    #[test]
    fn stale_slow_or_different_service_starts_cold() {
        for (delay, spent, key) in [
            (
                MAX_IDLE + Duration::from_millis(1),
                Duration::ZERO,
                Some(KEY),
            ),
            (Duration::ZERO, Duration::from_millis(1), Some(KEY)),
            (
                Duration::ZERO,
                Duration::ZERO,
                Some(ServiceKey::named(KEY.service, "other")),
            ),
            (Duration::ZERO, Duration::ZERO, None),
        ] {
            let pool = staged_pool(Stage::FirstPoll);
            let _active = pool.try_enter().unwrap();
            let now = Instant::now();
            {
                let mut state = pool.state.lock().unwrap();
                let c = state.feedback.as_mut().unwrap();
                c.ramp = None;
                c.history = Some(History {
                    key: KEY,
                    stage: Stage::FirstPoll,
                    mean: 10_000_000,
                    width: 4,
                    end: now,
                });
            }
            pool.stage(Stage::FirstPoll, spent, now + delay, key);
            assert_eq!(pool.load().concurrency_limit, 1);
            assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
        }
    }

    // Feed one saturated window of completions without depending on timers,
    // host CPU count or the availability of cgroup metrics.
    fn round(c: &mut Feedback, width: usize, elapsed: u128, active: u128) -> Option<usize> {
        let end = Instant::now();
        for _ in 1..width {
            assert_eq!(c.propose(width, 2, elapsed, active, end), None);
        }
        c.propose(width, 2, elapsed, active, end)
    }

    #[test]
    fn quick_growth_requires_a_completed_expansion_with_consistent_short_polls() {
        let end = Instant::now();
        let initial = 10_000_000;
        for (elapsed, active, light, expected) in [
            (initial, 1_000, true, true),
            (initial, 1_000, false, false),
            (initial, 1_000_000, true, false),
            (initial * 2, 1_000, true, false),
            (initial / 10, 500, false, false),
        ] {
            let mut control = Feedback::default();
            for completed in 1..=4 {
                let proposal = control.sample(4, 4, initial, 1_000, end, PollProfile::Light);
                assert_eq!(proposal, (completed == 4).then_some(40_000));
                assert_eq!(control.stage, Stage::Stopped);
            }
            for completed in 1..=8 {
                let last = completed == 8;
                control.sample(
                    8,
                    4,
                    if last { elapsed } else { initial },
                    if last { active } else { 1_000 },
                    end,
                    if !last || light {
                        PollProfile::Light
                    } else {
                        PollProfile::Other
                    },
                );
                assert_eq!(control.stage == Stage::FirstPoll, last && expected);
            }
        }
    }

    #[test]
    fn a_quick_ready_reply_stops_the_larger_probe_before_a_full_sample() {
        let end = Instant::now();
        let mut control = Feedback::default();
        assert_eq!(round(&mut control, 4, 1_000, 1), Some(2_000));
        let Some(Trial::Growth(probe)) = &mut control.trial else {
            panic!("growth trial")
        };
        probe.accelerated = true;
        assert_eq!(
            control.sample(16, 2, 1_000, 1, end, PollProfile::Light),
            None
        );
        assert_eq!(
            control.sample(16, 2, 60, 60, end, PollProfile::Ready),
            Some(4)
        );
        assert_eq!(control.completed, 0);
        assert!(control.faster_veto);
        assert_eq!(control.stage, Stage::Stopped);
        for _ in 0..8 {
            assert_eq!(round(&mut control, 4, 1_000, 1), None);
        }
        assert_eq!(round(&mut control, 4, 1_000, 1), Some(2_000));
        // A normal retry after cooldown still sees fast overload replies.
        assert_eq!(
            control.sample(8, 2, 60, 1, end, PollProfile::Light),
            Some(4)
        );
    }

    fn retry_after(cooldown: [u128; 8], last: u128) -> Feedback {
        let mut c = Feedback::default();
        assert_eq!(round(&mut c, 3, 100, 10), Some(20));
        assert_eq!(round(&mut c, 6, 200, 10), None);
        assert_eq!(round(&mut c, 6, 200, 10), Some(3));
        for mean in cooldown {
            assert_eq!(round(&mut c, 3, mean, 10), None);
        }
        assert_eq!(round(&mut c, 3, last, 10), Some((last / 5) as usize));
        c
    }

    fn confirm<const W: usize>(c: &mut Feedback, mean: u128, offsets: [u64; W]) -> Option<usize> {
        assert_eq!(round(c, W, mean, 10), None);
        let start = Instant::now() + Duration::from_nanos(1_000);
        let mut next = None;
        for offset in offsets {
            assert_eq!(next, None);
            next = c.propose(W, 2, mean, 10, start + Duration::from_nanos(offset));
        }
        next
    }

    #[test]
    fn a_slow_group_before_a_retry_cannot_inflate_a_serial_queue() {
        // At width three the queue normally takes 100 ns. A 200 ns mean
        // at width six is no gain, even after a much slower group.
        for last in [150, 1000] {
            let mut c = retry_after([100; 8], last);
            assert_eq!(confirm(&mut c, 200, [0, 33, 66, 100, 133, 166]), Some(3));
            // A real change in backend latency on the next attempt
            // must not be judged against the old 100 ns reference.
            for _ in 0..16 {
                assert_eq!(round(&mut c, 3, 300, 10), None);
            }
            assert_eq!(round(&mut c, 3, 300, 10), Some(60));
            assert_eq!(confirm(&mut c, 300, [0, 50, 100, 150, 200, 250]), Some(60));
        }
    }

    #[test]
    fn one_cache_hit_cannot_block_a_gain_from_partial_parallelism() {
        for i in 0..8 {
            let mut history = [150; 8];
            history[i] = 60;
            let mut c = retry_after(history, 150);
            // Six calls in 240 ns beat three calls in 150 ns by 25%.
            assert_eq!(confirm(&mut c, 240, [0, 40, 80, 120, 160, 200]), Some(48));
        }
        let mut c = retry_after([100, 100, 100, 100, 150, 150, 150, 150], 150);
        assert_eq!(confirm(&mut c, 200, [0, 33, 66, 100, 133, 166]), Some(40));
        let mut c = retry_after([150, 150, 150, 150, 100, 150, 100, 150], 150);
        assert_eq!(confirm(&mut c, 200, [0, 33, 66, 100, 133, 166]), Some(3));
    }

    #[test]
    fn small_groups_of_independent_timers_use_the_current_rate() {
        for width in [1, 2] {
            let mut c = Feedback {
                backoff: 8,
                cooldown: 8,
                ..Feedback::default()
            };
            let mut group = |size: usize, elapsed: u128| {
                let start = Instant::now();
                let mut next = None;
                for i in 0..size {
                    assert_eq!(next, None);
                    let end = start + Duration::from_nanos(120 * i as u64);
                    next = c.propose(size, width, elapsed, 10, end);
                }
                next
            };
            for _ in 0..8 {
                assert_eq!(group(width, 100), None);
            }
            assert_eq!(group(width, 300), Some(width * 30));
            assert_eq!(group(width * 2, 400), None);
            assert_eq!(group(width * 2, 400), Some(width * 40));
        }
    }

    #[test]
    fn a_contraction_discards_the_incomplete_history() {
        let mut c = Feedback {
            backoff: 8,
            cooldown: 4,
            ..Feedback::default()
        };
        assert_eq!(round(&mut c, 4, 100, 10), None);
        assert_eq!(round(&mut c, 4, 150, 100), Some(3));
        for _ in 0..3 {
            assert_eq!(round(&mut c, 3, 100, 10), None);
        }
        assert_eq!(round(&mut c, 3, 150, 10), Some(30));
        assert_eq!(confirm(&mut c, 200, [0, 33, 66, 100, 133, 166]), Some(40));
    }

    #[test]
    fn start_and_completion_order_must_both_match_fifo() {
        for (offsets, times) in [
            // Starts out of order, completions in order.
            ([0, 30, 60, 90, 120, 150], [200, 160, 240, 200, 200, 200]),
            // Starts in order, completion timestamps out of order.
            ([0, 80, 70, 100, 130, 160], [200, 210, 190, 200, 200, 200]),
        ] {
            let mut c = retry_after([100; 8], 150);
            assert_eq!(round(&mut c, 6, 200, 10), None);
            let start = Instant::now();
            for (i, elapsed) in times.into_iter().enumerate() {
                let end = start + Duration::from_nanos(offsets[i]);
                let proposal = c.propose(6, 2, elapsed, 10, end);
                assert_eq!(proposal, (i == 5).then_some(40));
            }
        }
    }

    #[test]
    fn partial_or_concurrent_retries_keep_the_recent_rate() {
        for offsets in [
            [0, 10, 20, 30, 40, 50],    // clustered
            [0, 60, 90, 160, 200, 250], // started after the first completion
            [10, 80, 0, 100, 130, 160], // earlier timestamp acquired the lock later
        ] {
            let mut c = retry_after([100; 8], 150);
            assert_eq!(confirm(&mut c, 200, offsets), Some(40));
        }
        let mut c = retry_after([100; 8], 150);
        assert_eq!(confirm(&mut c, 180, [0, 40, 80, 120, 160]), Some(36));
    }

    #[test]
    fn a_slow_probe_recovers_without_draining_the_service() {
        let end = Instant::now();
        for samples in [[500, 100, 100, 100], [900; 4]] {
            let mut c = Feedback::default();
            assert_eq!(round(&mut c, 2, 100, 10), Some(20));
            for elapsed in samples {
                assert_eq!(c.propose(4, 2, elapsed, 10, end), None);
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
        let end = Instant::now();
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
                    assert_eq!(c.propose(width, base, 40, 10, end), None);
                }
                let estimate = c.propose(width, base, 40, 10, end);
                assert_eq!(estimate, proposal);
                width = crate::rules::probe_width(base, width, estimate.unwrap_or(width), maximum);
                assert_eq!(width, expected);
            }
            // A change to synchronous work must remove the speculative
            // capacity even when the downstream no longer suspends us.
            for _ in 1..width {
                assert_eq!(c.propose(width, base, 10, 10, end), None);
            }
            assert_eq!(c.propose(width, base, 10, 10, end), Some(base));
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
        let end = Instant::now();
        let mut c = Feedback::default();
        for _ in 0..2 {
            assert_eq!(c.propose(2, 2, 10, 10, end), None);
        }
        assert_eq!(c.propose(2, 2, 100, 10, end), None);
        assert_eq!(c.propose(2, 2, 100, 10, end), Some(20));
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
                assert_eq!(c.propose(4, 2, elapsed, 10, end), None);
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
        let end = Instant::now();
        let mut c = Feedback::default();
        assert_eq!(c.propose(1, 1, 10, 1, end), Some(10));
        // With only one downstream slot the first call at width two
        // did not have to wait for its peer. Subsequent calls do.
        for elapsed in [10, 20, 20] {
            assert_eq!(c.propose(2, 1, elapsed, 1, end), None);
        }
        assert_eq!(c.propose(2, 1, 20, 1, end), Some(1));
    }

    #[test]
    fn a_partial_probe_at_the_declared_limit_still_checks_steady_state() {
        let end = Instant::now();
        let mut c = Feedback::default();
        let estimate = round(&mut c, 4, 40, 1).unwrap();
        let width = crate::rules::probe_width(2, 4, estimate, 5);
        assert_eq!(width, 5);
        // Only one completion reflects the depth of the new queue.
        for elapsed in [40, 40, 40, 40, 50] {
            assert_eq!(c.propose(width, 2, elapsed, 1, end), None);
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
        let end = Instant::now();
        use super::super::ChannelScope;
        use std::task::{Context, Waker};

        let pool = ServicePool::new(ServiceSchedule {
            per_replica: 8,
            window: WindowPolicy::Automatic,
            backpressure: true,
            ..ServiceSchedule::default()
        });
        let permit = pool.try_enter().unwrap();
        let scope = ChannelScope {
            name: "caller",
            grant: None,
        };
        let wait = Default::default();
        let mut waiting =
            Box::pin(pool.enter(scope, "caller", Default::default(), None, &wait, || Ok(())));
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
        assert_eq!(c.propose(1, 1, 100, 10, end), Some(10));
    }

    #[test]
    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
    fn only_memory_pressure_disables_prefetch_until_drain() {
        let pool = ServicePool::new(ServiceSchedule {
            max_in_flight: 2,
            per_replica: 8,
            window: WindowPolicy::Automatic,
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
