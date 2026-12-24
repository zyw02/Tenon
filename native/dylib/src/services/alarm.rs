//! Do not pass a bare image callback to the shared executor. Hold the
//! generation through cancellation, panic, replacement and destructor calls.
use super::{Arc, Ctx, Instance, Setup, StartResult, Weak};
use plugin_abi::alarm::{Argument, Handle, Kind, Plan};
use plugin_sdk::{Scheduled, Timer};
struct Pinned<T> {
    item: T,
    owner: Arc<Instance>,
}
struct Repeating<T>(Pinned<T>);
impl<T> Repeating<T>
where
    T: FnMut() -> plugin_abi::StartResult,
{
    fn run(&mut self) -> StartResult {
        let _flight = self.0.owner.enter_image(true)?;
        (self.0.item)().map_err(Into::into)
    }
}
impl<T> Pinned<T> {
    fn once(self) -> StartResult
    where
        T: FnOnce() -> plugin_abi::StartResult,
    {
        let _flight = self.owner.enter_image(true)?;
        (self.item)().map_err(Into::into)
    }
    fn accept(&mut self, arg: Pinned<Argument>) -> StartResult
    where
        T: FnMut(Argument) -> plugin_abi::StartResult,
    {
        let _flight = self.owner.enter_image(true)?;
        (self.item)(arg.item).map_err(Into::into)
    }
}
struct Alarm(Timer);
impl Handle for Alarm {
    fn dispose(&self) -> bool {
        self.0.dispose()
    }
    fn is_disposed(&self) -> bool {
        self.0.is_disposed()
    }
}
struct Trigger(Scheduled<Pinned<Argument>>, Weak<Instance>);
impl Handle for Trigger {
    fn dispose(&self) -> bool {
        self.0.dispose()
    }
    fn is_disposed(&self) -> bool {
        self.0.is_disposed()
    }
    fn trigger(&self, item: Argument) -> plugin_abi::Result<bool> {
        let Some(owner) = self.1.upgrade() else {
            return Ok(false);
        };
        self.0
            .trigger(Pinned { item, owner })
            .map_err(|e| e.to_string())
    }
}
pub(super) fn attach(ctx: &mut Ctx<'_, Setup>, plan: Plan, image: &Arc<Instance>) -> StartResult {
    let Plan { kind, delay, timer } = plan;
    if timer.is_disposed() {
        return Ok(());
    }
    let owner = image.clone();
    match kind.into_inner().map_err(|_| "poisoned timer")? {
        Kind::Once(item) => {
            let callback = Pinned { item, owner };
            timer.bind(Alarm(ctx.timeout(move || callback.once(), delay)?))?;
        }
        Kind::Interval(item) => {
            let mut callback = Repeating(Pinned { item, owner });
            timer.bind(Alarm(ctx.interval(move || callback.run(), delay)?))?;
        }
        Kind::Debounce(item) => {
            let mut callback = Pinned { item, owner };
            let scheduled = ctx.debounce(move |arg| callback.accept(arg), delay)?;
            timer.bind(Trigger(scheduled, Arc::downgrade(image)))?;
        }
        Kind::Throttle(item, no_trailing) => {
            let mut callback = Pinned { item, owner };
            let scheduled = ctx.throttle(move |arg| callback.accept(arg), delay, no_trailing)?;
            timer.bind(Trigger(scheduled, Arc::downgrade(image)))?;
        }
    }
    Ok(())
}
