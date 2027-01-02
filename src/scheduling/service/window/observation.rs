//! Classify handler polls and feed only live adaptive permits into the window.

use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use super::super::Permit;
use super::{MAX_CLOCK_POLL, MAX_LIGHT_POLL, PollProfile, Stage};
use crate::ServiceKey;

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
                        let mut state = permit.pool.state.lock().expect("service queue");
                        permit.pool.stop_cold(&mut state);
                    }
                    cold = false;
                }
                if !staged && (!suspended || clock) {
                    let hint = permit.pool.ramping.load(Relaxed);
                    if clock && (hint == Stage::Cold as u8 || hint == Stage::Clock as u8) {
                        cold = hint == Stage::Cold as u8
                            || permit.pool.stage(Stage::Clock, longest_poll, end, key);
                        if cold {
                            permit.pool.cold_wait(
                                key,
                                Duration::from_micros(micros.into()),
                                active,
                                end,
                            );
                        }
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
