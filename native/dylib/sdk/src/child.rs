//! A separately packaged child is activated only through the product's
//! grant. A slot never carries the child plugin's service or its library.
use crate::{
    Call, Ctx, Result, Setup,
    scope::Action,
    services::{Invocation, View},
};
use std::sync::{Arc, OnceLock};
use tokio::sync::oneshot;

#[doc(hidden)]
pub type Grant = Arc<dyn std::any::Any + Send + Sync>;
#[doc(hidden)]
pub struct Binding {
    pub id: String,
    pub grant: OnceLock<Grant>,
}

#[derive(Clone)]
pub struct ChildSlot(Arc<Binding>);

/// The public part of an assembly result. A submitted change may still
/// require a provider or capacity. Do not infer readiness from a revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildReport {
    pub revision: u64,
    pub waiting_for_capacity: bool,
    pub stale_parent: bool,
}

impl Ctx<'_, Setup> {
    pub fn child(&self, id: impl Into<std::borrow::Cow<'static, str>>) -> ChildSlot {
        let View::Setup(setup, _) = &self.0 else {
            unreachable!()
        };
        let slot = Arc::new(Binding {
            id: id.into().into_owned(),
            grant: OnceLock::new(),
        });
        setup
            .slots
            .lock()
            .expect("child slots")
            .push(Arc::downgrade(&slot));
        ChildSlot(slot)
    }
}
impl Setup {
    pub(crate) fn bind_slots(&mut self) {
        for slot in self
            .slots
            .get_mut()
            .expect("child slots")
            .drain(..)
            .filter_map(|w| w.upgrade())
        {
            self.batch.0.push_back((Vec::new(), Action::Slot(slot)));
        }
    }
}
impl ChildSlot {
    pub async fn mount(&self, ctx: &Ctx<'_, Call>) -> Result<ChildReport> {
        self.set(ctx, true).await
    }
    pub async fn unmount(&self, ctx: &Ctx<'_, Call>) -> Result<ChildReport> {
        self.set(ctx, false).await
    }
    #[inline(never)]
    fn set<'a>(
        &'a self,
        ctx: &'a Ctx<'_, Call>,
        enabled: bool,
    ) -> crate::ServiceFuture<'a, Result<ChildReport>> {
        Box::pin(async move {
            let grant = self.0.grant.get().ok_or("child slot not active")?.clone();
            if ctx.cancelled() {
                return Err("cancelled".into());
            }
            let View::Owner(path, ..) = &ctx.0 else {
                return ctx.portal()?.edit_child(grant, enabled).await;
            };
            let (result, rx) = oneshot::channel();
            path.tx
                .as_ref()
                .ok_or("no authorized return path")?
                .send(Invocation::Child {
                    grant,
                    enabled,
                    result,
                })
                .await
                .map_err(|_| "parent call cancelled")?;
            rx.await.map_err(|_| "parent call ended")?
        })
    }
}
