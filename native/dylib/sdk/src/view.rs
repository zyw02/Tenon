//! Local scopes stay in one image. Only explicitly selected per-service
//! settings and alias requests are carried across a single call boundary.
use crate::{
    Call, Ctx, Result, Setup, StartResult,
    services::{Contract, Dispatch, Pending, Value, View},
};
use std::{
    any::Any,
    marker::PhantomData,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct InstanceId {
    pub owner: &'static str,
    pub scope: Arc<str>,
    pub revision: u64,
    pub token: Arc<()>,
}
impl InstanceId {
    pub fn component(&self) -> &'static str {
        self.owner
    }
    pub fn scope(&self) -> &str {
        &self.scope
    }
    pub fn activation_revision(&self) -> u64 {
        self.revision
    }
    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.token, &other.token)
    }
}
pub trait Cancel: Send + Sync {
    fn is_cancelled(&self) -> bool;
}

pub struct Ticks<'a, 'call> {
    ctx: &'a Ctx<'call, Call>,
    delay: Duration,
    at: Instant,
}
impl Ticks<'_, '_> {
    pub async fn next(&mut self) -> StartResult {
        self.ctx.wait_for(self.at).await?;
        self.at = due(self.delay)?;
        Ok(())
    }
}
fn due(delay: Duration) -> Result<Instant> {
    Instant::now()
        .checked_add(delay)
        .ok_or_else(|| "invalid delay".into())
}
impl<'call> Ctx<'call, Call> {
    pub async fn timeout(&self, delay: Duration) -> StartResult {
        self.wait_for(due(delay)?).await
    }
    pub async fn sleep(&self, delay: Duration) -> StartResult {
        self.timeout(delay).await
    }
    pub fn interval(&self, delay: Duration) -> Result<Ticks<'_, 'call>> {
        if delay.is_zero() {
            return Err("zero interval".into());
        }
        Ok(Ticks {
            ctx: self,
            delay,
            at: due(delay)?,
        })
    }
    #[inline(never)]
    fn wait_for(&self, until: Instant) -> crate::ServiceFuture<'_, StartResult> {
        // Both callers are async and invoke this helper on poll. Keep the
        // channel state in the resident SDK, only for owner-thread waits.
        if self.cancelled() {
            return Box::pin(std::future::ready(Err(
                "call cancelled or deadline exceeded".into(),
            )));
        }
        let deadline = self.deadline();
        let View::Owner(path, ..) = &self.0 else {
            return match self.portal() {
                Ok(portal) => portal.wait_until(until, deadline),
                Err(error) => Box::pin(std::future::ready(Err(error))),
            };
        };
        Box::pin(async move {
            let (result, rx) = tokio::sync::oneshot::channel();
            path.tx
                .as_ref()
                .ok_or("no active invocation")?
                .send(crate::services::Invocation::Wait {
                    until,
                    deadline,
                    result,
                })
                .await
                .map_err(|_| "call ended")?;
            rx.await.map_err(|_| "call ended")?
        })
    }
}
pub struct CallInfo {
    pub instance: InstanceId,
    pub caller: Option<InstanceId>,
    pub request_id: Option<String>,
    pub revision: Option<u64>,
    pub replica: usize,
    pub deadline: Option<Instant>,
    pub tags: Option<Arc<Tags>>,
    pub issuer: Option<String>,
    pub principal: Option<crate::routing::affinity::Principal>,
    pub binding: Option<crate::routing::affinity::Binding>,
}

pub trait Setting: 'static {
    type Value: Send + Sync + 'static;
    fn merge(values: &[&Self::Value]) -> Self::Value;
}
pub trait ServicePolicy: Setting {
    type Service: Contract;
    const KEY: &'static str = "";
}
fn policy_key<P: ServicePolicy>() -> &'static str {
    if !P::KEY.is_empty() {
        return P::KEY;
    }
    let name = std::any::type_name::<P>();
    name.split_once("::").map_or(name, |(_, tail)| tail)
}

#[derive(Default)]
pub struct Tags {
    pub service: String,
    pub alias: Option<String>,
    pub policies: Vec<(String, Value)>,
}
#[derive(Default)]
pub struct Options {
    pub deadline: Option<Instant>,
    pub principal: Option<Arc<crate::routing::affinity::Principal>>,
    pub bytes: Option<usize>,
    pub tags: Option<Arc<Tags>>,
}
enum Entry {
    Principal(Arc<crate::routing::affinity::Principal>),
    Metadata(Box<dyn Any + Send + Sync>),
    Policy(&'static str, &'static str, Result<Value>),
    Deadline(Instant),
    Charge(usize),
}
struct Layer(Entry, Layers);
#[derive(Clone, Default)]
pub struct Layers(Option<Arc<Layer>>);
impl Layers {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }
    fn append(&self, item: Entry) -> Self {
        Self(Some(Arc::new(Layer(item, self.clone()))))
    }
    fn iter(&self) -> impl Iterator<Item = &Entry> {
        std::iter::successors(self.0.as_deref(), |node| node.1.0.as_deref()).map(|node| &node.0)
    }
    fn policy<P: ServicePolicy>(&self, value: P::Value) -> Self
    where
        P::Value: serde::Serialize,
    {
        self.append(Entry::Policy(
            P::Service::KEY,
            policy_key::<P>(),
            crate::services::encode(value),
        ))
    }
    pub(crate) fn issued(&self) -> Option<&crate::routing::affinity::Principal> {
        self.iter().find_map(|entry| match entry {
            Entry::Principal(value) => Some(value.as_ref()),
            _ => None,
        })
    }
    pub(crate) fn issue(&self, value: crate::routing::affinity::Principal) -> Self {
        self.append(Entry::Principal(Arc::new(value)))
    }
    fn due(&self) -> Option<Instant> {
        self.iter()
            .filter_map(|e| {
                if let Entry::Deadline(d) = e {
                    Some(*d)
                } else {
                    None
                }
            })
            .min()
    }
    pub(crate) fn options(&self, key: &str, alias: Option<&str>) -> Result<Options> {
        if self.0.is_none() && alias.is_none() {
            return Ok(Options::default());
        }
        let mut result = Options::default();
        let service = key.split_once('#').map_or(key, |(base, _)| base);
        let mut policies = Vec::new();
        for item in self.iter() {
            match item {
                Entry::Policy(dest, name, value) if *dest == service => {
                    policies.push((name.to_string(), value.clone()?))
                }
                Entry::Deadline(d) => {
                    result.deadline = Some(result.deadline.map_or(*d, |prev| prev.min(*d)))
                }
                Entry::Principal(value) => result.principal = Some(value.clone()),
                Entry::Charge(n) if result.bytes.is_none() => result.bytes = Some(*n),
                _ => {}
            }
        }
        if alias.is_some() || !policies.is_empty() {
            policies.reverse();
            result.tags = Some(Arc::new(Tags {
                service: service.to_owned(),
                alias: alias.map(str::to_owned),
                policies,
            }));
        }
        Ok(result)
    }
    pub(crate) fn bind(&self, inner: Box<dyn Dispatch>) -> Box<dyn Dispatch> {
        if self.0.is_none() {
            inner
        } else {
            Box::new(Decorated(inner, self.clone()))
        }
    }
}
struct Decorated(Box<dyn Dispatch>, Layers);
impl Dispatch for Decorated {
    fn needs_port(&self) -> bool {
        self.0.needs_port()
    }
    fn invoke<'a>(
        &'a self,
        ctx: &'a Ctx<'_, Call>,
        method: &'a str,
        payload: Value,
    ) -> Pending<'a> {
        Box::pin(async move {
            let ctx = ctx.decorated(self.1.clone());
            self.0.invoke(&ctx, method, payload).await
        })
    }
}
impl<P> Ctx<'_, P> {
    pub fn meta<T: 'static>(&self) -> Option<&T> {
        self.2.iter().find_map(|e| match e {
            Entry::Metadata(value) => value.downcast_ref(),
            _ => None,
        })
    }
}
impl Ctx<'_, Setup> {
    fn decorated(&mut self, layers: Layers) -> Ctx<'_, Setup> {
        let View::Setup(s, path) = &mut self.0 else {
            unreachable!()
        };
        Ctx(View::Setup(s, path.clone()), PhantomData, layers)
    }
    pub fn extend<T: Send + Sync + 'static>(&mut self, value: T) -> Ctx<'_, Setup> {
        self.decorated(self.2.append(Entry::Metadata(Box::new(value))))
    }
    pub fn intercept<P: ServicePolicy>(&mut self, value: P::Value) -> Ctx<'_, Setup>
    where
        P::Value: serde::Serialize,
    {
        self.decorated(self.2.policy::<P>(value))
    }
}
impl Ctx<'_, Call> {
    pub(crate) fn decorated(&self, layers: Layers) -> Ctx<'_, Call> {
        let view = match &self.0 {
            View::Owner(p, r, s) => View::Owner(p, r.clone(), s.clone()),
            View::Invalid(c, e) => View::Invalid(c.clone(), e.clone()),
            _ => View::Borrowed(self.portal().expect("call view")),
        };
        Ctx(view, PhantomData, layers)
    }
    pub fn extend<T: Send + Sync + 'static>(&self, value: T) -> Ctx<'_, Call> {
        self.decorated(self.2.append(Entry::Metadata(Box::new(value))))
    }
    pub fn intercept<P: ServicePolicy>(&self, value: P::Value) -> Ctx<'_, Call>
    where
        P::Value: serde::Serialize,
    {
        self.decorated(self.2.policy::<P>(value))
    }
    fn tags(&self) -> Option<&Tags> {
        match &self.0 {
            View::Owner(p, ..) => p.info.tags.as_deref(),
            _ => self.portal().ok()?.tags(),
        }
    }
    pub fn resolve_intercept<P: ServicePolicy>(&self) -> Result<P::Value>
    where
        P::Value: serde::de::DeserializeOwned,
    {
        let mut values = Vec::new();
        if let Some(tags) = self.tags() {
            if tags.service != P::Service::KEY {
                return Err("policy belongs to a different service".into());
            }
            for (name, item) in &tags.policies {
                if name == policy_key::<P>() {
                    values.push(crate::services::decode::<P::Value>(item.clone())?);
                }
            }
        }
        Ok(P::merge(&values.iter().collect::<Vec<_>>()))
    }
    pub fn instance_id(&self) -> InstanceId {
        match &self.0 {
            View::Owner(p, ..) => p.info.instance.clone(),
            View::Invalid(id, _) => id.clone(),
            _ => self.portal().expect("active call").instance_id(),
        }
    }
    pub fn plugin_instance(&self) -> InstanceId {
        self.instance_id()
    }
    pub fn caller(&self) -> Option<InstanceId> {
        match &self.0 {
            View::Owner(p, ..) => p.info.caller.clone(),
            _ => self.portal().ok()?.caller(),
        }
    }
    pub fn revision(&self) -> Option<u64> {
        match &self.0 {
            View::Owner(p, ..) => p.info.revision,
            _ => self.portal().ok()?.revision(),
        }
    }
    pub fn request_id(&self) -> Option<&str> {
        match &self.0 {
            View::Owner(p, ..) => p.info.request_id.as_deref(),
            _ => self.portal().ok()?.request_id(),
        }
    }
    pub fn replica(&self) -> usize {
        match &self.0 {
            View::Owner(p, ..) => p.info.replica,
            _ => self.portal().map_or(0, |p| p.replica()),
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        let host = match &self.0 {
            View::Owner(p, ..) => p.info.deadline,
            _ => self.portal().ok()?.deadline(),
        };
        host.into_iter().chain(self.2.due()).min()
    }
    pub fn cancelled(&self) -> bool {
        self.deadline().is_some_and(|d| Instant::now() >= d)
            || match &self.0 {
                View::Owner(p, ..) => p.cancellation.as_ref().is_some_and(|c| c.is_cancelled()),
                _ => self.portal().ok().is_none_or(|p| p.cancelled()),
            }
    }
    fn limited(&self, timeout: Option<Duration>, bytes: Option<usize>) -> Ctx<'_, Call> {
        if let Ok(portal) = self.portal() {
            return Ctx(
                View::Derived(portal.limited(timeout, bytes)),
                PhantomData,
                self.2.clone(),
            );
        }
        let mut layers = self.2.clone();
        if let Some(at) = timeout.and_then(|d| Instant::now().checked_add(d)) {
            layers = layers.append(Entry::Deadline(at));
        }
        if let Some(n) = bytes {
            layers = layers.append(Entry::Charge(n));
        }
        self.decorated(layers)
    }
    pub fn with_timeout(&self, delta: Duration) -> Ctx<'_, Call> {
        self.limited(Some(delta), None)
    }
    pub fn with_payload_bytes(&self, bytes: usize) -> Ctx<'_, Call> {
        self.limited(None, Some(bytes))
    }

    #[doc(hidden)]
    pub fn check_mixin(&self, expected: Option<&str>) -> StartResult {
        let Some(name) = self.tags().and_then(|t| t.alias.as_deref()) else {
            return Ok(());
        };
        if expected == Some(name)
            && self
                .meta::<Arc<Enabled>>()
                .is_some_and(|v| v.active.load(Ordering::Acquire) && v.names.contains(&name))
        {
            return Ok(());
        }
        Err(format!("inactive mixin {name}"))
    }
}
struct Enabled {
    active: AtomicBool,
    names: Vec<&'static str>,
}
pub struct Mixin(Weak<Enabled>);
impl Mixin {
    pub fn dispose(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|x| x.active.swap(false, Ordering::AcqRel))
    }
}
impl Ctx<'_, Setup> {
    pub fn mixin<S: Contract>(
        &mut self,
        source: impl Into<S::Implementation>,
        names: &[&str],
    ) -> Result<Mixin> {
        if names.is_empty() || names.len() > S::SCOPED_MIXINS.len() {
            return Err("expected a non-empty subset of scoped mixins".into());
        }
        let mut found = Vec::new();
        for name in names {
            let alias = S::SCOPED_MIXINS
                .iter()
                .copied()
                .find(|s| s == name)
                .ok_or("unknown mixin")?;
            if found.contains(&alias) {
                return Err("duplicate mixin".into());
            }
            found.push(alias);
        }
        let active = Arc::new(Enabled {
            active: AtomicBool::new(true),
            names: found,
        });
        let handle = Mixin(Arc::downgrade(&active));
        self.extend(active).provide::<S>(source)?;
        Ok(handle)
    }
}
