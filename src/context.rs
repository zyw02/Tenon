use std::any::{Any, TypeId};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context as PollContext, Poll, Wake, Waker};

use crate::service::ServiceAccess;
use crate::{
    CallContext, ComponentEvents, Manifest, ServiceFuture, StartContext, StartResult, TaskContext,
};

/// Stable identity common to startup, service calls, events, tasks and cleanup.
/// Holding this value grants no service access and does not keep the instance alive.
#[derive(Clone, Debug)]
pub struct Context {
    scope: Arc<str>,
    component: &'static str,
    activation: u64,
    identity: Arc<()>,
}

impl Context {
    pub(crate) fn new(scope: Arc<str>, component: &'static str, activation: u64) -> Self {
        Self {
            scope,
            component,
            activation,
            identity: Arc::new(()),
        }
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn component(&self) -> &'static str {
        self.component
    }

    /// The proposed activation revision while preparing, unchanged on reuse.
    pub fn activation_revision(&self) -> u64 {
        self.activation
    }

    /// Also distinguishes concurrent candidates and reopened scopes with the same name.
    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }

    /// Opaque identity for the host's image adapter. Neither value conveys a
    /// service grant or holds the plugin generation open.
    #[doc(hidden)]
    pub fn identity_parts(&self) -> (Arc<str>, Arc<()>) {
        (self.scope.clone(), self.identity.clone())
    }

    // Only for internal indexes whose lifetime is covered by the owner.
    // A generation retains its TaskOwners throughout the index's lifetime.
    pub(crate) fn instance_key(&self) -> usize {
        Arc::as_ptr(&self.identity).addr()
    }
}

impl PartialEq for Context {
    fn eq(&self, other: &Self) -> bool {
        self.same_instance(other)
    }
}
impl Eq for Context {}

/// Private authority issued to a component's factory. Keep this inside the
/// implementation (or an owned task). A public Context alone is an identity,
/// never an authorization to mutate another plugin through its service.
#[derive(Clone)]
pub struct PluginControl(Context);

impl PluginControl {
    /// Identity for a host adapter, without granting control to its guest.
    #[doc(hidden)]
    pub fn origin(&self) -> &Context {
        &self.0
    }

    pub(crate) fn belongs_to(&self, owner: &Context) -> bool {
        self.0.same_instance(owner)
    }
}

/// A typed shared setting. The merge receives root-to-leaf layers, then component
/// identifiers in lexical order and finally each component's registration order.
/// Implementations should make the result a pure function of these values.
pub trait Setting: 'static {
    type Value: Send + Sync + 'static;
    fn merge(values: &[&Self::Value]) -> Self::Value;
}

pub(crate) struct Contribution {
    pub(crate) kind: TypeId,
    value: Box<dyn Any + Send + Sync>,
}

impl Manifest {
    pub fn contributes<K: Setting>(mut self) -> Self {
        self.writes_settings.insert(TypeId::of::<K>());
        self
    }
    pub fn reads<K: Setting>(mut self) -> Self {
        self.reads_settings.insert(TypeId::of::<K>());
        self
    }
}

impl StartContext<'_> {
    pub fn control(&self) -> PluginControl {
        PluginControl(self.plugin().clone())
    }

    pub fn plugin(&self) -> &Context {
        self.events.plugin()
    }

    /// Stage a contribution. Private instances never mutate the active configuration.
    pub fn contribute<K: Setting>(&mut self, value: K::Value) -> StartResult {
        let kind = TypeId::of::<K>();
        if !self.component.manifest.writes_settings.contains(&kind) {
            return Err(format!(
                "{} cannot contribute to {}",
                self.plugin().component(),
                std::any::type_name::<K>()
            )
            .into());
        }
        let entry = Arc::new(Contribution {
            kind,
            value: Box::new(value),
        });
        self.component.contributions.push(Arc::downgrade(&entry));
        self.defer(move |_| {
            drop(entry);
            Ok(())
        });
        Ok(())
    }

    /// Register an asynchronous cleanup in the same reverse-order stack as defer.
    /// Use Kernel::collect_retired_async for nonblocking cleanup on the host executor.
    /// Synchronous rollback also completes these callbacks before releasing resources.
    pub fn defer_async(
        &mut self,
        cleanup: impl for<'a> FnOnce(CallContext<'a>) -> ServiceFuture<'a, StartResult> + Send + 'static,
    ) {
        #[cfg(feature = "ctx")]
        let labels = self.cleanup_labels();
        self.component
            .cleanup
            .push(crate::service::Cleanup::Async(Box::new(move |ctx| {
                #[cfg(feature = "ctx")]
                let ctx = ctx.with_cleanup_labels(labels);
                cleanup(ctx)
            })));
    }
}

impl ComponentEvents {
    pub fn plugin(&self) -> &Context {
        &self.owner.context
    }
}

impl TaskContext<'_> {
    pub fn plugin(&self) -> &Context {
        &self.owner.context
    }
}

impl CallContext<'_> {
    pub fn plugin(&self) -> &Context {
        self.origin
    }

    /// Read only declared settings, from the same admitted view as this service.
    pub fn setting<K: Setting>(&self) -> Result<K::Value, SettingError> {
        let kind = TypeId::of::<K>();
        if !self.owner.reads_settings.contains(&kind) {
            return Err(SettingError::Forbidden(self.owner.id));
        }
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(SettingError::OutsideCall);
        };
        let mut values = Vec::new();
        generation.collect_settings(kind, &mut values);
        let inputs: Vec<_> = values
            .iter()
            .map(|item| {
                item.value
                    .downcast_ref::<K::Value>()
                    .expect("typed setting registration")
            })
            .collect();
        Ok(K::merge(&inputs))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum SettingError {
    Forbidden(&'static str),
    OutsideCall,
}
impl std::fmt::Display for SettingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Forbidden(owner) => write!(f, "{owner} did not declare this setting"),
            Self::OutsideCall => write!(f, "shared settings require an admitted call"),
        }
    }
}
impl std::error::Error for SettingError {}

// A notification sent during poll is latched until it is consumed. A dedicated
// condition variable avoids consuming a caller's unrelated thread::unpark token.
#[derive(Default)]
struct Ready {
    notified: Mutex<bool>,
    changed: Condvar,
}

impl Wake for Ready {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        *self.notified.lock().expect("cleanup notification") = true;
        self.changed.notify_one();
    }
}

pub(crate) fn wait_cleanup<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let ready = Arc::new(Ready::default());
    let waker = Waker::from(ready.clone());
    let mut cx = PollContext::from_waker(&waker);
    loop {
        if let Poll::Ready(result) = future.as_mut().poll(&mut cx) {
            return result;
        }
        let waiting = ready.notified.lock().expect("cleanup notification");
        *ready
            .changed
            .wait_while(waiting, |notified| !*notified)
            .expect("cleanup notification") = false;
    }
}
