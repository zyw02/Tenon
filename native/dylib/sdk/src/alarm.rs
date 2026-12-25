//! Stage callbacks until activation. Waiting, limits and cancellation belong
//! to the resident kernel. A handle never owns the plugin or runtime.
use crate::{Ctx, Result, Setup, StartResult, scope::Action, services::View};
use std::{
    any::Any,
    marker::PhantomData,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub type Argument = Box<dyn Any + Send>;
pub enum Kind {
    Once(Box<dyn FnOnce() -> StartResult + Send>),
    Interval(Box<dyn FnMut() -> StartResult + Send>),
    Debounce(Box<dyn FnMut(Argument) -> StartResult + Send>),
    Throttle(Box<dyn FnMut(Argument) -> StartResult + Send>, bool),
}
pub trait Handle: Send + Sync {
    fn dispose(&self) -> bool;
    fn is_disposed(&self) -> bool;
    fn trigger(&self, _: Argument) -> Result<bool> {
        Err("not a scheduled callback".into())
    }
}
pub struct Plan {
    pub kind: Mutex<Kind>,
    pub delay: Duration,
    pub timer: Timer,
}
impl Plan {
    pub(crate) fn live_label(&self) -> Option<&'static str> {
        if self.timer.is_disposed() {
            return None;
        }
        Some(match &*self.kind.lock().expect("timer plan") {
            Kind::Once(_) => "ctx.timeout()",
            Kind::Interval(_) => "ctx.interval()",
            Kind::Debounce(_) => "ctx.debounce()",
            Kind::Throttle(..) => "ctx.throttle()",
        })
    }
}
enum State {
    Staged,
    Active(Arc<dyn Handle>),
    Disposed,
}
#[derive(Clone)]
pub struct Timer(Arc<Mutex<State>>);
impl Timer {
    pub fn dispose(&self) -> bool {
        let handle = {
            let mut state = self.0.lock().expect("timer");
            match &*state {
                State::Staged => {
                    *state = State::Disposed;
                    return true;
                }
                State::Disposed => return false,
                State::Active(h) => h.clone(),
            }
        };
        // The host arbitrates with callback admission. It may wake tasks
        // synchronously, so never hold the image lock while calling it.
        let disposed = handle.dispose();
        if disposed || handle.is_disposed() {
            *self.0.lock().expect("timer") = State::Disposed;
        }
        disposed
    }
    pub fn is_disposed(&self) -> bool {
        let handle = match &*self.0.lock().expect("timer") {
            State::Staged => return false,
            State::Disposed => return true,
            State::Active(h) => h.clone(),
        };
        handle.is_disposed()
    }
    #[doc(hidden)]
    pub fn bind(&self, handle: impl Handle + 'static) -> StartResult {
        let mut state = self.0.lock().expect("timer");
        match &*state {
            State::Disposed => {
                drop(state);
                handle.dispose();
            }
            State::Staged => *state = State::Active(Arc::new(handle)),
            State::Active(_) => return Err("duplicate timer activation".into()),
        }
        Ok(())
    }
}
pub struct Scheduled<T>(Timer, PhantomData<fn(T)>);
impl<T> Clone for Scheduled<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), PhantomData)
    }
}
impl<T: Send + 'static> Scheduled<T> {
    pub fn dispose(&self) -> bool {
        self.0.dispose()
    }
    pub fn is_disposed(&self) -> bool {
        self.0.is_disposed()
    }
    pub fn trigger(&self, value: T) -> Result<bool> {
        let action = match &*self.0.0.lock().expect("timer") {
            State::Staged => return Err("callback awaits activation".into()),
            State::Disposed => return Ok(false),
            State::Active(h) => h.clone(),
        };
        action.trigger(Box::new(value))
    }
}
impl Ctx<'_, Setup> {
    fn arm(&mut self, kind: Kind, delay: Duration) -> Result<Timer> {
        Instant::now().checked_add(delay).ok_or("delay too long")?;
        let View::Setup(state, scopes) = &mut self.0 else {
            unreachable!()
        };
        let timer = Timer(Arc::new(Mutex::new(State::Staged)));
        state.batch.0.push_back((
            scopes.clone(),
            Action::Alarm(Plan {
                kind: Mutex::new(kind),
                delay,
                timer: timer.clone(),
            }),
        ));
        Ok(timer)
    }
    pub fn timeout(
        &mut self,
        callback: impl FnOnce() -> StartResult + Send + 'static,
        delay: Duration,
    ) -> Result<Timer> {
        self.arm(Kind::Once(Box::new(callback)), delay)
    }
    pub fn interval(
        &mut self,
        callback: impl FnMut() -> StartResult + Send + 'static,
        delay: Duration,
    ) -> Result<Timer> {
        if delay.is_zero() {
            return Err("zero interval".into());
        }
        self.arm(Kind::Interval(Box::new(callback)), delay)
    }
    pub fn debounce<T: Send + 'static>(
        &mut self,
        mut callback: impl FnMut(T) -> StartResult + Send + 'static,
        delay: Duration,
    ) -> Result<Scheduled<T>> {
        let kind = Kind::Debounce(Box::new(move |arg| {
            callback(
                *arg.downcast::<T>()
                    .map_err(|_| "debounce argument mismatch")?,
            )
        }));
        self.arm(kind, delay).map(|t| Scheduled(t, PhantomData))
    }
    pub fn throttle<T: Send + 'static>(
        &mut self,
        mut callback: impl FnMut(T) -> StartResult + Send + 'static,
        delay: Duration,
        no_trailing: bool,
    ) -> Result<Scheduled<T>> {
        let kind = Kind::Throttle(
            Box::new(move |arg| {
                callback(
                    *arg.downcast::<T>()
                        .map_err(|_| "throttle argument mismatch")?,
                )
            }),
            no_trailing,
        );
        self.arm(kind, delay).map(|t| Scheduled(t, PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Weak,
        atomic::{AtomicBool, Ordering},
    };

    struct Host(Weak<Mutex<State>>, AtomicBool);
    impl Handle for Host {
        fn dispose(&self) -> bool {
            // Inspect the image handle before the host closes admission.
            let timer = Timer(self.0.upgrade().unwrap());
            assert!(timer.0.try_lock().is_ok());
            assert!(!timer.is_disposed());
            !self.1.swap(true, Ordering::AcqRel)
        }
        fn is_disposed(&self) -> bool {
            self.1.load(Ordering::Acquire)
        }
    }

    #[test]
    fn active_timer_does_not_publish_disposal_ahead_of_the_host() {
        let timer = Timer(Arc::new(Mutex::new(State::Staged)));
        timer
            .bind(Host(Arc::downgrade(&timer.0), AtomicBool::new(false)))
            .unwrap();
        assert!(timer.dispose());
        assert!(timer.is_disposed());
        assert!(!timer.dispose());
    }
}
