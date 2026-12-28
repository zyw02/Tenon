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
async fn fire<R>(
    scope: &TaskScope<'_>,
    callback: impl FnOnce() -> R + Send,
) -> std::result::Result<R, CallError> {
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
pub struct Timer(Arc<kernel::TaskEffect>);
impl Timer {
    pub fn dispose(&self) -> bool {
        self.0.dispose()
    }
    pub fn is_disposed(&self) -> bool {
        self.0.is_disposed()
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
        F: FnOnce(Arc<TaskScope<'static>>, Arc<kernel::TaskEffect>) -> R + Send + 'static,
        R: Future<Output = StartResult> + Send + 'static,
    {
        Ok(Timer(self.0.spawn_scoped_effect(label, job)?))
    }
    /// Fire once after activation. The host must install an async executor.
    pub fn timeout(
        &mut self,
        callback: impl FnOnce() -> StartResult + Send + 'static,
        delay: Duration,
    ) -> Result<Timer> {
        due(Instant::now(), delay)?;
        self.arm("ctx.timeout()", move |scope, alarm| async move {
            if let Err(e) = scope.wait_until(Some(due(Instant::now(), delay)?)).await {
                return if cancelled(&e) { Ok(()) } else { Err(e.into()) };
            }
            // A refused admission is retried by fire and must not consume
            // the timer. A concurrent dispose can still win during backoff.
            match fire(&scope, || if alarm.claim() { callback() } else { Ok(()) }).await {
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
        self.arm("ctx.interval()", move |scope, alarm| async move {
            loop {
                let next = due(Instant::now(), delay)?;
                if let Err(e) = scope.wait_until(Some(next)).await {
                    return if cancelled(&e) { Ok(()) } else { Err(e.into()) };
                }
                // A tick can already be waiting for a permit when dispose
                // closes the group. Check the shared flag after admission.
                match scope.run(|_| async { (!alarm.is_disposed()).then(&mut callback) }).await {
                    Ok(Some(value)) => value?,
                    Ok(None) => return Ok(()),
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
        self.schedule("ctx.debounce()", callback, delay, Mode::Debounce)
    }
    pub fn throttle<T: Send + 'static>(
        &mut self,
        callback: impl FnMut(T) -> StartResult + Send + 'static,
        delay: Duration,
        no_trailing: bool,
    ) -> Result<Scheduled<T>> {
        self.schedule(
            "ctx.throttle()",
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
        let timer = self.arm(label, move |scope, alarm| async move {
            loop {
                let value = match pending.next(&scope).await {
                    Ok(value) => value,
                    Err(e) if cancelled(&e) => return Ok(()),
                    Err(e) => return Err(e.into()),
                };
                match fire(&scope, || (!alarm.is_disposed()).then(|| callback(value))).await {
                    Ok(Some(result)) => result?,
                    Ok(None) => return Ok(()),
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
        Ctx::wait_until(self.ctx, self.at, None).await?;
        self.at = due(Instant::now(), self.delay)?;
        Ok(())
    }
}
impl<'call> Ctx<'call, Call> {
    /// Same-process transport carries monotonic instants. Preserve both
    /// the requested wake and any shorter deadline across the boundary.
    #[doc(hidden)]
    pub fn wait_until(
        ctx: &Self,
        end: Instant,
        limit: Option<Instant>,
    ) -> impl Future<Output = Result<()>> {
        let mut alarm = Some(ctx.0.wait_until(end, limit));
        poll_fn(move |cx| {
            // The wire endpoint wakes this operation on explicit cancellation.
            // Check before re-parking a long wait on the shared kernel clock.
            if ctx.deadline().is_some_and(|at| Instant::now() >= at)
                || limit.is_some_and(|at| Instant::now() >= at)
            {
                alarm.take();
                return Poll::Ready(Err(ScheduleError::DeadlineExceeded.into()));
            }
            if ctx.cancelled() {
                alarm.take();
                return Poll::Ready(Err(ScheduleError::Cancelled.into()));
            }
            std::pin::Pin::new(alarm.as_mut().expect("poll after cancellation"))
                .poll(cx)
                .map_err(Into::into)
        })
    }
    /// Cordis timeout(delay) on a call returns a cancellable wait.
    pub async fn timeout(&self, delay: Duration) -> Result<()> {
        Self::wait_until(self, due(Instant::now(), delay)?, None).await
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Manifest, host};
    use std::sync::mpsc;

    #[tokio::test]
    async fn consumed_repeaters_do_not_run_before_the_cancellation_wake() {
        for kind in ["interval", "throttle", "debounce"] {
            let mut builder = host::builder();
            let (submit, jobs) = mpsc::channel();
            let (fired, calls) = mpsc::channel();
            builder.async_task_executor(move |job| submit.send(job).unwrap());
            host::register(&mut builder, Manifest::new("clock"), move |ctx| {
                let fired = fired.clone();
                let callback = move || {
                    fired.send(()).unwrap();
                    Err("callback ran after disposal".into())
                };
                let delay = Duration::from_millis(1);
                let timer = if kind == "interval" {
                    ctx.interval(callback, delay)?
                } else {
                    let pending = if kind == "throttle" {
                        ctx.throttle(move |()| callback(), delay, false)?
                    } else {
                        ctx.debounce(move |()| callback(), delay)?
                    };
                    assert!(pending.trigger(())?);
                    pending.timer
                };
                // Freeze the old race at the instant the registration becomes
                // invisible, without delivering the scope's cancellation wake.
                assert!(timer.0.claim());
                assert!(timer.is_disposed());
                Ok(())
            })
            .unwrap();
            let k = builder.build();
            k.set_target("s", host::Target::from_ids(&["clock"])).unwrap();
            let job = jobs.recv_timeout(Duration::from_secs(3)).unwrap();
            tokio::time::timeout(Duration::from_secs(3), job).await.unwrap();
            assert!(calls.try_recv().is_err(), "{kind} fired after disposal");
            k.set_target_async("s", host::Target::default()).await.unwrap();
        }
    }
}
