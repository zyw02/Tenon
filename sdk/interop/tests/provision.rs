//! The control service deliberately holds the grants, never service pointers.
use plugin_sdk::prelude::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[service(key = "activation", version = "1.0", wire)]
pub trait Activation {
    async fn edit(&self, action: String) -> Result<String>;
}
#[service(key = "pending", version = "1.0", wire)]
pub trait PendingValue {
    async fn read(&self) -> Result<u32>;
}
#[service(key = "conditional", version = "1.0", wire)]
pub trait Conditional {
    async fn read(&self) -> Result<u32>;
}

struct Fixed(u32);
impl PendingValue for Fixed {
    async fn read(&self) -> Result<u32> {
        Ok(self.0)
    }
}
impl Conditional for Fixed {
    async fn read(&self) -> Result<u32> {
        Ok(self.0)
    }
}
struct Switch {
    pending: Provision<PendingValueService>,
    checked: Provision<ConditionalService>,
    ready: Arc<AtomicBool>,
}
impl Activation for Switch {
    async fn edit(&self, action: String) -> Result<String> {
        match action.as_str() {
            "state" => (),
            "enable" | "disable" => {
                self.ready.store(action == "enable", Ordering::Release);
                self.checked.notify().await?;
                assert!(!self.checked.notify().await?);
            }
            "publish" => self.pending.set(Fixed(42)).await?,
            "replace" => self.pending.set(Fixed(53)).await?,
            "unset" => {
                assert!(self.pending.unset().await?);
                assert!(!self.pending.unset().await?);
            }
            "dispose" => {
                assert!(self.pending.dispose().await?);
                assert!(!self.pending.dispose().await?);
                assert!(self.pending.set(Fixed(99)).await.is_err());
            }
            _ => return Err("unknown action".into()),
        }
        Ok(format!(
            "{:?}/{:?}",
            self.pending.state(),
            self.checked.state()
        ))
    }
}
#[plugin(
    name = "switch",
    provide(ActivationService, PendingValueService, ConditionalService)
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let pending = ctx.reserve_service::<PendingValueService>()?;
    let ready = Arc::new(AtomicBool::new(false));
    let check = ready.clone();
    let checked = ctx
        .provide_checked::<ConditionalService>(Fixed(71), move || check.load(Ordering::Acquire))?;
    ctx.provide::<ActivationService>(Switch {
        pending,
        checked,
        ready,
    })
}
