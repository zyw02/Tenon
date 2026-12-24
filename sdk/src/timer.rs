//! The host owns the async executor. Only timer callbacks take a service
//! permit. All alarms share the kernel clock and the normal plugin task quota.
use crate::{Call, CallError, Ctx, Result, ScheduleError, Setup, StartResult, TaskScope};
use std::{
    future::poll_fn,
    sync::{Arc, Mutex, Weak},
    task::{Poll, Waker},
    time::{Duration, Instant},
};

fn due(from: Instant, delay: Duration) -> Result<Instant> {
    from.checked_add(delay)
        .ok_or_else(|| ScheduleError::InvalidConfiguration.into())
}
fn cancelled(err: &CallError) -> bool {
    matches!(
        err,
        CallError::Scheduling(ScheduleError::Cancelled)
            | CallError::Retired
            | CallError::Withdrawn(_)
    )
}

fn saturated(err: &CallError) -> bool {
    matches!(
        err,
        CallError::Scheduling(ScheduleError::Busy | ScheduleError::QueueFull)
            | CallError::ScopeCallLimit(_)
            | CallError::KernelCallLimit(_)
    )
}

// A timer is already an admitted, bounded host task. A temporary refusal
// before the callback starts must not drop a one-shot or retire the whole
// scheduler. Keep one due callback in this task, with cancellable backoff.
// A callback error, even one called "busy", is never retried.
async fn fire(
    scope: &TaskScope<'_>,
    callback: impl FnOnce() -> StartResult + Send,
) -> std::result::Result<StartResult, CallError> {
    let mut pending = Some(callback);
    let mut backoff = Duration::from_millis(1);
    loop {
        let result = scope
            .run(|_| {
                let once = pending.take().expect("callback admitted only once");
                std::future::ready(once())
            })
            .await;
        match result {
            Err(e) if pending.is_some() && saturated(&e) => {
                let at = Instant::now()
                    .checked_add(backoff)
                    .ok_or(ScheduleError::InvalidConfiguration)?;
                scope.wait_until(Some(at)).await?;
                backoff = (backoff * 2).min(Duration::from_millis(32));
            }
            value => return value,
        }
    }
}

/// A handle is not a keepalive. Disposing a completed alarm returns false.
#[derive(Clone)]
pub struct Timer(Weak<TaskScope<'static>>);
impl Timer {
    pub fn dispose(&self) -> bool {
        let Some(scope) = self.0.upgrade() else {
            return false;
        };
        if scope.status().closed {
            return false;
        }
        scope.cancel();
        true
    }
    pub fn is_disposed(&self) -> bool {
        self.0.upgrade().is_none_or(|s| s.status().closed)
    }
}
struct State<T> {
    first: Option<T>,
    last: Option<(Instant, T)>,
    last_fire: Option<Instant>,
    wake: Option<Waker>,
    changed: bool,
}
enum Mode {
    Throttle { no_trailing: bool },
    Debounce,
}
struct Pending<T> {
    mode: Mode,
    delay: Duration,
    state: Mutex<State<T>>,
}
/// Coalescing trigger. Holds at most one leading and one trailing argument.
pub struct Scheduled<T> {
    timer: Timer,
    pending: Weak<Pending<T>>,
}
impl<T> Clone for Scheduled<T> {
    fn clone(&self) -> Self {
        Self {
            timer: self.timer.clone(),
            pending: self.pending.clone(),
        }
    }
}
impl<T> Scheduled<T> {
    pub fn dispose(&self) -> bool {
        self.timer.dispose()
    }
    pub fn is_disposed(&self) -> bool {
        self.timer.is_disposed()
    }
    /// False after disposal or when a throttled value was intentionally skipped.
    pub fn trigger(&self, value: T) -> Result<bool> {
        let Some(pending) = self.pending.upgrade() else {
            return Ok(false);
        };
        let mut state = pending.state.lock().expect("scheduled callback");
        if self.timer.is_disposed() {
            return Ok(false);
        }
        let now = Instant::now();
        let dropped = match pending.mode {
            Mode::Debounce => state.last.replace((due(now, pending.delay)?, value)),
            Mode::Throttle { no_trailing } => {
                let next = state
                    .last_fire
                    .map(|last| due(last, pending.delay))
                    .transpose()?;
                if state.first.is_none() && next.is_none_or(|at| now >= at) {
                    state.first = Some(value);
                    state.last.take()
                } else if no_trailing {
                    return Ok(false);
                } else {
                    let at = next.unwrap_or(due(now, pending.delay)?);
                    state.last.replace((at, value))
                }
            }
        };
        state.changed = true;
        let waker = state.wake.take();
        drop(state);
        drop(dropped);
        if let Some(w) = waker {
            w.wake()
        }
        Ok(true)
    }
}
impl<T: Send + 'static> Pending<T> {
    async fn next(&self, scope: &TaskScope<'_>) -> std::result::Result<T, CallError> {
        loop {
            let wait = {
                let mut state = self.state.lock().expect("scheduled callback");
                let now = Instant::now();
                state.changed = false;
                if let Some(value) = state.first.take() {
                    state.last_fire = Some(now);
                    if let Some((time, _)) = state.last.as_mut() {
                        *time = now
                            .checked_add(self.delay)
                            .ok_or(ScheduleError::InvalidConfiguration)?;
                    }
                    return Ok(value);
                }
                if state.last.as_ref().is_some_and(|(at, _)| *at <= now) {
                    state.last_fire = Some(now);
                    return Ok(state.last.take().unwrap().1);
                }
                state.last.as_ref().map(|(when, _)| *when)
            };
            let mut alarm = std::pin::pin!(scope.wait_until(wait));
            poll_fn(|cx| {
                let waker = cx.waker().clone();
                let mut state = self.state.lock().expect("scheduled callback");
                if state.changed {
                    return Poll::Ready(Ok(()));
                }
                let old = state.wake.replace(waker);
                drop(state);
                drop(old);
                alarm.as_mut().poll(cx)
            })
            .await?;
        }
    }
}

impl Ctx<'_, Setup> {
    fn arm<F, R>(&mut self, label: &'static str, job: F) -> Result<Timer>
    where
        F: FnOnce(Arc<TaskScope<'static>>) -> R + Send + 'static,
        R: Future<Output = StartResult> + Send + 'static,
    {
        let scope = Arc::new(self.task_scope()?);
        let timer = Timer(Arc::downgrade(&scope));
        self.0
            .spawn_on_activation_async(label, move |_| Box::pin(job(scope)))?;
        let token = timer.clone();
        self.defer(move |_| {
            token.dispose();
            Ok(())
        });
        Ok(timer)
    }
    /// Fire once after activation. The host must install an async executor.
    pub fn timeout(
        &mut self,
        callback: impl FnOnce() -> StartResult + Send + 'static,
        delay: Duration,
    ) -> Result<Timer> {
        due(Instant::now(), delay)?;
        self.arm("ctx.timeout", move |scope| async move {
            if let Err(e) = scope.wait_until(Some(due(Instant::now(), delay)?)).await {
                return if cancelled(&e) { Ok(()) } else { Err(e.into()) };
            }
            match fire(&scope, callback).await {
                Ok(value) => value,
                Err(e) if cancelled(&e) => Ok(()),
                Err(e) => Err(e.into()),
            }
        })
    }
    /// Repeat with no overlapping invocation or catch-up burst.
    pub fn interval(
        &mut self,
        mut callback: impl FnMut() -> StartResult + Send + 'static,
        delay: Duration,
    ) -> Result<Timer> {
        if delay.is_zero() {
            return Err(ScheduleError::InvalidConfiguration.into());
        }
        due(Instant::now(), delay)?;
        self.arm("ctx.interval", move |scope| async move {
            loop {
                let next = due(Instant::now(), delay)?;
                if let Err(e) = scope.wait_until(Some(next)).await {
                    return if cancelled(&e) { Ok(()) } else { Err(e.into()) };
                }
                match scope.run(|_| async { callback() }).await {
                    Ok(value) => value?,
                    // Skip the missed tick. The next tick uses the same
                    // admission path and cannot overtake an in-flight call.
                    Err(e) if saturated(&e) => continue,
                    Err(e) if cancelled(&e) => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
        })
    }
    pub fn debounce<T: Send + 'static>(
        &mut self,
        callback: impl FnMut(T) -> StartResult + Send + 'static,
        delay: Duration,
    ) -> Result<Scheduled<T>> {
        self.schedule("ctx.debounce", callback, delay, Mode::Debounce)
    }
    pub fn throttle<T: Send + 'static>(
        &mut self,
        callback: impl FnMut(T) -> StartResult + Send + 'static,
        delay: Duration,
        no_trailing: bool,
    ) -> Result<Scheduled<T>> {
        self.schedule(
            "ctx.throttle",
            callback,
            delay,
            Mode::Throttle { no_trailing },
        )
    }
    fn schedule<T: Send + 'static>(
        &mut self,
        label: &'static str,
        mut callback: impl FnMut(T) -> StartResult + Send + 'static,
        delay: Duration,
        mode: Mode,
    ) -> Result<Scheduled<T>> {
        due(Instant::now(), delay)?;
        let pending = Arc::new(Pending {
            mode,
            delay,
            state: Mutex::new(State {
                first: None,
                last: None,
                last_fire: None,
                wake: None,
                changed: false,
            }),
        });
        let weak = Arc::downgrade(&pending);
        let timer = self.arm(label, move |scope| async move {
            loop {
                let value = match pending.next(&scope).await {
                    Ok(value) => value,
                    Err(e) if cancelled(&e) => return Ok(()),
                    Err(e) => return Err(e.into()),
                };
                match fire(&scope, || callback(value)).await {
                    Ok(result) => result?,
                    Err(e) if cancelled(&e) => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
        })?;
        Ok(Scheduled {
            timer,
            pending: weak,
        })
    }
}
/// Demand-driven timer for an active call. No per-timer thread or tick queue.
pub struct Ticks<'a, 'call> {
    ctx: &'a Ctx<'call, Call>,
    at: Instant,
    delay: Duration,
}
impl Ticks<'_, '_> {
    /// Wait for the next tick. Missed ticks are skipped, not replayed.
    pub async fn next(&mut self) -> Result<()> {
        self.ctx.wait_for(self.at).await?;
        self.at = due(Instant::now(), self.delay)?;
        Ok(())
    }
}
impl<'call> Ctx<'call, Call> {
    async fn wait_for(&self, end: Instant) -> Result<()> {
        let scope = self.task_scope()?;
        let mut alarm = std::pin::pin!(scope.wait_until(Some(end)));
        poll_fn(|cx| {
            // The wire endpoint wakes this operation on explicit cancellation.
            // Check before re-parking a long wait on the shared kernel clock.
            if self.deadline().is_some_and(|at| Instant::now() >= at) {
                return Poll::Ready(Err(ScheduleError::DeadlineExceeded.into()));
            }
            if self.cancelled() {
                return Poll::Ready(Err(ScheduleError::Cancelled.into()));
            }
            alarm.as_mut().poll(cx).map_err(Into::into)
        })
        .await
    }
    /// Cordis timeout(delay) on a call returns a cancellable wait.
    pub async fn timeout(&self, delay: Duration) -> Result<()> {
        self.wait_for(due(Instant::now(), delay)?).await
    }
    /// Backwards-compatible spelling for an in-call delay.
    pub async fn sleep(&self, delay: Duration) -> Result<()> {
        self.timeout(delay).await
    }
    /// The iterator borrows this call. Drop it to stop waiting.
    pub fn interval(&self, delay: Duration) -> Result<Ticks<'_, 'call>> {
        if delay.is_zero() {
            return Err(ScheduleError::InvalidConfiguration.into());
        }
        Ok(Ticks {
            ctx: self,
            at: due(Instant::now(), delay)?,
            delay,
        })
    }
}
