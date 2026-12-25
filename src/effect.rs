//! An explicitly disposable effect and its automatic rollback share one slot.
#[cfg(all(feature = "ctx", feature = "scheduling"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::runtime::run_component;
use crate::service::{Cleanup, ServiceAccess};
use crate::{CallContext, ComponentError, Context, StartContext, StartResult};

#[cfg(feature = "ctx")]
mod group;
#[cfg(feature = "ctx")]
pub(crate) use group::Group;
#[cfg(feature = "ctx")]
pub use group::{EffectGroup, EffectInfo, PreparedEffects};
type Undo = Box<dyn FnOnce() -> StartResult + Send>;

struct State {
    undo: Option<Undo>,
    failure: Option<String>,
}

pub(crate) struct Effect {
    owner: Context,
    state: Mutex<State>,
}

/// A non-owning token for one effect. Dropping a token leaves automatic
/// cleanup armed. Only an admitted call of the owning instance can disarm it.
#[derive(Clone)]
pub struct EffectDisposer(Weak<Effect>);

/// An SDK task and its cleanup share a cancellation handle. Neither the
/// cleanup stack nor a retained handle keeps the task or its owner alive.
#[cfg(all(feature = "ctx", feature = "scheduling"))]
#[doc(hidden)]
pub struct TaskEffect {
    label: &'static str,
    scope: Weak<crate::TaskScope<'static>>,
    disposed: Arc<AtomicBool>,
}

// Keep the task scope's generation out of the cleanup stack's type graph.
// This sealed boundary also prevents plugin code from running under the
// owner's lock during inspection.
#[cfg(all(feature = "ctx", feature = "scheduling"))]
pub(crate) trait TaskCleanup: Send + Sync {
    fn live_label(&self) -> Option<&'static str>;
    fn cancel(&self);
}

#[cfg(all(feature = "ctx", feature = "scheduling"))]
impl TaskCleanup for TaskEffect {
    // Called under the owner's cleanup lock. Do not upgrade the scope here:
    // dropping its last reference can cancel work and run arbitrary wakers.
    fn live_label(&self) -> Option<&'static str> {
        (!self.is_disposed()).then_some(self.label)
    }
    fn cancel(&self) {
        self.dispose();
    }
}

#[cfg(all(feature = "ctx", feature = "scheduling"))]
impl TaskEffect {
    /// Consume a one-shot handle without cancelling the admitted callback.
    pub fn claim(&self) -> bool {
        self.scope.strong_count() != 0 && !self.disposed.swap(true, Ordering::AcqRel)
    }
    pub fn dispose(&self) -> bool {
        self.scope
            .upgrade()
            .is_some_and(|scope| scope.cancel_effect())
    }
    pub fn is_disposed(&self) -> bool {
        // The last strong decrement precedes TaskScope::drop, which may
        // still be waiting for the tree lock to publish closure.
        self.disposed.load(Ordering::Acquire) || self.scope.strong_count() == 0
    }
}

#[cfg(all(feature = "ctx", feature = "scheduling"))]
impl StartContext<'_> {
    #[doc(hidden)]
    pub fn spawn_scoped_effect<F>(
        &mut self,
        label: &'static str,
        task: impl FnOnce(Arc<crate::TaskScope<'static>>, Arc<TaskEffect>) -> F + Send + 'static,
    ) -> Result<Arc<TaskEffect>, crate::CallError>
    where
        F: Future<Output = StartResult> + Send + 'static,
    {
        // A disposer can temporarily keep the scope alive past task exit.
        // The task owns this guard from registration, including cancellation
        // before its first poll. Completion must not rely on TaskScope::drop.
        struct Finish(Arc<AtomicBool>);
        impl Drop for Finish {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let scope = Arc::new(self.task_scope()?);
        let effect = Arc::new(TaskEffect {
            label,
            scope: Arc::downgrade(&scope),
            disposed: scope.effect_flag(),
        });
        let handle = effect.clone();
        let finish = Finish(effect.disposed.clone());
        self.spawn_on_activation_async(label, move |_| {
            Box::pin(async move {
                // Drop the guard before releasing the pinned future's captures.
                let mut future = std::pin::pin!(task(scope, handle));
                let _finish = finish;
                future.as_mut().await
            })
        })?;
        self.component.cleanup.push(Cleanup::Task(effect.clone()));
        Ok(effect)
    }
}

impl Effect {
    fn install<U>(
        owner: &Context,
        install: impl FnOnce() -> Result<U, ComponentError>,
    ) -> Result<(Cleanup, EffectDisposer), ComponentError>
    where
        U: FnOnce() -> StartResult + Send + 'static,
    {
        let undo = run_component(install)?;
        let entry = Arc::new(Self {
            owner: owner.clone(),
            state: Mutex::new(State {
                undo: Some(Box::new(undo)),
                failure: None,
            }),
        });
        let token = EffectDisposer(Arc::downgrade(&entry));
        Ok((Cleanup::Effect(entry), token))
    }

    pub(crate) fn dispose(&self) -> Result<bool, String> {
        let undo = {
            let mut state = self.state.lock().expect("effect state");
            if let Some(failure) = &state.failure {
                return Err(failure.clone());
            }
            crate::rules::claim(&mut state.undo)
        };
        let Some(undo) = undo else { return Ok(false) };
        // Never hold the slot or the instance stack while running user code.
        if let Err(reason) = run_component(undo) {
            self.state.lock().expect("effect state").failure = Some(reason.clone());
            return Err(reason);
        }
        Ok(true)
    }
}

impl StartContext<'_> {
    /// Install a reversible operation while preparing. The installer returns
    /// its exact inverse. A later startup error rolls this entry back too.
    pub fn effect<U>(
        &mut self,
        install: impl FnOnce() -> Result<U, ComponentError>,
    ) -> Result<EffectDisposer, ComponentError>
    where
        U: FnOnce() -> StartResult + Send + 'static,
    {
        let (entry, token) = Effect::install(self.plugin(), install)?;
        self.component.cleanup.push(entry);
        Ok(token)
    }
}

impl CallContext<'_> {
    /// Register a new effect on a live instance. A call pin protects the
    /// interval from installation through registration, even across a swap.
    pub fn effect<U>(
        &self,
        control: &crate::PluginControl,
        install: impl FnOnce() -> Result<U, ComponentError>,
    ) -> Result<EffectDisposer, ComponentError>
    where
        U: FnOnce() -> StartResult + Send + 'static,
    {
        let ServiceAccess::Committed(view) = self.access else {
            return Err("live effects require an active call".into());
        };
        if !control.belongs_to(self.plugin()) {
            return Err("effect registration belongs to another instance".into());
        }
        view.check_effect_registration(self.component())?;
        let (entry, token) = Effect::install(self.plugin(), install)?;
        view.edit_effects(self.component(), |stack| stack.push(entry));
        Ok(token)
    }
}

impl EffectDisposer {
    /// Returns true only to the caller that ran the inverse successfully.
    /// A failed inverse is recorded for reclamation and never run twice.
    pub fn dispose(&self, ctx: &CallContext<'_>) -> Result<bool, ComponentError> {
        let Some(entry) = self.0.upgrade() else {
            return Ok(false);
        };
        let ServiceAccess::Committed(view) = ctx.access else {
            return Err("early disposal requires an admitted call".into());
        };
        if !entry.owner.same_instance(ctx.plugin()) {
            return Err("effect belongs to another instance".into());
        }
        if !entry.dispose()? {
            return Ok(false);
        }
        // Successful early disposal frees the slot even in long-lived plugins.
        let clear = |stack: &mut Vec<Cleanup>| {
            stack.retain(|item| !matches!(item, Cleanup::Effect(e) if Arc::ptr_eq(e, &entry)));
        };
        #[cfg(feature = "ctx")]
        view.edit_owner_stack(ctx.component(), ctx.fiber(), clear);
        #[cfg(not(feature = "ctx"))]
        view.edit_effects(ctx.component(), clear);
        Ok(true)
    }
}
