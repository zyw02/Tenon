use super::*;
use kernel::{Context, InvocationGrant, RegistrySnapshot};
use plugin_sdk::affinity::{
    Admission, BindingHandoffService, BindingRecoveryService, BindingStoreService, HandoffStep,
    Retirement,
};
use std::sync::atomic::{AtomicU8, Ordering};
/// Stop new admissions on this export. Already admitted invocations
/// keep their normal scheduler lifetime and cancellation semantics.
#[derive(Clone, Default)]
pub struct Drain {
    level: Arc<AtomicU8>,
    activations: Arc<Mutex<BTreeMap<InstanceId, Arc<handoff::Flights>>>>,
    on_drain: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Local state of one exact export activation. A zero directory seal closes
/// its local pin gate permanently. The pins that entered earlier may remain.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RetirementStatus {
    pub instance: InstanceId,
    pub retiring: bool,
    pub seal: Option<Retirement>,
    pub bound_calls: usize,
    pub admission_closed: bool,
}

const OPEN: u8 = 0;
const EXISTING_ONLY: u8 = 1;
const CLOSED: u8 = 2;

impl Drain {
    pub(super) fn notifying(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            on_drain: Some(Arc::new(wake)),
            ..Self::default()
        }
    }

    fn advance(&self, next: u8) {
        // Only the first transition changes the discovery view. Renewing
        // a hint cannot reopen the gate or invalidate an existing lease.
        if self.level.fetch_max(next, Ordering::AcqRel) == OPEN
            && let Some(wake) = &self.on_drain
        {
            wake();
        }
    }

    pub fn begin(&self) {
        self.advance(CLOSED);
    }

    /// Reject unbound calls and new bindings. Existing bindings may continue.
    pub fn stop_new_bindings(&self) {
        self.advance(EXISTING_ONLY);
    }

    fn draining(&self) -> bool {
        self.level.load(Ordering::Acquire) == CLOSED
    }

    pub(super) fn accepting_bindings(&self) -> bool {
        self.level.load(Ordering::Acquire) == OPEN
            && !lock(&self.activations).values().any(|f| f.retiring())
    }

    /// Local control plane only. No key, caller or tenant data.
    pub fn activations(&self) -> Vec<InstanceId> {
        lock(&self.activations).keys().cloned().collect()
    }

    pub fn retirement_status(&self) -> Vec<RetirementStatus> {
        lock(&self.activations)
            .iter()
            .map(|(id, flights)| flights.retirement(id.clone()))
            .collect()
    }

    /// Stop assigning one exact activation. Pair this local gate with
    /// the directory's seal before taking an authoritative inventory.
    pub fn retire(&self, instance: &InstanceId) -> Result<()> {
        let changed = lock(&self.activations)
            .get(instance)
            .ok_or(AffinityError::Stale)?
            .retire();
        if changed && let Some(wake) = &self.on_drain {
            wake();
        }
        Ok(())
    }

    /// Apply a trusted seal receipt to the same retiring activation. When
    /// all its keys have left, stop even stale lookups before counting the
    /// earlier calls that still need to finish. This operation is monotone.
    pub fn confirm_retirement(&self, report: &Retirement) -> Result<usize> {
        Ok(lock(&self.activations)
            .get(&report.instance)
            .filter(|flights| flights.retiring())
            .ok_or(AffinityError::Stale)?
            .confirm(report))
    }
}

pub(super) enum Authority {
    Embedded,
    Gateway { local_router: Option<Id> },
}

pub(super) struct Provider<S> {
    pub(super) host: Host,
    pub(super) pool: Contract,
    endpoint: Endpoint,
    name: Id,
    store: Option<Id>,
    authority: Authority,
    id: InstanceId,
    drain: Drain,
    flights: Arc<handoff::Flights>,
    marker: PhantomData<fn() -> S>,
}

impl<S> Drop for Provider<S> {
    fn drop(&mut self) {
        if self.pool.handoff {
            lock(&self.drain.activations).remove(&self.id);
        }
    }
}

// A remote proxy, an inherited address or a different selection is ineligible.
fn live_source<S: ServiceContract>(
    node: &Core,
    origin: &Context,
    source: ServiceKey,
) -> Option<RegistrySnapshot> {
    let view = node.kernel.registry(&node.scope)?;
    let declared = ServiceKey::unnamed(S::ID);
    (origin.scope() == node.scope
        && node.route_visible(source)
        && view
            .dependency_target(origin.component(), declared)
            .unwrap_or(declared)
            == source
        && view
            .services
            .iter()
            .any(|s| s.available && s.origin.same_instance(origin))
        && view.services.iter().any(|s| {
            s.available
                && s.binding.key() == source
                && s.origin.scope() == node.scope
                && !node.proxy_ids.contains(s.binding.provider)
        }))
    .then_some(view)
}

impl<S: ServiceContract> Pool<S> {
    /// Register a gateway as an ordinary root with a required dependency on S.
    pub fn provide(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        consumers: &[&str],
    ) -> Result<Drain> {
        self.provide_gateway(builder, component, consumers, None)
    }

    /// Admit the designated resident pool router through the same gateway.
    /// Local and remote callers see one provider activation and drain.
    pub fn provide_with_local_router(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        consumers: &[&str],
        router: Id,
    ) -> Result<Drain> {
        if !valid(router) || router == component {
            return Err("invalid local routing component".into());
        }
        self.provide_gateway(builder, component, consumers, Some(router))
    }

    fn provide_gateway(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        consumers: &[&str],
        local_router: Option<Id>,
    ) -> Result<Drain> {
        self.profile_valid()?;
        for id in self.peers(builder, consumers, true)? {
            export_gateway(
                builder.peer(&id),
                self.name,
                self.contract.gateway_methods(),
            )?;
        }
        let mut manifest = Manifest::new(component)
            .inject::<S>(S::MINOR)
            .provide_named::<RecoveryGatewayService>(self.name, RecoveryGatewayService::MINOR)
            .scheduled(builder.limits.schedule()?);
        let store = self.binding_store;
        if let Some(store) = store {
            manifest = manifest.uses_optional_named::<BindingStoreService>(store, 0);
            if self.contract.handoff {
                manifest = manifest.uses_optional_named::<BindingHandoffService>(store, 0);
            }
            if self.contract.recovery.is_some() {
                manifest = manifest.uses_optional_named::<BindingRecoveryService>(store, 0);
            }
        }
        let host = builder.routing.clone();
        let name = self.name;
        let pool = self.contract.clone();
        let endpoint = self.endpoint;
        let publisher = host.clone();
        let drain = Drain::notifying(move || {
            if let Ok(node) = publisher.node() {
                node.refresh_catalogs();
            }
        });
        let gate = drain.clone();
        host::register(builder.kernel(), manifest, move |ctx| {
            let provider = Provider::<S>::new(
                host.clone(),
                pool.clone(),
                endpoint,
                name,
                store,
                Authority::Gateway { local_router },
                gate.clone(),
            )?;
            ctx.provide_named::<RecoveryGatewayService>(name, provider)
        })?;
        builder.profiles.gates.insert(name, drain.clone());
        Ok(drain)
    }
}

impl<S: ServiceContract> Provider<S> {
    pub(super) fn new(
        host: Host,
        pool: Contract,
        endpoint: Endpoint,
        name: Id,
        store: Option<Id>,
        authority: Authority,
        drain: Drain,
    ) -> Result<Self> {
        let id = locator::issue(&host.node()?.id)?;
        let flights = Arc::new(handoff::Flights::default());
        if pool.handoff {
            lock(&drain.activations).insert(id.clone(), flights.clone());
        }
        Ok(Self {
            host,
            pool,
            endpoint,
            name,
            store,
            authority,
            drain,
            id,
            flights,
            marker: PhantomData,
        })
    }

    pub(super) fn id(&self) -> &InstanceId {
        &self.id
    }

    fn accepting(&self) -> bool {
        self.drain.level.load(Ordering::Acquire) == OPEN && !self.flights.retiring()
    }

    fn allows_gateway_call(&self, ctx: &Ctx<'_, Call>) -> bool {
        ctx.caller().is_none_or(|caller| {
            matches!(self.authority, Authority::Gateway { local_router: Some(id) }
                if id == caller.component() && caller.scope() == ctx.plugin_instance().scope())
        })
    }

    pub(super) fn candidate(&self, ctx: &Ctx<'_, Call>) -> Result<Candidate> {
        let node = self.host.node()?;
        let key = self.endpoint.source;
        let view =
            live_source::<S>(&node, ctx.plugin_instance(), key).ok_or(RouteError::Unavailable)?;
        let handle = match key.name {
            None => node.kernel.service_at::<S>(&view)?,
            Some(name) => node.kernel.service_named_at::<S>(&view, name)?,
        }
        .ok_or(RouteError::Unavailable)?;
        let (load, waits) = handle
            .load_with_queue_wait()?
            .ok_or(RouteError::Unavailable)?;
        let micros = |elapsed: Duration| u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        if load.ready_replicas == 0 {
            return Err(RouteError::Unavailable.into());
        }
        Ok(Candidate {
            instance: self.id.clone(),
            draining: !self.accepting(),
            running: load.running,
            queued: load.pending().saturating_add(load.waiting_for_quota),
            available: load.concurrency_limit.saturating_sub(load.running),
            queue_handoffs: waits.handoffs,
            queue_wait_us: micros(waits.total),
            peak_queue_wait_us: micros(waits.longest),
        })
    }

    fn authority<T>(&self, ctx: &Ctx<'_, Call>) -> Result<InvocationGrant<T>> {
        let node = self.host.node()?;
        let view = live_source::<S>(&node, ctx.plugin_instance(), self.endpoint.source)
            .ok_or(RouteError::Unavailable)?;
        // The certifying handle must refer to this activation. The kernel
        // checks that again when the metadata is attached to the call.
        if matches!(self.authority, Authority::Embedded) {
            Ok(node
                .kernel
                .service_named_at::<DiscoveryService>(&view, self.name)?
                .ok_or(RouteError::Unavailable)?
                .grant_invocation()?)
        } else {
            Ok(node
                .kernel
                .service_named_at::<RecoveryGatewayService>(&view, self.name)?
                .ok_or(RouteError::Unavailable)?
                .grant_invocation()?)
        }
    }

    pub(super) async fn claim(
        &self,
        ctx: &Ctx<'_, Call>,
        instance: &InstanceId,
        key: &str,
        principal: &Principal,
    ) -> Result<BindingState> {
        check_budget(ctx)?;
        if instance != self.id() {
            return Err(AffinityError::Stale.into());
        }
        self.candidate(ctx)?;
        if !self.accepting() {
            return Err(RouteError::Draining.into());
        }
        let key = self.pool.binding_key(Some(principal), key)?;
        // A failed receipt after submitting a write cannot establish that
        // the authority did not commit. Resolving the store can fail first.
        let state = affinity::store(ctx, self.store)?
            .claim(key.clone(), instance.clone())
            .await
            .map_err(|_| crate::OutcomeUnknown)?;
        affinity::checked(state, &key)
    }

    pub(super) async fn transfer(
        &self,
        ctx: &Ctx<'_, Call>,
        expected: Binding,
        phase: Phase,
        principal: Principal,
    ) -> Result<BindingState> {
        check_budget(ctx)?;
        if !self.pool.handoff {
            return Err(AffinityError::Unsupported.into());
        }
        if self.pool.binding_key(Some(&principal), &expected.key.key)? != expected.key
            || !valid(expected.instance.as_str())
        {
            return Err(AffinityError::Denied.into());
        }
        if phase.destination(&expected) != &self.id {
            return Err(AffinityError::Stale.into());
        }
        self.candidate(ctx)?;
        if self.drain.draining() || (matches!(phase, Phase::Commit(_)) && !self.accepting()) {
            return Err(RouteError::Draining.into());
        }
        let receipt = phase.receipt(&expected)?;
        let store = ctx
            .get_named::<BindingHandoffService>(self.store.ok_or(AffinityError::Unsupported)?)
            .map_err(|_| AffinityError::Unavailable)?
            .ok_or(AffinityError::Unavailable)?;
        let step = match phase {
            Phase::Commit(_) => HandoffStep::Activate(self.id.clone()),
            Phase::Prepare => {
                // Freeze FIRST. A detached or delayed directory write is
                // never itself evidence that the old provider is idle.
                let frozen = store
                    .advance(expected.clone(), HandoffStep::Freeze)
                    .await
                    .map_err(|_| crate::OutcomeUnknown)??;
                if frozen == receipt {
                    return Ok(frozen);
                }
                if frozen != BindingState::Draining(expected.clone()) {
                    return Err(crate::OutcomeUnknown.into());
                }
                within(ctx, async {
                    self.flights.quiesce(&expected).await;
                    check_budget(ctx)?;
                    principal.validate()?;
                    self.candidate(ctx)?;
                    Ok(())
                })
                .await
                .map_err(|_| crate::OutcomeUnknown)?;
                HandoffStep::Quiesce
            }
        };
        let confirmed = store
            .advance(expected, step)
            .await
            .map_err(|_| crate::OutcomeUnknown)??;
        if confirmed != receipt {
            return Err(crate::OutcomeUnknown.into());
        }
        Ok(confirmed)
    }

    pub(super) async fn recover_binding(
        &self,
        ctx: &Ctx<'_, Call>,
        principal: Principal,
        request: RecoveryRequest,
    ) -> Result<Binding> {
        check_budget(ctx)?;
        let authority = self
            .pool
            .recovery
            .as_ref()
            .ok_or(AffinityError::Unsupported)?;
        if !request.valid()
            || authority != &request.authority
            || self
                .pool
                .binding_key(Some(&principal), &request.expected.key.key)?
                != request.expected.key
        {
            return Err(AffinityError::Denied.into());
        }
        if request.destination != self.id {
            return Err(AffinityError::Stale.into());
        }
        self.candidate(ctx)?;
        if !self.accepting() {
            return Err(RouteError::Draining.into());
        }
        let intended = request.expected.successor(self.id.clone())?;
        let directory = ctx
            .get_named::<BindingRecoveryService>(self.store.ok_or(AffinityError::Unsupported)?)
            .map_err(|_| AffinityError::Unavailable)?
            .ok_or(AffinityError::Unavailable)?;
        check_budget(ctx)?;
        let confirmed = directory
            .recover(request)
            .await
            .map_err(|_| crate::OutcomeUnknown)??;
        if confirmed != intended {
            return Err(crate::OutcomeUnknown.into());
        }
        Ok(confirmed)
    }

    pub(super) async fn deliver(
        &self,
        ctx: &Ctx<'_, Call>,
        instance: InstanceId,
        method: &str,
        payload: Value,
        principal: Option<Principal>,
        binding: Option<Binding>,
    ) -> Result<Result<Value>> {
        // Local and fixed-peer calls may have no membership gate. Check
        // this activation even when the caller still sees an open route.
        let level = self.drain.level.load(Ordering::Acquire);
        let draining = !rules::member_call_allowed(
            level != OPEN || self.flights.retiring(),
            level != CLOSED,
            binding.is_some(),
        );
        if !rules::route_allowed(
            self.pool.methods.contains_key(method),
            instance == self.id,
            draining,
        ) {
            return Err(if draining {
                RouteError::Draining
            } else {
                RouteError::Denied
            }
            .into());
        }
        check_budget(ctx)?;
        // Dispatch via the generated client for the declared dependency. The
        // local scheduler alone owns admission, queueing and cancellation.
        let call = ctx.with_call_attachment(Delivery {
            namespace: self.pool.namespace.clone(),
            service: self.pool.service.clone(),
            instance: self.id.clone(),
        });
        let principal = self.pool.principal(principal.as_ref())?;
        let call = match principal {
            Some(p) => call.with_principal(&self.authority::<Principal>(ctx)?, p)?,
            None => call,
        };
        let call = match binding {
            Some(binding) => {
                let key = self.pool.binding_key(call.principal(), &binding.key.key)?;
                if binding.instance != self.id || binding.key != key {
                    return Err(AffinityError::Denied.into());
                }
                let hold = self
                    .pool
                    .handoff
                    .then(|| self.flights.pin(&binding))
                    .transpose()?;
                let current = affinity::store(ctx, self.store)?
                    .lookup(key)
                    .await
                    .map_err(|_| AffinityError::Unavailable)?;
                let current = match current {
                    BindingState::Active(b) => b,
                    BindingState::Draining(b) | BindingState::Ready(b) if b == binding => {
                        return Err(AffinityError::InTransition.into());
                    }
                    _ => return Err(AffinityError::Stale.into()),
                };
                if !rules::bound_call(
                    current.key == binding.key,
                    current.instance == binding.instance,
                    current.generation.get(),
                    binding.generation.get(),
                ) {
                    return Err(AffinityError::Stale.into());
                }
                call.with_affinity_admission(
                    &self.authority::<Admission>(ctx)?,
                    Admission {
                        binding,
                        hold,
                        service: S::ID,
                        method: method.into(),
                    },
                )?
            }
            None if self.pool.protected.contains(method) => {
                return Err(AffinityError::Denied.into());
            }
            None => call,
        };
        check_budget(ctx)?;
        Ok((self.endpoint.invoke)(&call, method, payload).await)
    }
}

impl<S: ServiceContract> Gateway for Provider<S> {
    async fn exchange(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply> {
        if self.pool.issuer.is_some() {
            return Ok(Reply::Rejected(RouteError::Unsupported));
        }
        match &request.action {
            Action::Inspect
            | Action::Deliver {
                principal: None,
                binding: None,
                ..
            } => self.dispatch(ctx, request).await,
            _ => Ok(Reply::Rejected(RouteError::Unsupported)),
        }
    }

    async fn exchange_protected(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply> {
        if self.pool.issuer.is_none() {
            return Ok(Reply::Rejected(RouteError::Unsupported));
        }
        self.dispatch(ctx, request).await
    }

    async fn handoff(&self, ctx: &Ctx<'_, Call>, request: Transfer) -> Result<Reply> {
        if !self.allows_gateway_call(ctx) || !self.pool.supports(&request.contract) {
            return Ok(Reply::Rejected(RouteError::Denied));
        }
        Ok(
            match self
                .transfer(ctx, request.expected, request.phase, request.principal)
                .await
            {
                Ok(state) => Reply::Claimed(state),
                Err(error) => rejected(error),
            },
        )
    }
}

impl<S: ServiceContract> RecoveryGateway for Provider<S> {
    async fn exchange(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply> {
        Gateway::exchange(self, ctx, request).await
    }

    async fn exchange_protected(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply> {
        Gateway::exchange_protected(self, ctx, request).await
    }

    async fn handoff(&self, ctx: &Ctx<'_, Call>, request: Transfer) -> Result<Reply> {
        Gateway::handoff(self, ctx, request).await
    }

    async fn recover(&self, ctx: &Ctx<'_, Call>, input: Recover) -> Result<Reply> {
        if !self.allows_gateway_call(ctx) || !self.pool.supports(&input.contract) {
            return Ok(Reply::Rejected(RouteError::Denied));
        }
        Ok(
            match self
                .recover_binding(ctx, input.principal, input.request)
                .await
            {
                Ok(binding) => Reply::Claimed(BindingState::Active(binding)),
                Err(error) => rejected(error),
            },
        )
    }
}

impl<S: ServiceContract> Provider<S> {
    async fn dispatch(&self, ctx: &Ctx<'_, Call>, request: Request) -> Result<Reply> {
        check_budget(ctx)?;
        if !self.allows_gateway_call(ctx) || !self.pool.supports(&request.contract) {
            return Ok(Reply::Rejected(RouteError::Denied));
        }
        match request.action {
            Action::Inspect => Ok(match self.candidate(ctx) {
                Ok(candidate) => Reply::Candidate(candidate),
                Err(_) => Reply::Rejected(RouteError::Unavailable),
            }),
            Action::Deliver {
                instance,
                method,
                payload,
                principal,
                binding,
            } => {
                if !request.contract.methods.contains_key(&method) {
                    return Ok(Reply::Rejected(RouteError::Denied));
                }
                if self.candidate(ctx).is_err() {
                    return Ok(Reply::Rejected(RouteError::Unavailable));
                }
                Ok(
                    match self
                        .deliver(ctx, instance, &method, payload, principal, binding)
                        .await
                    {
                        Ok(Ok(value)) => Reply::Completed(value),
                        Ok(Err(_)) => Reply::Unknown,
                        Err(error) => rejected(error),
                    },
                )
            }
            Action::Claim {
                instance,
                key,
                principal,
            } => Ok(match self.claim(ctx, &instance, &key, &principal).await {
                Ok(state) => Reply::Claimed(state),
                Err(error) => rejected(error),
            }),
        }
    }
}

fn rejected(error: kernel::ComponentError) -> Reply {
    if let Some(reason) = error.downcast_ref::<RouteError>() {
        Reply::Rejected(*reason)
    } else if let Some(reason) = error.downcast_ref::<AffinityError>() {
        Reply::AffinityRejected(*reason)
    } else {
        Reply::Unknown
    }
}
