//! A plugin receives a weak reference to the same kernel registration that
//! drives reconfiguration. It cannot keep the owner or a stale service alive.
use super::*;
use plugin_abi::provision::{Check, Edit, Offer, ProvisionState as State, Registration};
struct Predicate {
    check: Check,
    image: Arc<Instance>,
}
impl Predicate {
    fn check(&self) -> bool {
        let Ok(_pin) = self.image.enter_image(true) else {
            return false;
        };
        (self.check)()
    }
}
struct Grant {
    token: Weak<dyn Update>,
    owner: Weak<Proxy>,
}
impl Registration for Grant {
    fn state(&self) -> State {
        let Some(token) = self.token.upgrade() else {
            return State::Disposed;
        };
        match token.state() {
            ProvisionState::Reserved => State::Reserved,
            ProvisionState::Registered => State::Registered,
            ProvisionState::Ready => State::Ready,
            ProvisionState::Disposed => State::Disposed,
        }
    }
    fn edit(&self, change: Edit) -> ServiceFuture<'_, plugin_abi::Result<bool>> {
        Box::pin(async move {
            let Some(slot) = self.token.upgrade() else {
                return match change {
                    Edit::Notify => Err("service registration has ended".into()),
                    _ => Ok(false),
                };
            };
            slot.edit(change).await.map_err(|e| e.to_string())
        })
    }
    fn set(&self, implementation: Box<dyn Dispatch>) -> ServiceFuture<'_, plugin_abi::StartResult> {
        Box::pin(async move {
            let owner = self.owner.upgrade().ok_or("service provider has ended")?;
            let slot = self
                .token
                .upgrade()
                .ok_or("service registration has ended")?;
            slot.replace(owner.custom(implementation), None)
                .await
                .map_err(|e| e.to_string())
        })
    }
}
pub(super) fn publish(
    export: &Export,
    ctx: &mut Ctx<'_, Setup>,
    owner: &Arc<Proxy>,
    offer: Option<Offer>,
) -> Result<Arc<dyn Update>> {
    let (target, check, link) = match offer {
        None => (Some(owner.singleton(export.name())?), None, None),
        Some(offer) => {
            let target = if offer.reserved {
                None
            } else {
                Some(owner.singleton(export.name())?)
            };
            let check = offer.check.map(|check| {
                let guard = Predicate {
                    check,
                    image: owner.instance.clone(),
                };
                Box::new(move || guard.check()) as Check
            });
            (target, check, Some(offer.link))
        }
    };
    let slot = export.singleton(ctx, target, check)?;
    if let Some(link) = link {
        link.set(Box::new(Grant {
            token: Arc::downgrade(&slot),
            owner: Arc::downgrade(owner),
        }))
        .map_err(|_| "registration already attached")?;
    }
    Ok(slot)
}
