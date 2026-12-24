//! An explicitly disposable effect and its automatic rollback share one slot.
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
