//! A handle controls the registration of one declared service in one
//! activation. It never owns the implementation or extends the image lifetime.
use crate::{
    Ctx, Result, ServiceFuture, Setup, StartResult,
    services::{Contract, Dispatch, Shape, View, checked_dispatch},
};
use std::{
    marker::PhantomData,
    sync::{Arc, OnceLock},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvisionState {
    Reserved,
    Registered,
    Ready,
    Disposed,
}
pub enum Edit {
    Notify,
    Unset,
    Dispose,
}
pub trait Registration: Send + Sync {
    fn state(&self) -> ProvisionState;
    fn edit(&self, change: Edit) -> ServiceFuture<'_, Result<bool>>;
    fn set(&self, value: Box<dyn Dispatch>) -> ServiceFuture<'_, StartResult>;
}
pub type Link = Arc<OnceLock<Box<dyn Registration>>>;
pub type Check = Box<dyn Fn() -> bool + Send + Sync>;
pub struct Offer {
    pub link: Link,
    pub check: Option<Check>,
    pub reserved: bool,
}
pub struct Provision<S>(Link, PhantomData<fn() -> S>);
impl<S> Clone for Provision<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), PhantomData)
    }
}
impl<S: Contract> Provision<S> {
    pub fn state(&self) -> ProvisionState {
        self.0
            .get()
            .map_or(ProvisionState::Disposed, |slot| slot.state())
    }
    pub async fn set(&self, value: impl Into<S::Implementation>) -> StartResult {
        self.0
            .get()
            .ok_or("registration not attached")?
            .set(checked_dispatch::<S>(value.into())?)
            .await
    }
    pub async fn notify(&self) -> Result<bool> {
        self.0
            .get()
            .ok_or("registration not attached")?
            .edit(Edit::Notify)
            .await
    }
    pub async fn unset(&self) -> Result<bool> {
        match self.0.get() {
            Some(slot) => slot.edit(Edit::Unset).await,
            None => Ok(false),
        }
    }
    pub async fn dispose(&self) -> Result<bool> {
        match self.0.get() {
            Some(slot) => slot.edit(Edit::Dispose).await,
            None => Ok(false),
        }
    }
}
impl Ctx<'_, Setup> {
    pub fn reserve_service<S: Contract>(&mut self) -> Result<Provision<S>> {
        self.provision::<S>(None, None, None)
    }
    pub fn provide_with_handle<S: Contract>(
        &mut self,
        value: impl Into<S::Implementation>,
    ) -> Result<Provision<S>> {
        self.provision::<S>(None, Some(value.into()), None)
    }
    pub fn provide_checked<S: Contract>(
        &mut self,
        value: impl Into<S::Implementation>,
        check: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Provision<S>> {
        self.provision::<S>(None, Some(value.into()), Some(Box::new(check)))
    }
    pub fn provide_named_with_handle<S: Contract>(
        &mut self,
        name: &'static str,
        value: impl Into<S::Implementation>,
    ) -> Result<Provision<S>> {
        self.provision::<S>(Some(name), Some(value.into()), None)
    }
    fn provision<S: Contract>(
        &mut self,
        name: Option<&'static str>,
        value: Option<S::Implementation>,
        check: Option<Check>,
    ) -> Result<Provision<S>> {
        let View::Setup(state, scopes) = &mut self.0 else {
            unreachable!()
        };
        let mut shape = Shape::of::<S>();
        if let Some(name) = name {
            shape.key = super::services::named(S::KEY, name)?;
        }
        if state.child
            || scopes.iter().any(|(s, _)| s.key == shape.key)
            || !state.description.provide.contains(&shape)
            || state.entries.contains_key(&shape.key)
            || state.offers.contains_key(&shape.key)
            || state
                .description
                .scheduling
                .is_some_and(|p| p.replication != crate::Replication::Singleton)
        {
            return Err(format!(
                "undeclared, private, replicated or duplicate service {}",
                shape.key
            ));
        }
        let value = value.map(checked_dispatch::<S>).transpose()?;
        let link = Link::default();
        state.offers.insert(
            shape.key.clone(),
            Offer {
                link: link.clone(),
                check,
                reserved: value.is_none(),
            },
        );
        if let Some(value) = value {
            state.entries.insert(shape.key.clone(), self.2.bind(value));
        }
        if !scopes.is_empty() {
            state.export_scopes.insert(shape.key, scopes.clone());
        }
        Ok(Provision(link, PhantomData))
    }
}
