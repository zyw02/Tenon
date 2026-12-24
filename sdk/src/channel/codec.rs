//! Typed adapters discovered from local manifests. Only a compiled contract
//! can decode data, build a service handle, or register a proxy.
use super::*;
use crate::host::{Kernel, KernelBuilder, ServiceSchedule};
use kernel::{RegistrySnapshot, ServiceId, ServiceKey};

/// An endpoint bound to one live generation of a typed provider.
pub trait Inbound: Send + Sync {
    fn run<'a>(
        &'a self,
        msg: ReceivedEnvelope,
        parent: Option<&'a Parent<'_>>,
        deadline: Instant,
    ) -> ServiceFuture<'a, Result<Envelope>>;
    fn cancel(&self, msg: &[u8]) -> Result<bool>;
    fn shutdown(&self);
    fn current(&self) -> bool;
}

impl<S: WireService> Inbound for Endpoint<S> {
    fn run<'a>(
        &'a self,
        msg: ReceivedEnvelope,
        parent: Option<&'a Parent<'_>>,
        deadline: Instant,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        let opt = CallOptions::default().with_deadline(deadline);
        Box::pin(async move {
            match parent {
                None => self.receive_decoded(msg, opt).await,
                Some(p) => self.receive_callback_decoded(msg, opt, p).await,
            }
        })
    }
    fn cancel(&self, frame: &[u8]) -> Result<bool> {
        self.cancel(frame)
    }
    fn shutdown(&self) {
        self.shutdown();
    }
    fn current(&self) -> bool {
        self.load().is_ok()
    }
}

pub struct ProxyBinding {
    pub local: Identity,
    pub peer: Identity,
    pub remote_name: Option<String>,
    pub transport: Arc<dyn Exchange>,
}
type Bind = fn(
    &Kernel,
    &RegistrySnapshot,
    Option<&'static str>,
    Identity,
    Identity,
    &[&str],
) -> Result<Arc<dyn Inbound>>;
type Register =
    fn(&mut KernelBuilder, &'static str, Option<&'static str>, ServiceSchedule) -> Result<()>;
type Invoke = for<'a, 'c> fn(
    &'a crate::Ctx<'c, crate::Call>,
    &'a str,
    Value,
) -> ServiceFuture<'a, Result<Value>>;

/// Host-side descriptor. The vtable originates in the SDK macro, never in a
/// remote manifest. Names, versions and method grants are checked separately.
#[derive(Clone, Copy)]
pub struct ServiceCodec {
    pub id: ServiceId,
    pub minor: u16,
    pub methods: &'static [&'static str],
    pub arities: &'static [(&'static str, u8)],
    pub sync_methods: &'static [&'static str],
    pub marker: std::any::TypeId,
    pub bind: Bind,
    pub register: Register,
    pub(crate) signatures: &'static [(&'static str, &'static str)],
    pub(crate) present: fn(&crate::Ctx<'_, crate::Call>) -> Result<bool>,
    pub(crate) invoke: Invoke,
}
impl ServiceCodec {
    pub const fn of<S: WireService>() -> Self
    where
        Box<S::Api>: From<Remote<S>>,
    {
        Self {
            id: S::ID,
            minor: S::MINOR,
            methods: S::METHODS,
            arities: S::ARITIES,
            sync_methods: S::SYNC_METHODS,
            marker: std::any::TypeId::of::<S>(),
            signatures: S::LOOKUP_SIGNATURES,
            present: |ctx| Ok(ctx.0.get::<S>()?.is_some()),
            invoke: S::invoke_declared,
            bind: |k, s, name, local, remote, methods| {
                let h = match name {
                    None => k.service_at::<S>(s)?,
                    Some(n) => k.service_named_at::<S>(s, n)?,
                }
                .ok_or("service no longer available")?;
                Ok(Arc::new(Endpoint::bind(h, local, remote, methods)?))
            },
            register: |b, id, name, schedule| {
                let m = crate::Manifest::new(id).scheduled(schedule);
                let m = match name {
                    Some(n) => m.provide_named::<S>(n, S::MINOR),
                    None => m.provide::<S>(S::MINOR),
                };
                b.register_configured::<ProxyBinding>(m, move |c, binding| {
                    if c.plugin().scope() != binding.local.scope {
                        return Err("proxy in wrong scope".into());
                    }
                    let proxy = Remote::<S> {
                        transport: binding.transport.clone(),
                        local: binding.local.clone(),
                        peer: binding.peer.clone(),
                        name: binding.remote_name.clone(),
                        marker: Default::default(),
                    };
                    match name {
                        Some(n) => c.provide_named::<S>(n, proxy.into()),
                        None => c.provide::<S>(proxy.into()),
                    }
                })?;
                Ok(())
            },
        }
    }

    /// Read the codecs of all registered native components, before selecting
    /// a target. A codec permits binding only when its provider is live.
    pub fn collect(builder: &KernelBuilder) -> Result<BTreeMap<ServiceKey, Self>> {
        let mut all = BTreeMap::<ServiceKey, Self>::new();
        for m in builder.manifests() {
            let provides = m.exports.iter().map(|e| (e.key(), e.codec::<Self>()));
            let requires = m
                .imports
                .iter()
                .filter(|i| !i.is_group())
                .map(|i| (i.key(), i.codec::<Self>()));
            for (key, codec) in provides.chain(requires) {
                let Some(&codec) = codec else { continue };
                if key.service != codec.id
                    || all
                        .insert(key, codec)
                        .is_some_and(|prev| prev.marker != codec.marker)
                {
                    return Err(format!("conflicting wire types for {key}").into());
                }
            }
        }
        Ok(all)
    }
}
