//! One lazy timer per kernel. The timer never owns the provider or a callback.
use super::{BTreeMap, ScheduleError};
use crate::message::WakeBatch;
use std::future::{Future, poll_fn};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

type Key = (Instant, u64);

#[derive(Default)]
struct State {
    next: u64,
    active: bool,
    timers: BTreeMap<Key, Waker>,
}

#[derive(Default)]
struct Timers {
    changed: Condvar,
    state: Mutex<State>,
}

#[derive(Clone, Default)]
pub(crate) struct Clock(Arc<Timers>);

pub(super) struct Alarm {
    clock: Clock,
    key: Key,
}

impl Clock {
    pub(super) fn arm(&self, deadline: Instant, waker: Waker) -> Result<Alarm, ScheduleError> {
        let mut s = self.0.state.lock().expect("deadline clock");
        s.next = s
            .next
            .checked_add(1)
            .ok_or(ScheduleError::ExecutorUnavailable)?;
        if !s.active {
            let timers = self.0.clone();
            std::thread::Builder::new()
                .name("aios-deadlines".into())
                .spawn(move || timers.drive())
                .map_err(|_| ScheduleError::ExecutorUnavailable)?;
            s.active = true;
        }
        let key = (deadline, s.next);
        s.timers.insert(key, waker);
        if s.timers.first_key_value().unwrap().0 == &key {
            self.0.changed.notify_one();
        }
        Ok(Alarm {
            clock: self.clone(),
            key,
        })
    }

    /// Caller pins non-Unpin work at its final location. Keep one copy
    /// of the operation across suspension, even for a large plugin future.
    pub(crate) fn until<R, E: From<ScheduleError>>(
        &self,
        deadline: Option<Instant>,
        mut run: impl Future<Output = Result<R, E>> + Unpin,
    ) -> impl Future<Output = Result<R, E>> {
        let mut alarm: Option<(Alarm, Waker)> = None;
        poll_fn(move |cx| {
            let mut run = std::pin::Pin::new(&mut run);
            let Some(deadline) = deadline else {
                return run.poll(cx);
            };
            if Instant::now() >= deadline {
                return Poll::Ready(Err(ScheduleError::DeadlineExceeded.into()));
            }
            // Ready calls can check their deadline at both boundaries and
            // need no clock entry or timer thread. A pending call always
            // arms the deadline before returning control to its executor.
            let result = run.as_mut().poll(cx);
            if Instant::now() >= deadline {
                return Poll::Ready(Err(ScheduleError::DeadlineExceeded.into()));
            }
            if result.is_pending()
                && alarm
                    .as_ref()
                    .is_none_or(|(_, waker)| !waker.will_wake(cx.waker()))
            {
                alarm = Some((self.arm(deadline, cx.waker().clone())?, cx.waker().clone()));
            }
            result
        })
    }
}

impl Drop for Alarm {
    fn drop(&mut self) {
        let timers = &self.clock.0;
        let mut state = timers.state.lock().expect("deadline clock");
        let waker = state.timers.remove(&self.key);
        if state.timers.is_empty() {
            timers.changed.notify_one();
        }
        drop(state);
        drop(waker);
    }
}

impl Timers {
    fn drive(&self) {
        let mut state = self.state.lock().expect("deadline clock");
        loop {
            let now = Instant::now();
            match state.timers.first_key_value() {
                Some((&(due, _), _)) if due <= now => {
                    let mut wakes = WakeBatch::default();
                    while state
                        .timers
                        .first_key_value()
                        .is_some_and(|(&(at, _), _)| at <= now)
                    {
                        wakes.push(state.timers.pop_first().unwrap().1);
                    }
                    drop(state);
                    drop(wakes);
                    state = self.state.lock().expect("deadline clock");
                }
                Some((&(due, _), _)) => {
                    state = self
                        .changed
                        .wait_timeout(state, due - now)
                        .expect("deadline clock")
                        .0;
                }
                None => {
                    let (next, result) = self
                        .changed
                        .wait_timeout(state, Duration::from_secs(1))
                        .expect("deadline clock");
                    state = next;
                    if result.timed_out() && state.timers.is_empty() {
                        state.active = false;
                        return;
                    }
                }
            }
        }
    }
}
