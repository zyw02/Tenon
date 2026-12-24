//! A cleanup view has the declaring activation's identity and local metadata.
//! It never creates new host grants during shutdown.
use crate::{
    Ctx, InstanceId, ServiceFuture, Setup, StartResult,
    scope::{Action, CleanupStatus},
    services::{ReturnPath, View},
};
use std::{marker::PhantomData, sync::Arc};
pub enum Cleanup {}

type Path = Option<Box<ReturnPath>>;
type Callback = Box<dyn FnOnce(Path) -> ServiceFuture<'static, StartResult> + Send>;

/// A failing initializer has no published bindings. Its undos still run on
/// the owner in reverse order. After transfer only the kernel can run it.
#[doc(hidden)]
pub struct Deferred {
    callback: std::sync::Mutex<Option<Callback>>,
    pub status: CleanupStatus,
}
impl Deferred {
    pub fn start(mut self, path: Path) -> ServiceFuture<'static, StartResult> {
        self.callback
            .get_mut()
            .expect("exclusive access")
            .take()
            .expect("one cleanup")(path)
    }
}
impl Drop for Deferred {
    fn drop(&mut self) {
        if let Some(callback) = self.callback.get_mut().expect("exclusive access").take() {
            self.status.enqueue(callback(None));
        }
    }
}

pub(crate) struct Snapshot {
    identity: InstanceId,
    fiber: Option<crate::Fiber>,
    effective: Option<crate::config::Value>,
    pub(crate) path: Path,
}

impl Ctx<'_, Setup> {
    fn activation_config(&self) -> Option<crate::config::Value> {
        let View::Setup(state, _) = &self.0 else {
            unreachable!()
        };
        if state.child {
            return state.effective.clone();
        }
        (!self.config().is_empty()).then(|| Arc::new(self.config_text()) as crate::config::Value)
    }
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            identity: self.instance_id().clone(),
            fiber: self.fiber().cloned(),
            effective: self.activation_config(),
            path: None,
        }
    }
    /// Read the resolved child configuration or the profile's text.
    pub fn config_snapshot<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.activation_config()?.downcast().ok()
    }
    pub fn instance_id(&self) -> &InstanceId {
        let View::Setup(state, _) = &self.0 else {
            unreachable!()
        };
        &state.status.identity
    }
    pub fn plugin_instance(&self) -> &InstanceId {
        self.instance_id()
    }
    pub fn scope(&self) -> &str {
        self.instance_id().scope()
    }
    pub fn defer(
        &mut self,
        cleanup: impl FnOnce(&Ctx<'_, Cleanup>) -> StartResult + Send + 'static,
    ) {
        self.defer_async(move |ctx| Box::pin(async move { cleanup(&ctx) }));
    }
    pub fn defer_async(
        &mut self,
        cleanup: impl for<'a> FnOnce(Ctx<'a, Cleanup>) -> ServiceFuture<'a, StartResult>
        + Send
        + 'static,
    ) {
        let mut snapshot = self.snapshot();
        let layers = self.2.clone();
        let View::Setup(state, scopes) = &mut self.0 else {
            unreachable!()
        };
        let plan = Deferred {
            status: state.status.clone(),
            callback: std::sync::Mutex::new(Some(Box::new(move |path| {
                snapshot.path = path;
                Box::pin(async move {
                    cleanup(Ctx(View::Cleanup(&snapshot), PhantomData, layers)).await
                })
            }))),
        };
        state
            .batch
            .0
            .push_back((scopes.clone(), Action::Deferred(plan)));
    }
}
impl Ctx<'_, Cleanup> {
    fn activation(&self) -> &Snapshot {
        let View::Cleanup(id) = &self.0 else {
            unreachable!()
        };
        id
    }
    pub fn instance_id(&self) -> &InstanceId {
        &self.activation().identity
    }
    pub fn fiber(&self) -> Option<&crate::Fiber> {
        self.activation().fiber.as_ref()
    }
    pub fn config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.activation().effective.clone()?.downcast().ok()
    }
    pub fn config_snapshot<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.config()
    }
    pub fn plugin_instance(&self) -> &InstanceId {
        self.instance_id()
    }
}

impl Ctx<'_, crate::Call> {
    pub fn config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        if let Some(fiber) = self.fiber() {
            return fiber.effective_config();
        }
        let text = self.control().ok()?.profile_config();
        if text.is_empty() || std::any::TypeId::of::<C>() != std::any::TypeId::of::<String>() {
            return None;
        }
        (Arc::new(text.to_owned()) as crate::config::Value)
            .downcast()
            .ok()
    }
    pub fn config_snapshot<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.config()
    }
}
