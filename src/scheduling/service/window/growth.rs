//! Evaluate cold probes, completed waves and retries without accessing the queue.
//! Memory headroom is supplied by the caller after releasing the provider lock.

use std::time::{Duration, Instant};

use super::{
    Cold, FIRST_COLD_GROUPS, Feedback, History, MAX_CLOCK_POLL, MAX_IDLE, MAX_LIGHT_POLL,
    PollProfile, Probe, Ramp, RetrySample, Stage, Trial,
};
use crate::ServiceKey;

#[cfg(test)]
mod tests;

// Sampling the same number of recent groups at every retry prevents a
// longer backoff from biasing the reference toward rare fast responses.
const MIN_COOLDOWN: u8 = 4;

impl Stage {
    pub(super) fn poll_limit(self) -> Duration {
        match self {
            Self::Clock | Self::Cold => MAX_CLOCK_POLL,
            _ => MAX_LIGHT_POLL,
        }
    }

    // The ordinary doubling is already included. Each additional window
    // requires another resident working set of visible memory headroom.
    pub(super) fn doublings(self, repeat: bool) -> u32 {
        match self {
            Self::Stopped | Self::Cold => 1,
            Self::FirstPoll if repeat => 3,
            Self::FirstPoll => 2,
            Self::Clock => 6,
        }
    }
}

impl Cold {
    pub(super) fn record(
        &mut self,
        key: ServiceKey,
        delay: Duration,
        spent: Duration,
        end: Instant,
        base: usize,
    ) -> bool {
        self.active = self.active.saturating_add(spent);
        self.seen += 1;
        // Below 32 clock-poll budgets, require the observed poll to fit
        // the same 1/32 ratio as a completed clock sample. Keep a floor
        // of one light-poll budget even for an almost free suspension.
        let cost = spent.clamp(MAX_LIGHT_POLL, MAX_CLOCK_POLL);
        self.key == key
            && (cost * 32..=MAX_IDLE).contains(&delay)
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
    pub(super) fn target(&mut self, base: usize, width: usize, room: u64) -> usize {
        self.ceiling = self.ceiling.min(affordable(base, room));
        let step = if width == base { FIRST_COLD_GROUPS } else { 2 };
        self.ceiling.min(width.saturating_mul(step))
    }
}

// One working set per additional CPU-sized group, including partial groups.
pub(super) fn affordable(base: usize, room: u64) -> usize {
    usize::try_from(room)
        .unwrap_or(usize::MAX)
        .saturating_add(1)
        .saturating_mul(base)
}

impl Ramp {
    pub(super) fn new(
        target: usize,
        mean: u128,
        end: Instant,
        key: Option<ServiceKey>,
        stage: Stage,
    ) -> Self {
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

    pub(super) fn record(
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

    pub(super) fn can_retry_cold(&self, base: usize) -> bool {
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

    pub(super) fn history(self, base: usize) -> Option<History> {
        // A delayed wake need not discard hundreds of good observations.
        // Count only matching calls, and require a complete wave of replies.
        let width = self.peak.min(self.matched);
        let replies = self.matched.saturating_add(self.missed);
        // Allow more late replies only if every call finished a single
        // matching wait within budget. An early reply, a poll over the
        // clock limit or a delay of 2x or more vetoes this exception.
        // Late calls still count as misses and never fund a wider replay.
        let verified = self.stage == Stage::Clock
            && !self.unsuitable_reply
            && self.completed_clocks == replies
            && self.missed <= self.peak / 2;
        (width > base && (self.missed <= self.peak / 8 || verified) && replies >= self.peak)
            .then_some(History {
                key: self.key?,
                stage: self.stage,
                width,
                mean: self.mean,
                end: self.end,
            })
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

impl Feedback {
    pub(super) fn suspicious_reply(&self, elapsed: u128) -> bool {
        matches!(&self.trial, Some(Trial::Growth(p))
            if (p.accelerated || self.faster_veto || self.refused_at.is_some())
                && elapsed < p.mean / 8)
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
    pub(super) fn propose(
        &mut self,
        current: usize,
        base: usize,
        elapsed: u128,
        active: u128,
        end: Instant,
    ) -> Option<usize> {
        self.sample(current, base, elapsed, active, end, PollProfile::Other)
    }

    pub(super) fn sample(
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

    pub(super) fn retry_target(&self, current: usize, target: usize) -> usize {
        // Reapproach a suspected refusal boundary normally, then
        // cross it by one. A successful confirmation lifts the guard.
        self.refused_at.map_or(target, |limit| {
            target.min((limit - 1).max(current.saturating_add(1)))
        })
    }
}
