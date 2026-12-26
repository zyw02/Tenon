//! Computed properties use the ordinary service route and caller's scope.
//! No function pointer to a getter or a setter crosses into another image.
use crate::{
    Call, Ctx, Provision, Result, Setup,
    services::{Client, Contract, Dispatch, Pending, Value, decode, encode},
};
use serde::{Serialize, de::DeserializeOwned};
use std::marker::PhantomData;
include!("../../../../sdk/src/property.rs");

pub trait Property: Contract<Implementation = Accessor<Self::Value>> {
    type Value: Serialize + DeserializeOwned + Send + Sync + 'static;
    const WRITABLE: bool;
}
pub trait Writable: Property {}

impl<T: Serialize + DeserializeOwned + Send + Sync + 'static> Dispatch for Accessor<T> {
    fn check_contract(&self, methods: &[(&str, u8)]) -> Result<()> {
        self.check_setter(methods.contains(&("set", 1)))
    }
    fn invoke<'a>(&'a self, ctx: &'a Ctx<'_, Call>, method: &'a str, value: Value) -> Pending<'a> {
        Box::pin(async move {
            match method {
                "get" => {
                    decode::<()>(value)?;
                    encode((self.get)(ctx)?)
                }
                "set" => {
                    self.set.as_ref().ok_or("read-only property")?(ctx, decode(value)?)?;
                    Ok(Value::Null)
                }
                _ => Err("unknown property operation".into()),
            }
        })
    }
}
pub struct AccessorClient<'a, S: Property>(Client<'a>, PhantomData<fn() -> S>);
impl<'a, S: Property> AccessorClient<'a, S> {
    #[doc(hidden)]
    pub fn from_proxy(proxy: Client<'a>) -> Self {
        Self(proxy, PhantomData)
    }
    pub async fn get(&self) -> Result<S::Value> {
        self.get_async().await
    }
    pub async fn get_async(&self) -> Result<S::Value> {
        decode(self.0.request("get", Value::Null).await?)
    }
}
impl<S: Writable> AccessorClient<'_, S> {
    pub async fn set(&self, value: S::Value) -> Result<()> {
        self.set_async(value).await
    }
    pub async fn set_async(&self, value: S::Value) -> Result<()> {
        decode(self.0.request("set", encode(value)?).await?)
    }
}
impl Ctx<'_, Setup> {
    pub fn accessor<S: Property>(&mut self, property: Accessor<S::Value>) -> Result<()> {
        self.provide::<S>(property.check(S::WRITABLE)?)
    }
    pub fn accessor_with_handle<S: Property>(
        &mut self,
        property: Accessor<S::Value>,
    ) -> Result<Provision<S>> {
        self.provide_with_handle::<S>(property.check(S::WRITABLE)?)
    }
}
