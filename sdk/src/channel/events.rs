//! Type erasure at the host boundary only. Local plugins use the original
//! typed ctx listener API, including the real borrowed waterfall continuation.
use crate::{
    Call, Ctx, Event, Manifest, Result, ServiceFuture, Setup,
    events::{AsyncWaterfall, Bail, Emit, Parallel, Serial, Waterfall},
};
use kernel::{TopicContract, TopicId};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{any::TypeId, sync::Arc};

pub type Reply = Result<Option<Value>>;
pub type Next<'a> = Box<dyn FnOnce() -> Result<Value> + 'a>;
pub type AsyncNext<'a> = ServiceFuture<'a, Result<Value>>;

/// A port is bound to one contract and a connection scope. None means
/// continue. Some(null) is distinct from continuing.
pub trait EventPort: Send + Sync + 'static {
    fn notify(&self, payload: Value) -> Result<()>;
    fn call<'a>(
        self: Arc<Self>,
        ctx: &'a Ctx<'a, Call>,
        payload: Value,
        next: Option<AsyncNext<'a>>,
    ) -> ServiceFuture<'a, Reply>;
    fn call_sync(&self, ctx: &Ctx<'_, Call>, payload: Value, next: Option<Next<'_>>) -> Reply;
}
/// Supplied only when the caller has granted a live single-use continuation.
pub trait Resume: Send + Sync {
    fn resume<'a>(&'a self, ctx: &'a Ctx<'a, Call>) -> AsyncNext<'a>;
    fn resume_sync(&self, ctx: &Ctx<'_, Call>) -> Result<Value>;
}

type Attach = fn(&mut Ctx<'_, Setup>, Arc<dyn EventPort>) -> Result<()>;
type Invoke =
    for<'a> fn(&'a Ctx<'a, Call>, Value, Option<&'a dyn Resume>) -> ServiceFuture<'a, Reply>;
#[derive(Clone, Copy)]
pub struct EventCodec {
    pub marker: TypeId,
    pub topic: &'static str,
    pub major: u16,
    pub minor: u16,
    pub mode: &'static str,
    pub declare: fn(Manifest, bool, bool) -> Manifest,
    pub attach: Attach,
    pub invoke: Invoke,
}
impl EventCodec {
    pub const fn of<E: Event>() -> Self
    where
        E::Mode: TransportMode<E>,
    {
        Self {
            marker: TypeId::of::<E>(),
            topic: E::ID.name,
            major: E::ID.major,
            minor: E::MINOR,
            mode: E::Mode::NAME,
            declare: |mut m, send, receive| {
                if send {
                    m = m.observes::<E>()
                }
                if receive {
                    m = m.emits::<E>()
                }
                m
            },
            attach: E::Mode::attach,
            invoke: E::Mode::invoke,
        }
    }
}

type AttachNamedEvent = fn(TopicId, &mut Ctx<'_, Setup>, Arc<dyn EventPort>) -> Result<()>;
type InvokeNamedEvent = for<'a> fn(
    TopicId,
    &'a Ctx<'a, Call>,
    Value,
    Option<&'a dyn Resume>,
) -> ServiceFuture<'a, Reply>;

/// Approved resident topic for a dynamically loaded event. Its name and
/// version are bound once by the host. Dispatch still goes through ctx.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct NamedEventCodec {
    pub marker: TypeId,
    pub contract: TopicContract,
    pub minor: u16,
    pub mode: &'static str,
    attach: AttachNamedEvent,
    invoke: InvokeNamedEvent,
}

impl NamedEventCodec {
    pub fn at<E: Event>(id: TopicId, minor: u16) -> Self
    where
        E::Mode: TransportMode<E>,
    {
        Self {
            marker: TypeId::of::<E>(),
            contract: TopicContract::at::<E>(id, minor),
            minor,
            mode: E::Mode::NAME,
            attach: E::Mode::attach_at,
            invoke: E::Mode::invoke_at,
        }
    }
    pub fn attach(&self, ctx: &mut Ctx<'_, Setup>, port: Arc<dyn EventPort>) -> Result<()> {
        (self.attach)(self.contract.id(), ctx, port)
    }
    pub fn invoke<'a>(
        &self,
        ctx: &'a Ctx<'a, Call>,
        payload: Value,
        next: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        (self.invoke)(self.contract.id(), ctx, payload, next)
    }
}

#[doc(hidden)]
pub trait TransportMode<E: Event> {
    const NAME: &'static str;
    fn attach(c: &mut Ctx<'_, Setup>, t: Arc<dyn EventPort>) -> Result<()> {
        Self::attach_at(E::ID, c, t)
    }
    fn invoke<'a>(
        c: &'a Ctx<'a, Call>,
        v: Value,
        next: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        Self::invoke_at(E::ID, c, v, next)
    }
    fn attach_at(id: TopicId, c: &mut Ctx<'_, Setup>, t: Arc<dyn EventPort>) -> Result<()>;
    fn invoke_at<'a>(
        id: TopicId,
        c: &'a Ctx<'a, Call>,
        v: Value,
        next: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply>;
}
impl<E: Event<Mode = Emit>> TransportMode<E> for Emit
where
    E::Payload: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "emit";
    fn attach_at(id: TopicId, c: &mut Ctx<'_, Setup>, t: Arc<dyn EventPort>) -> Result<()> {
        c.on_with_ctx_options_at::<E>(id, crate::EventOptions::default(), move |_, p| {
            t.notify(serde_json::to_value(p)?)
        })?;
        Ok(())
    }
    fn invoke_at<'a>(
        id: TopicId,
        c: &'a Ctx<'a, Call>,
        v: Value,
        _: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            c.emit_at::<E>(id, &serde_json::from_value(v)?)?;
            Ok(None)
        })
    }
}
impl<E: Event<Mode = Parallel>> TransportMode<E> for Parallel
where
    E::Payload: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "parallel";
    fn attach_at(id: TopicId, c: &mut Ctx<'_, Setup>, t: Arc<dyn EventPort>) -> Result<()> {
        c.on_with_ctx_options_at::<E>(id, crate::EventOptions::default(), move |ctx, p| {
            let t = t.clone();
            Box::pin(async move {
                t.call(ctx, serde_json::to_value(p)?, None).await?;
                Ok(())
            })
        })?;
        Ok(())
    }
    fn invoke_at<'a>(
        id: TopicId,
        c: &'a Ctx<'a, Call>,
        v: Value,
        _: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            c.parallel_at::<E>(id, &serde_json::from_value(v)?).await?;
            Ok(None)
        })
    }
}
impl<E: Event<Mode = Serial>> TransportMode<E> for Serial
where
    E::Payload: Serialize + DeserializeOwned,
    E::Value: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "serial";
    fn attach_at(id: TopicId, c: &mut Ctx<'_, Setup>, t: Arc<dyn EventPort>) -> Result<()> {
        c.on_with_ctx_options_at::<E>(id, crate::EventOptions::default(), move |ctx, p| {
            let t = t.clone();
            Box::pin(async move {
                Ok(t.call(ctx, serde_json::to_value(p)?, None)
                    .await?
                    .map(serde_json::from_value)
                    .transpose()?)
            })
        })?;
        Ok(())
    }
    fn invoke_at<'a>(
        id: TopicId,
        c: &'a Ctx<'a, Call>,
        v: Value,
        _: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            Ok(c.serial_at::<E>(id, &serde_json::from_value(v)?)
                .await?
                .map(serde_json::to_value)
                .transpose()?)
        })
    }
}
impl<E: Event<Mode = Bail>> TransportMode<E> for Bail
where
    E::Payload: Serialize + DeserializeOwned,
    E::Value: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "bail";
    fn attach_at(id: TopicId, c: &mut Ctx<'_, Setup>, t: Arc<dyn EventPort>) -> Result<()> {
        c.on_with_ctx_options_at::<E>(id, crate::EventOptions::default(), move |ctx, p| {
            Ok(t.call_sync(ctx, serde_json::to_value(p)?, None)?
                .map(serde_json::from_value)
                .transpose()?)
        })?;
        Ok(())
    }
    fn invoke_at<'a>(
        id: TopicId,
        c: &'a Ctx<'a, Call>,
        v: Value,
        _: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            Ok(c.bail_at::<E>(id, &serde_json::from_value(v)?)?
                .map(serde_json::to_value)
                .transpose()?)
        })
    }
}
impl<E: Event<Mode = AsyncWaterfall>> TransportMode<E> for AsyncWaterfall
where
    E::Payload: Serialize + DeserializeOwned,
    E::Value: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "waterfall";
    fn attach_at(id: TopicId, c: &mut Ctx<'_, Setup>, t: Arc<dyn EventPort>) -> Result<()> {
        c.on_with_ctx_options_at::<E>(id, crate::EventOptions::default(), move |ctx, step| {
            let t = t.clone();
            Box::pin(async move {
                let next = Box::pin(async move { Ok(serde_json::to_value(step.next().await?)?) });
                let result = t
                    .call(ctx, serde_json::to_value(step.payload)?, Some(next))
                    .await?
                    .ok_or("missing waterfall reply")?;
                Ok(serde_json::from_value(result)?)
            })
        })?;
        Ok(())
    }
    fn invoke_at<'a>(
        id: TopicId,
        c: &'a Ctx<'a, Call>,
        v: Value,
        next: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            let next = next.ok_or("missing waterfall continuation")?;
            let payload = serde_json::from_value(v)?;
            let value = c
                .waterfall_async_at::<E>(id, &payload, || {
                    Box::pin(async move { Ok(serde_json::from_value(next.resume(c).await?)?) })
                })
                .await?;
            Ok(Some(serde_json::to_value(value)?))
        })
    }
}
impl<E: Event<Mode = Waterfall>> TransportMode<E> for Waterfall
where
    E::Payload: Serialize + DeserializeOwned,
    E::Value: Serialize + DeserializeOwned,
{
    const NAME: &'static str = "waterfall";
    fn attach_at(id: TopicId, c: &mut Ctx<'_, Setup>, t: Arc<dyn EventPort>) -> Result<()> {
        c.on_with_ctx_options_at::<E>(id, crate::EventOptions::default(), move |ctx, step| {
            let next = Box::new(move || Ok(serde_json::to_value(step.next()?)?));
            let result = t
                .call_sync(ctx, serde_json::to_value(step.payload)?, Some(next))?
                .ok_or("missing waterfall reply")?;
            Ok(serde_json::from_value(result)?)
        })?;
        Ok(())
    }
    fn invoke_at<'a>(
        id: TopicId,
        c: &'a Ctx<'a, Call>,
        v: Value,
        next: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        Box::pin(async move {
            let next = next.ok_or("missing waterfall continuation")?;
            let value = c.waterfall_at::<E>(id, &serde_json::from_value(v)?, || {
                Ok(serde_json::from_value(next.resume_sync(c)?)?)
            })?;
            Ok(Some(serde_json::to_value(value)?))
        })
    }
}
