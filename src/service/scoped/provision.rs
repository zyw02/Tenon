//! A service registration is an authority to edit exactly one slot. The
//! authority is weak. The active and draining assemblies own the objects.
use super::*;
use std::marker::PhantomData;

pub(crate) struct RegistrationKey {
    pub(crate) owner: Weak<TaskOwner>,
    pub(crate) key: ServiceKey,
    export: usize,
    labels: Labels,
    check: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}
impl RegistrationKey {
    fn check(&self) -> bool {
        self.check
            .as_ref()
            .is_none_or(|check| run_component(|| Ok(check())).unwrap_or(false))
    }
}

/// A typed, non-owning capability. Unsetting retains the slot, disposal ends it.
/// A handle cannot be reattached to the next incarnation of a plugin.
pub struct Provision<S> {
    token: Weak<RegistrationKey>,
    marker: PhantomData<fn() -> S>,
}
impl<S> Clone for Provision<S> {
    fn clone(&self) -> Self {
        Self {
            token: self.token.clone(),
            marker: PhantomData,
        }
    }
}

/// Status is distinct from lookup. A present value can temporarily prevent
/// dependency activation while remaining discoverable, as in Service.check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProvisionState {
    Reserved,
    Registered,
    Ready,
    Disposed,
}

#[derive(Clone)]
pub(crate) struct Offer {
    pub(crate) token: Arc<RegistrationKey>,
    pub(crate) value: Option<Arc<Binding>>,
    pub(crate) ready: bool,
    pub(crate) disposed: bool,
}
impl Offer {
    pub(crate) fn owner(&self) -> &'static str {
        self.token
            .owner
            .upgrade()
            .expect("live provider")
            .manifest
            .id
    }
    fn ready_now(&self) -> bool {
        let present = self.value.is_some();
        crate::rules::provision_ready(
            present,
            present && !self.disposed && self.token.check(),
            self.disposed,
        )
    }
    pub(crate) fn status(&self) -> ProvisionState {
        if self.disposed {
            ProvisionState::Disposed
        } else if self.value.is_none() {
            ProvisionState::Reserved
        } else if !self.ready {
            ProvisionState::Registered
        } else {
            ProvisionState::Ready
        }
    }
    pub(crate) fn bind(&self, bindings: &mut Bindings) {
        let key = self.token.key;
        if let Some(value) = &self.value {
            bindings.services.insert(key, Arc::downgrade(value));
        } else {
            bindings.services.remove(&key);
        }
        if !self.ready && self.value.is_some() {
            Arc::make_mut(bindings.unready.get_or_insert_default()).insert(key);
        } else if let Some(keys) = bindings.unready.as_mut() {
            Arc::make_mut(keys).remove(&key);
        }
    }
}
pub(crate) type Offers = BTreeMap<ServiceKey, Offer>;
pub(crate) struct ServiceEdit {
    pub(crate) offer: Offer,
    pub(crate) base: u64,
}
/// Host-only borrow for staging an implementation change in the same slot.
/// Admission ends before commit. A candidate may not edit the live assembly.
#[doc(hidden)]
pub struct ReplacementView {
    owner: Arc<TaskOwner>,
    token: Arc<RegistrationKey>,
    pin: Admission,
}
#[doc(hidden)]
pub struct ReplacementBase {
    token: Weak<RegistrationKey>,
    revision: u64,
}
impl ReplacementView {
    pub fn imports(&self) -> CallContext<'_> {
        CallContext {
            local: View::published(self.token.labels.clone()),
            #[cfg(feature = "scheduling")]
            request: Request::default(),
            invocation: None,
            origin: &self.owner.context,
            owner: &self.owner.manifest,
            bindings: &self.pin.generation().bindings,
            access: ServiceAccess::Preparing,
        }
    }
    pub fn finish(self) -> ReplacementBase {
        ReplacementBase {
            token: Arc::downgrade(&self.token),
            revision: self.pin.generation().revision(),
        }
    }
}
impl ReplacementBase {
    fn matches(&self, offer: &Offer, revision: u64) -> bool {
        self.revision == revision
            && self.token.ptr_eq(&Arc::downgrade(&offer.token))
            && offer.status() == ProvisionState::Ready
    }
    /// A prepared image that adds local registrations needs a full target.
    /// Only the immediate successor of the original live slot may adopt it.
    pub fn can_attach(&self, next: &crate::Context) -> bool {
        let Some(token) = self.token.upgrade() else {
            return false;
        };
        let Some(owner) = token.owner.upgrade() else {
            return false;
        };
        let Some(state) = owner.state.upgrade() else {
            return false;
        };
        next.component() == owner.context.component()
            && next.scope() == owner.context.scope()
            && self.revision.checked_add(1) == Some(next.activation_revision())
            && state
                .lock()
                .expect("kernel state")
                .current_offer(&owner, &token)
                .is_some_and(|(offer, revision)| self.matches(&offer, revision))
    }
}
impl<S: Service> Provision<S> {
    fn current(&self) -> Option<(Offer, u64)> {
        let token = self.token.upgrade()?;
        let owner = token.owner.upgrade()?;
        let state = owner.state.upgrade()?;
        state
            .lock()
            .expect("kernel state")
            .current_offer(&owner, &token)
    }
    pub fn state(&self) -> ProvisionState {
        self.current()
            .map_or(ProvisionState::Disposed, |(slot, _)| slot.status())
    }
    #[doc(hidden)]
    pub fn replacement_view(
        &self,
        control: &crate::PluginControl,
    ) -> Result<ReplacementView, ComponentError> {
        let token = self.token.upgrade().ok_or(CallError::Retired)?;
        let owner = token.owner.upgrade().ok_or(CallError::Retired)?;
        if !control.belongs_to(&owner.context) {
            return Err("replacement requires the registering plugin's control".into());
        }
        let state = owner.state.upgrade().ok_or(CallError::Retired)?;
        let pin = {
            let state = state.lock().expect("kernel state");
            let (_, revision) = state
                .current_offer(&owner, &token)
                .filter(|(offer, _)| offer.status() == ProvisionState::Ready)
                .ok_or(CallError::Retired)?;
            let admission = state.admit_task(&owner)?;
            if admission.generation().revision() != revision {
                return Err(CallError::Retired.into());
            }
            admission
        };
        Ok(ReplacementView { owner, token, pin })
    }
    /// Publish or replace the object atomically. The returning caller never
    /// obtains a pointer to any prior implementation.
    pub async fn set(&self, value: impl Into<Box<S::Api>>) -> StartResult {
        self.set_prepared(value, None).await
    }
    #[doc(hidden)]
    pub async fn set_prepared(
        &self,
        value: impl Into<Box<S::Api>>,
        expected: Option<ReplacementBase>,
    ) -> StartResult {
        let (mut offer, base) = self.current().ok_or("service registration has ended")?;
        if expected.is_some_and(|stamp| !stamp.matches(&offer, base)) {
            return Err(crate::PrepareError::StaleRegistry.into());
        }
        if offer.disposed {
            return Err("service registration has ended".into());
        }
        let owner = offer.token.owner.upgrade().ok_or("provider is gone")?;
        offer.value = Some(Arc::new(Binding {
            branch: None,
            labels: offer.token.labels.clone(),
            owner: owner.manifest.clone(),
            export: offer.token.export,
            instance: owner.clone(),
            service: Box::new(Value::<S>::new(value.into())),
        }));
        offer.ready = offer.ready_now();
        ServiceEdit { offer, base }.submit(&owner).await
    }
    /// Re-evaluate the declared availability predicate outside all kernel locks.
    pub async fn notify(&self) -> Result<bool, ComponentError> {
        let (mut offer, base) = self.current().ok_or("service registration has ended")?;
        if offer.disposed {
            return Err("service registration has ended".into());
        }
        let ready = offer.ready_now();
        if ready == offer.ready {
            return Ok(false);
        }
        let owner = offer.token.owner.upgrade().ok_or("provider is gone")?;
        offer.ready = ready;
        ServiceEdit { offer, base }.submit(&owner).await?;
        Ok(true)
    }
    pub async fn unset(&self) -> Result<bool, ComponentError> {
        self.remove(false).await
    }
    pub async fn dispose(&self) -> Result<bool, ComponentError> {
        self.remove(true).await
    }
    async fn remove(&self, permanent: bool) -> Result<bool, ComponentError> {
        let Some((mut offer, base)) = self.current() else {
            return Ok(false);
        };
        if offer.disposed || (!permanent && offer.value.is_none()) {
            return Ok(false);
        }
        let owner = offer.token.owner.upgrade().ok_or("provider is gone")?;
        offer.ready = false;
        offer.disposed = permanent;
        offer.value = None;
        ServiceEdit { offer, base }.submit(&owner).await?;
        Ok(true)
    }
}

impl StartContext<'_> {
    #[doc(hidden)]
    pub fn register_provision<S: Service>(
        &mut self,
        name: Option<&'static str>,
        value: Option<Box<S::Api>>,
        check: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<Provision<S>, ComponentError> {
        let key = ServiceKey {
            service: S::ID,
            name,
        };
        if self.component.local.branch.is_some() || self.labels.lookup(key).is_some() {
            return Err("a public service slot must belong to its manifest owner".into());
        }
        #[cfg(feature = "scheduling")]
        if self
            .component
            .manifest
            .schedule
            .is_some_and(|p| p.replicas() != 1 || p.elastic())
        {
            return Err(ScheduleError::InvalidConfiguration.into());
        }
        let Some(export) = self.component.manifest.export_position::<S>(key) else {
            return Err(format!("undeclared service {key}").into());
        };
        if self.component.bindings.contains_key(&key) || self.component.local.declares(key) {
            return Err(format!("duplicate service {key}").into());
        }
        if let Some(value) = value {
            self.publish_key::<S>(key, value)?;
        }
        let token = Arc::new(RegistrationKey {
            key,
            export,
            owner: Arc::downgrade(&self.events.owner),
            labels: self.labels.clone(),
            check,
        });
        self.component
            .local
            .slots
            .get_or_insert_default()
            .insert(key, token.clone());
        Ok(Provision {
            token: Arc::downgrade(&token),
            marker: PhantomData,
        })
    }
}
impl Local {
    pub(crate) fn declares(&self, key: ServiceKey) -> bool {
        self.slots.as_ref().is_some_and(|s| s.contains_key(&key))
    }
    pub(crate) fn extract(
        &mut self,
        values: &mut BTreeMap<ServiceKey, Arc<Binding>>,
        offers: &mut Option<Box<Offers>>,
        bindings: &mut Bindings,
    ) {
        let Some(slots) = self.slots.take() else {
            return;
        };
        for (key, token) in *slots {
            let value = values.remove(&key);
            let ready = crate::rules::provision_ready(
                value.is_some(),
                value.is_some() && token.check(),
                false,
            );
            let offer = Offer {
                token,
                value,
                ready,
                disposed: false,
            };
            offer.bind(bindings);
            offers.get_or_insert_default().insert(key, offer);
        }
    }
}
