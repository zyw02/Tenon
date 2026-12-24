//! Typed local configuration. Only this generation can interpret its values.
//! The host stores a lease alongside each erased value and owns all transitions.
use crate::{Ctx, Result, ServiceFuture, Setup, StartResult};
use std::{any::Any, sync::Arc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Update {
    Accept,
    Restart,
}

pub type Value = Arc<dyn Any + Send + Sync>;
type Resolve<C> = Box<dyn Fn(&C) -> Result<C> + Send + Sync>;
type Decide<C> = Box<dyn Fn(&C, &C) -> Result<Update> + Send + Sync>;
type Commit<C> = Box<dyn Fn(&C) -> StartResult + Send + Sync>;
pub struct PluginConfig<C> {
    initial: C,
    resolve: Option<Resolve<C>>,
    update: Option<Decide<C>>,
    commit: Option<Commit<C>>,
}
pub struct Config {
    pub initial: Value,
    pub resolve: Option<Resolve<Value>>,
    pub update: Option<Decide<Value>>,
    pub commit: Option<Commit<Value>>,
}
type SyncBody = dyn Fn(&mut Ctx<'_, Setup>, &Value) -> StartResult + Send + Sync;
type AsyncBody =
    dyn for<'a> Fn(Ctx<'a, Setup>, Value) -> ServiceFuture<'a, StartResult> + Send + Sync;
pub enum Body {
    Sync(Box<SyncBody>),
    Async(Box<AsyncBody>),
}
pub struct Apply {
    pub config: Config,
    pub body: Body,
}

fn typed<C: 'static>(value: &Value) -> Result<&C> {
    value
        .downcast_ref()
        .ok_or_else(|| "wrong plugin config type".into())
}

impl<C: Send + Sync + 'static> PluginConfig<C> {
    pub fn new(initial: C) -> Self {
        Self {
            initial,
            resolve: None,
            update: None,
            commit: None,
        }
    }
    pub fn resolve(mut self, f: impl Fn(&C) -> Result<C> + Send + Sync + 'static) -> Self {
        self.resolve = Some(Box::new(f));
        self
    }
    pub fn on_update(
        mut self,
        f: impl Fn(&C, &C) -> Result<Update> + Send + Sync + 'static,
    ) -> Self {
        self.update = Some(Box::new(f));
        self
    }
    pub fn on_commit(mut self, f: impl Fn(&C) -> StartResult + Send + Sync + 'static) -> Self {
        self.commit = Some(Box::new(f));
        self
    }
    fn erase(self) -> Config {
        Config {
            initial: Arc::new(self.initial),
            resolve: self.resolve.map(|f| {
                Box::new(move |v: &Value| Ok(Arc::new(f(typed(v)?)?) as Value)) as Resolve<Value>
            }),
            update: self.update.map(|f| {
                Box::new(move |a: &Value, b: &Value| f(typed(a)?, typed(b)?)) as Decide<Value>
            }),
            commit: self
                .commit
                .map(|f| Box::new(move |v: &Value| f(typed(v)?)) as Commit<Value>),
        }
    }
    pub(crate) fn apply(
        self,
        start: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Apply {
        Apply {
            config: self.erase(),
            body: Body::Sync(Box::new(move |ctx, v| start(ctx, typed(v)?))),
        }
    }
    pub(crate) fn apply_async(
        self,
        start: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Apply {
        Apply {
            config: self.erase(),
            body: Body::Async(Box::new(move |ctx, v| match v.downcast::<C>() {
                Ok(value) => start(ctx, value),
                Err(_) => Box::pin(async { Err("wrong plugin config type".into()) }),
            })),
        }
    }
}
