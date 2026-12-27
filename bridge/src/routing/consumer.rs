use super::*;
use crate::{OutcomeUnknown, channel::Outgoing};
use plugin_sdk::{
    ServiceFuture,
    affinity::{
        AffinityControl, AffinityControlService, BindingHandoffService, BindingRecoveryService,
        BindingStoreService, BoundCall,
    },
    channel::{LocalDispatch, LocalProxy, Remote, RemoteError},
    routing::{SnapshotCoverage, SnapshotObservation},
};

mod inspect;

#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    peer: String,
    epoch: u64,
    lease: u64,
    admission: members::AdmissionMode,
}

impl Stamp {
    fn same_grant(&self, current: &Self) -> bool {
        rules::same_grant(
            self.peer == current.peer,
            self.epoch,
            current.epoch,
            self.lease,
            current.lease,
        )
    }
}

struct Grant {
    stamp: Stamp,
    wire: Arc<Wire>,
    _hold: Option<idle::Hold>,
}

enum GrantObservation {
    Serving(Grant),
    Connecting,
    Absent,
}

struct Observed {
    view: Snapshot,
    sampled_at: tokio::time::Instant,
}

struct Router<S> {
    host: Host,
    name: Id,
    key: ServiceKey,
    pool: Contract,
    store: Option<Id>,
    callers: BTreeSet<Id>,
    peers: Arc<BTreeSet<String>>,
    changes: tokio::sync::watch::Sender<()>,
    local: Option<provider::Provider<S>>,
    local_gateway: bool,
    remote: bool,
    origin: String,
    membership: Mutex<Option<Observed>>,
    watch_interval: Duration,
    inspector: inspect::Inspector,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Local {
    None,
    Embedded,
    Gateway,
}

enum LocalRequest {
    Exchange(Request),
    Handoff(Transfer),
    Recover(Recover),
}

impl<S: LocalService> Pool<S>
where
    Box<S::Api>: From<LocalProxy<S>>,
{
    /// Register discovery and the typed proxy for a fixed or dynamic peer set.
    pub fn consume(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        callers: &[Id],
        providers: &[&str],
    ) -> Result<()> {
        self.install(builder, component, callers, Some(providers), Local::None)?;
        Ok(())
    }

    /// Offer the same ctx API when the implementation lives in this process.
    /// No membership source, listener or connection is needed.
    pub fn local(&self, builder: &mut NodeBuilder, component: Id, callers: &[Id]) -> Result<Drain> {
        self.install(builder, component, callers, None, Local::Embedded)
    }

    /// Expose both a local implementation and remote instances, with no
    /// preference between them. The plugin still selects the exact target.
    pub fn consume_with_local(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        callers: &[Id],
        providers: &[&str],
    ) -> Result<Drain> {
        self.install(
            builder,
            component,
            callers,
            Some(providers),
            Local::Embedded,
        )
    }

    fn install(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        callers: &[Id],
        providers: Option<&[&str]>,
        local: Local,
    ) -> Result<Drain> {
        self.install_with(
            builder,
            component,
            callers,
            providers,
            local,
            |ctx, slot, router| ctx.provide_named::<S>(slot, LocalProxy::<S>::new(router)),
        )
    }
}

impl Pool<Incremental> {
    /// Import a named pool for an approved image without a product-specific
    /// contract crate in the host. Never expose an ambient by-name proxy.
    pub fn consume_incremental(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        callers: &[Id],
    ) -> Result<()> {
        self.install_image(builder, component, callers, Local::None)
    }

    /// Make an optional in-process gateway available alongside remote ones.
    /// The gateway must authorize this exact router when it is registered.
    pub fn consume_incremental_with_local_gateway(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        callers: &[Id],
    ) -> Result<()> {
        self.install_image(builder, component, callers, Local::Gateway)
    }

    fn install_image(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        callers: &[Id],
        local: Local,
    ) -> Result<()> {
        self.install_with(
            builder,
            component,
            callers,
            Some(&[]),
            local,
            |ctx, slot, router| ctx.provide_named::<Incremental>(slot, RoutingApi(router)),
        )?;
        Ok(())
    }
}

impl<S: ServiceContract> Pool<S> {
    fn install_with(
        &self,
        builder: &mut NodeBuilder,
        component: Id,
        callers: &[Id],
        providers: Option<&[&str]>,
        local: Local,
        publish: fn(&mut Ctx<'_, plugin_sdk::Setup>, Id, Arc<Router<S>>) -> plugin_sdk::StartResult,
    ) -> Result<Drain> {
        self.profile_valid()?;
        if callers.is_empty() || callers.iter().any(|id| !valid(id)) {
            return Err("missing routing caller".into());
        }
        let remote = providers.is_some();
        let endpoint = self.endpoint;
        let slot = endpoint.proxy;
        let source = endpoint.source;
        let embedded = local == Local::Embedded;
        if embedded && source.name == Some(self.name) {
            return Err("local routing proxy shadows the implementation".into());
        }
        let peers = if let Some(providers) = providers {
            self.peers(builder, providers, false)?
        } else {
            BTreeSet::new()
        };
        if embedded {
            // A mixed or local pool has two distinct addresses. Apply
            // isolation to the proxy and to its implementation separately.
            builder.profiles.protected.insert(source);
            builder
                .profiles
                .protected
                .insert(ServiceKey::named(S::ID, slot));
        }
        let peers = Arc::new(peers);
        let (changes, _) = tokio::sync::watch::channel(());
        let notices = changes.clone();
        let drain = Drain::notifying(move || changes.send_replace(()));
        let gate = drain.clone();
        let callers: BTreeSet<_> = callers.iter().copied().collect();
        let host = builder.routing.clone();
        let name = self.name;
        let pool = self.contract.clone();
        let store = self.binding_store;
        let watch_interval = self.watch_interval;
        let mut manifest = Manifest::new(component)
            .provide_named::<DiscoveryService>(slot, 0)
            .provide_named::<S>(slot, S::MINOR)
            .scheduled(builder.limits.schedule()?);
        if embedded {
            manifest = manifest.inject::<S>(S::MINOR);
        }
        if local == Local::Gateway {
            manifest = manifest
                .uses_optional_named::<RecoveryGatewayService>(name, RecoveryGatewayService::MINOR);
        }
        if let Some(store) = store {
            manifest = manifest
                .uses_optional_named::<BindingStoreService>(store, 0)
                .provide_named::<AffinityControlService>(slot, AffinityControlService::MINOR);
            if embedded && self.contract.handoff {
                manifest = manifest.uses_optional_named::<BindingHandoffService>(store, 0);
            }
            if embedded && self.contract.recovery.is_some() {
                manifest = manifest.uses_optional_named::<BindingRecoveryService>(store, 0);
            }
        }
        let interest = members::Interest {
            name,
            peers: peers.clone(),
            changes: notices.clone(),
        };
        host::register(builder.kernel(), manifest, move |ctx| {
            let mut nonce = [0; 16];
            getrandom::getrandom(&mut nonce)?;
            let router = Arc::new(Router {
                host: host.clone(),
                name,
                key: ServiceKey::named(S::ID, slot),
                pool: pool.clone(),
                store,
                callers: callers.clone(),
                peers: peers.clone(),
                changes: notices.clone(),
                local: if embedded {
                    Some(provider::Provider::<S>::new(
                        host.clone(),
                        pool.clone(),
                        endpoint,
                        name,
                        store,
                        provider::Authority::Embedded,
                        gate.clone(),
                    )?)
                } else {
                    None
                },
                local_gateway: local == Local::Gateway,
                remote,
                origin: format!("{:032x}", u128::from_be_bytes(nonce)),
                membership: Default::default(),
                watch_interval,
                inspector: Default::default(),
            });
            publish(ctx, slot, router.clone())?;
            if store.is_some() {
                ctx.provide_named::<AffinityControlService>(slot, RoutingApi(router.clone()))?;
            }
            ctx.provide_named::<DiscoveryService>(slot, RoutingApi(router))
        })?;
        if remote {
            builder.profiles.interests.push(interest);
        }
        Ok(drain)
    }
}

impl<S: ServiceContract> Router<S> {
    fn authorize(&self, ctx: &Ctx<'_, Call>) -> Result<Arc<Core>> {
        check_budget(ctx)?;
        let node = self.host.node()?;
        let caller = ctx.caller().ok_or(RouteError::Denied)?;
        let view = node
            .kernel
            .registry(&node.scope)
            .ok_or(RouteError::Unavailable)?;
        if caller.scope() != node.scope
            || !self.callers.contains(caller.component())
            || !node.route_visible(self.key)
            || !view.components.iter().any(|component| {
                component.component == caller.component()
                    && component.activation_revision == caller.activation_revision()
                    && component.state == ComponentState::Active
            })
            || !view
                .services
                .iter()
                .any(|s| s.available && s.origin.same_instance(ctx.plugin_instance()))
        {
            return Err(RouteError::Denied.into());
        }
        Ok(node)
    }

    fn grant(&self, node: &Core, peer: &str) -> Result<Grant> {
        match self.observe_grant(node, peer)? {
            GrantObservation::Serving(grant) => Ok(grant),
            GrantObservation::Connecting | GrantObservation::Absent => {
                Err(RouteError::Unavailable.into())
            }
        }
    }

    fn observe_grant(&self, node: &Core, peer: &str) -> Result<GrantObservation> {
        let (port, admission, hold) = if self.peers.is_empty() {
            node.members.provider(self.name, peer)?
        } else if self.peers.contains(peer) {
            (node.port(peer)?, members::AdmissionMode::default(), None)
        } else {
            return Err(RouteError::Denied.into());
        };
        if port.policy.private.contains(GatewayService::ID.name) {
            return Err(RouteError::Denied.into());
        }
        if hold.as_ref().is_some_and(|pin| !pin.serving()) {
            return Ok(GrantObservation::Connecting);
        }
        let Some(wire) = port.route_wire() else {
            return Ok(GrantObservation::Connecting);
        };
        // Dynamic membership only permits discovery. The node can be
        // online before a plugin loads or after its last export retires.
        // A fixed provider is an explicit requirement of the static pool.
        let lease = match lock(&wire.routes).get(self.name) {
            None if self.peers.is_empty() => return Ok(GrantObservation::Absent),
            offer => offer
                .and_then(|v| v.lease(self.pool.issuer.is_some()))
                .ok_or(RouteError::Unsupported)?,
        };
        Ok(GrantObservation::Serving(Grant {
            stamp: Stamp {
                peer: peer.into(),
                epoch: wire.local.epoch,
                lease,
                admission,
            },
            wire,
            _hold: hold,
        }))
    }

    fn proxy<G: plugin_sdk::channel::WireService>(&self, grant: &Grant) -> Result<Remote<G>> {
        let wire = &grant.wire;
        let lease = grant.stamp.lease;
        let outgoing = Outgoing {
            wire: wire.clone(),
            lease,
            methods: Arc::new(G::METHODS.iter().map(|m| m.to_string()).collect()),
        };
        Ok(Remote::new(wire.local.identity()?, wire.peer.identity()?, outgoing).named(self.name))
    }

    async fn exchange(
        &self,
        ctx: &Ctx<'_, Call>,
        proxy: &Remote<GatewayBaseService>,
        request: Request,
    ) -> Result<Reply> {
        if self.pool.issuer.is_some() {
            proxy.exchange_protected(ctx, request).await
        } else {
            proxy.exchange(ctx, request).await
        }
    }

    fn targets_local_gateway(&self, instance: &InstanceId) -> Result<bool> {
        if !self.local_gateway {
            return Ok(false);
        }
        locator::tagged_for(instance, &self.host.node()?.id)
    }

    async fn invoke_local_gateway(
        &self,
        ctx: &Ctx<'_, Call>,
        request: LocalRequest,
    ) -> Result<Option<Reply>> {
        let Some(gateway) = ctx.get_named::<RecoveryGatewayService>(self.name)? else {
            return Ok(None);
        };
        let deadline = ctx.deadline().ok_or(ScheduleError::InvalidConfiguration)?;
        let result = tokio::time::timeout_at(deadline.into(), async {
            match request {
                LocalRequest::Exchange(req) if self.pool.issuer.is_some() => {
                    gateway.exchange_protected(req).await
                }
                LocalRequest::Exchange(req) => gateway.exchange(req).await,
                LocalRequest::Handoff(req) => gateway.handoff(req).await,
                LocalRequest::Recover(req) => gateway.recover(req).await,
            }
        })
        .await;
        match result {
            Ok(Ok(reply)) => Ok(Some(reply)),
            Ok(Err(error)) if error.is::<ScheduleError>() => Err(error),
            _ => Err(OutcomeUnknown.into()),
        }
    }

    async fn selected(
        &self,
        ctx: &Ctx<'_, Call>,
        id: &InstanceId,
        bound_call: bool,
    ) -> Result<Grant> {
        let node = self.authorize(ctx)?;
        // A node name can be recycled while a caller retains an old id.
        // Never send the application payload on a different connection or
        // service grant until that incarnation has demonstrated the same id.
        let find = || {
            let seen = self.inspector.locator(id)?;
            let grant = self.grant(&node, &seen.peer).ok()?;
            seen.same_grant(&grant.stamp).then_some(grant)
        };
        let hint = find();
        {
            let stats = &mut *lock(&node.members.stats);
            if hint.is_some() {
                stats.locator_hits = stats.locator_hits.saturating_add(1);
            } else {
                stats.locator_misses = stats.locator_misses.saturating_add(1);
            }
        }
        let grant = match hint {
            Some(current) => current,
            None => {
                within(ctx, self.inspect(ctx, &node, Some(id))).await?;
                find().ok_or(RouteError::Unavailable)?
            }
        };
        self.authorize(ctx)?;
        let admission = grant.stamp.admission;
        if !rules::member_call_allowed(admission.draining, admission.retain_bound_calls, bound_call)
        {
            return Err(RouteError::Draining.into());
        }
        Ok(grant)
    }

    fn observe(
        &self,
        candidates: Vec<Candidate>,
        unconfirmed: usize,
        coverage: SnapshotCoverage,
        sampled_at: tokio::time::Instant,
    ) -> Result<Snapshot> {
        let mut last = lock(&self.membership);
        let mut view = Snapshot {
            revision: 1,
            candidates,
            unconfirmed,
            observation: Some(SnapshotObservation::from_host(&self.origin, coverage)),
        };
        if let Some(old) = &mut *last {
            if old.view.same_members(&view) {
                old.sampled_at = old.sampled_at.max(sampled_at);
                view.revision = old.view.revision;
                return Ok(view);
            }
            view.revision = old
                .view
                .revision
                .checked_add(1)
                .ok_or("routing revisions exhausted")?;
        }
        *last = Some(Observed {
            view: view.clone(),
            sampled_at,
        });
        drop(last);
        // An explicit list may notice a partition before the next timer.
        self.changes.send_replace(());
        Ok(view)
    }
}

struct RoutingApi<S>(Arc<Router<S>>);
impl<S> std::ops::Deref for RoutingApi<S> {
    type Target = Router<S>;
    fn deref(&self) -> &Router<S> {
        &self.0
    }
}

impl<S: ServiceContract> RoutingApi<S> {
    async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<(Snapshot, inspect::Refresh)> {
        let node = self.authorize(ctx)?;
        let inspect::Listing {
            mut candidates,
            unconfirmed,
            mut coverage,
            refresh,
        } = if self.remote {
            within(ctx, self.inspect(ctx, &node, None)).await?
        } else {
            inspect::Listing::default()
        };
        let local = if self.local_gateway {
            let inspect = LocalRequest::Exchange(Request {
                contract: self.pool.clone(),
                action: Action::Inspect,
            });
            match self.invoke_local_gateway(ctx, inspect).await {
                Ok(Some(Reply::Candidate(candidate))) => Some(candidate),
                Ok(None | Some(Reply::Rejected(RouteError::Unavailable))) => None,
                _ => {
                    coverage.unanswered = coverage.unanswered.saturating_add(1);
                    None
                }
            }
        } else {
            self.local
                .as_ref()
                .and_then(|local| local.candidate(ctx).ok())
        };
        if let Some(candidate) = local {
            let at = candidates
                .binary_search_by(|c| c.instance.cmp(&candidate.instance))
                .err()
                .ok_or(RouteError::Denied)?;
            candidates.insert(at, candidate);
        }
        self.authorize(ctx)?;
        let at = refresh.sampled_at.unwrap_or_else(tokio::time::Instant::now);
        Ok((
            self.observe(candidates, unconfirmed, coverage, at)?,
            refresh,
        ))
    }
}

impl<S: ServiceContract> Discovery for RoutingApi<S> {
    async fn snapshot(&self, ctx: &Ctx<'_, Call>) -> Result<Snapshot> {
        let ctx = &ctx.with_timeout(self.host.node()?.limits.timeout);
        self.read(ctx).await.map(|(view, _)| view)
    }

    async fn watch(&self, ctx: &Ctx<'_, Call>, previous: Snapshot) -> Result<Snapshot> {
        let ctx = &ctx.with_timeout(self.host.node()?.limits.timeout);
        let node = self.authorize(ctx)?;
        // Subscribe before sampling. Changes during a probe remain pending.
        // Notifications only schedule another authorized read. They cannot
        // declare a peer absent or give an old instance a new grant.
        // Only the first observer needs to bring a previously cached
        // list up to date. Concurrent observers join its flight. All still
        // have independent timers in case that observer goes away.
        let mut notified = self.changes.receiver_count() == 0;
        let mut changes = self.changes.subscribe();
        let mut catalog = self.local_gateway.then(|| node.observe()).transpose()?;
        let budget = ctx
            .deadline()
            .ok_or(ScheduleError::InvalidConfiguration)?
            .saturating_duration_since(Instant::now());
        let budget = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
        let mut first = true;
        loop {
            let (mut next, refresh) = self.read(ctx).await?;
            let cursor_changed = previous.observation.is_some() && !next.same_cursor(&previous);
            if cursor_changed || !next.same_members(&previous) {
                if first
                    && previous.observation.is_some()
                    && let Some(details) = &mut next.observation
                {
                    details.resynced = true;
                }
                return Ok(next);
            }
            first = false;
            notified = within(ctx, async {
                loop {
                    // Staggered observers and explicit lists share a timer
                    // boundary per authorized router, not per caller. Only
                    // a completed observation can advance it. A cache hit
                    // must keep the sample's original timestamp.
                    let last = lock(&self.membership)
                        .as_ref()
                        .ok_or(RouteError::Unavailable)?
                        .sampled_at;
                    let cached_hint =
                        notified && refresh.cached && refresh.sampled_at == Some(last);
                    // Opening or closing an authorized connection wakes its
                    // pool. Only unanswered connected probes need fast repeats.
                    let interval = Duration::from_millis(rules::refresh_ms(
                        cached_hint,
                        next.unconfirmed != 0,
                        budget,
                    ));
                    let due = last + interval.min(self.watch_interval);
                    if due <= tokio::time::Instant::now() {
                        return Ok(false);
                    }
                    tokio::select! {
                        _ = changes.changed() => return Ok(true),
                    local = async {
                        match &mut catalog {
                            Some(cursor) => cursor.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if local.is_ok() {
                            return Ok(true);
                        }
                        catalog = None;
                    }
                        _ = tokio::time::sleep_until(due) => {},
                    }
                }
            })
            .await?;
        }
    }
}

impl<S: ServiceContract> AffinityControl for RoutingApi<S> {
    async fn state(&self, ctx: &Ctx<'_, Call>, key: String) -> Result<BindingState> {
        let ctx = &ctx.with_timeout(self.host.node()?.limits.timeout);
        self.authorize(ctx)?;
        let key = self.pool.binding_key(ctx.principal(), &key)?;
        let state = affinity::store(ctx, self.store)?
            .lookup(key.clone())
            .await
            .map_err(|_| AffinityError::Unavailable)?;
        affinity::checked(state, &key)
    }

    async fn prepare_handoff(&self, ctx: &Ctx<'_, Call>, expected: Binding) -> Result<()> {
        self.transfer(ctx, expected, Phase::Prepare).await?;
        Ok(())
    }

    async fn commit_handoff(
        &self,
        ctx: &Ctx<'_, Call>,
        expected: Binding,
        instance: InstanceId,
    ) -> Result<Binding> {
        let state = self
            .transfer(ctx, expected, Phase::Commit(instance))
            .await?;
        let BindingState::Active(winner) = state else {
            return Err(OutcomeUnknown.into());
        };
        Ok(winner)
    }

    async fn recover(
        &self,
        ctx: &Ctx<'_, Call>,
        expected: Binding,
        destination: InstanceId,
        evidence: String,
    ) -> Result<Binding> {
        let ctx = &ctx.with_timeout(self.host.node()?.limits.timeout);
        self.authorize(ctx)?;
        let authority = self
            .pool
            .recovery
            .clone()
            .ok_or(AffinityError::Unsupported)?;
        let principal = self
            .pool
            .principal(ctx.principal())?
            .ok_or(AffinityError::Denied)?;
        let request = RecoveryRequest {
            authority,
            expected,
            destination,
            evidence,
        };
        if !request.valid()
            || !valid(request.expected.instance.as_str())
            || !valid(request.destination.as_str())
            || self
                .pool
                .binding_key(Some(&principal), &request.expected.key.key)?
                != request.expected.key
        {
            return Err(AffinityError::Denied.into());
        }
        let intended = request.expected.successor(request.destination.clone())?;
        if let Some(local) = &self.local
            && local.id() == &request.destination
        {
            return local.recover_binding(ctx, principal, request).await;
        }
        let destination = request.destination.clone();
        let input = Recover {
            contract: self.pool.clone(),
            principal,
            request,
        };
        let reply = if self.targets_local_gateway(&destination)? {
            self.invoke_local_gateway(ctx, LocalRequest::Recover(input))
                .await?
                .ok_or(RouteError::Unavailable)?
        } else {
            if !self.remote {
                return Err(RouteError::Unavailable.into());
            }
            let grant = self.selected(ctx, &destination, false).await?;
            if !lock(&grant.wire.routes)
                .get(self.name)
                .is_some_and(|offer| offer.recovery(grant.stamp.lease))
            {
                return Err(AffinityError::Unsupported.into());
            }
            let proxy = self.proxy::<RecoveryGatewayService>(&grant)?;
            within(ctx, proxy.recover(ctx, input))
                .await
                .map_err(|_| OutcomeUnknown)?
        };
        match reply {
            Reply::Claimed(BindingState::Active(binding)) if binding == intended => Ok(binding),
            Reply::AffinityRejected(error) => Err(error.into()),
            Reply::Rejected(error) => Err(error.into()),
            _ => Err(OutcomeUnknown.into()),
        }
    }

    async fn lookup(&self, ctx: &Ctx<'_, Call>, key: String) -> Result<Option<Binding>> {
        affinity::owner(self.state(ctx, key).await?)
    }

    async fn bind(
        &self,
        ctx: &Ctx<'_, Call>,
        key: String,
        instance: InstanceId,
    ) -> Result<Binding> {
        let ctx = &ctx.with_timeout(self.host.node()?.limits.timeout);
        self.authorize(ctx)?;
        let principal = self
            .pool
            .principal(ctx.principal())?
            .ok_or(AffinityError::Denied)?;
        let address = self.pool.binding_key(Some(&principal), &key)?;
        if !valid(instance.as_str()) {
            return Err(AffinityError::Denied.into());
        }
        let state = affinity::store(ctx, self.store)?
            .lookup(address.clone())
            .await
            .map_err(|_| AffinityError::Unavailable)?;
        if let Some(current) = affinity::active(state, &address)? {
            return Ok(current);
        }
        let state = if let Some(local) = &self.local
            && local.id() == &instance
        {
            local.claim(ctx, &instance, &key, &principal).await?
        } else {
            let request = Request {
                contract: self.pool.clone(),
                action: Action::Claim {
                    instance: instance.clone(),
                    key,
                    principal,
                },
            };
            let reply = if self.targets_local_gateway(&instance)? {
                self.invoke_local_gateway(ctx, LocalRequest::Exchange(request))
                    .await?
                    .ok_or(RouteError::Unavailable)?
            } else {
                let grant = self.selected(ctx, &instance, false).await?;
                let proxy = self.proxy(&grant)?;
                within(ctx, self.exchange(ctx, &proxy, request))
                    .await
                    .map_err(|_| OutcomeUnknown)?
            };
            match reply {
                Reply::Claimed(state) => state,
                Reply::AffinityRejected(error) => return Err(error.into()),
                Reply::Rejected(error) => return Err(error.into()),
                _ => return Err(OutcomeUnknown.into()),
            }
        };
        affinity::active(state, &address)?.ok_or(AffinityError::Unavailable.into())
    }

    async fn release(&self, ctx: &Ctx<'_, Call>, expected: Binding) -> Result<bool> {
        let ctx = &ctx.with_timeout(self.host.node()?.limits.timeout);
        self.authorize(ctx)?;
        if self.pool.binding_key(ctx.principal(), &expected.key.key)? != expected.key {
            return Err(AffinityError::Denied.into());
        }
        affinity::store(ctx, self.store)?
            .close(expected)
            .await
            .map_err(|_| OutcomeUnknown.into())
    }
}

// The same component provides discovery and the typed proxy. Both check
// the kernel-authenticated caller independently on each invocation.
impl plugin_sdk::discovery::IncrementalService for RoutingApi<Incremental> {
    async fn request(&self, ctx: &Ctx<'_, Call>, method: String, payload: Value) -> Result<Value> {
        self.dispatch(ctx, &method, payload).await
    }

    async fn describe(&self) -> Result<Value> {
        Err(RouteError::Denied.into())
    }
}

impl<S: LocalService> LocalDispatch for Router<S> {
    fn invoke<'a>(
        &'a self,
        ctx: &'a Ctx<'_, Call>,
        service: &'static str,
        method: &'static str,
        payload: Value,
    ) -> ServiceFuture<'a, Result<Value>> {
        Box::pin(async move {
            if service != self.key.service.name {
                return Err(RouteError::Denied.into());
            }
            self.dispatch(ctx, method, payload).await
        })
    }
}

impl<S: ServiceContract> Router<S> {
    async fn transfer(
        &self,
        ctx: &Ctx<'_, Call>,
        expected: Binding,
        phase: Phase,
    ) -> Result<BindingState> {
        let ctx = &ctx.with_timeout(self.host.node()?.limits.timeout);
        self.authorize(ctx)?;
        if !self.pool.handoff {
            return Err(AffinityError::Unsupported.into());
        }
        let principal = self
            .pool
            .principal(ctx.principal())?
            .ok_or(AffinityError::Denied)?;
        let destination = phase.destination(&expected);
        if self.pool.binding_key(Some(&principal), &expected.key.key)? != expected.key
            || !valid(expected.instance.as_str())
            || !valid(destination.as_str())
        {
            return Err(AffinityError::Denied.into());
        }
        let receipt = phase.receipt(&expected)?;
        if let Some(local) = &self.local
            && local.id() == destination
        {
            return local.transfer(ctx, expected, phase, principal).await;
        }
        let destination = destination.clone();
        let preparing = matches!(phase, Phase::Prepare);
        let request = Transfer {
            contract: self.pool.clone(),
            principal,
            expected,
            phase,
        };
        let reply = if self.targets_local_gateway(&destination)? {
            self.invoke_local_gateway(ctx, LocalRequest::Handoff(request))
                .await?
                .ok_or(RouteError::Unavailable)?
        } else {
            if !self.remote {
                return Err(RouteError::Unavailable.into());
            }
            // Prepare may reach the old owner during an approved drain.
            // Commit needs a fresh admission on the chosen successor.
            let grant = self.selected(ctx, &destination, preparing).await?;
            if !lock(&grant.wire.routes)
                .get(self.name)
                .is_some_and(|offer| offer.handoff(grant.stamp.lease))
            {
                return Err(AffinityError::Unsupported.into());
            }
            let proxy = self.proxy::<GatewayService>(&grant)?;
            within(ctx, proxy.handoff(ctx, request))
                .await
                .map_err(|_| OutcomeUnknown)?
        };
        match reply {
            Reply::Claimed(state) if state == receipt => Ok(state),
            Reply::AffinityRejected(error) => Err(error.into()),
            Reply::Rejected(error) => Err(error.into()),
            _ => Err(OutcomeUnknown.into()),
        }
    }

    async fn dispatch(&self, ctx: &Ctx<'_, Call>, method: &str, payload: Value) -> Result<Value> {
        let binding = ctx.call_attachment::<BoundCall>().map(|route| &route.0);
        let instance = binding
            .map(|route| &route.instance)
            .or_else(|| ctx.call_attachment::<InstanceId>())
            .ok_or(RouteError::Denied)?;
        self.deliver(ctx, instance, method, payload, binding.cloned())
            .await
    }

    async fn deliver(
        &self,
        ctx: &Ctx<'_, Call>,
        instance: &InstanceId,
        method: &str,
        payload: Value,
        binding: Option<Binding>,
    ) -> Result<Value> {
        let ctx = &ctx.with_timeout(self.host.node()?.limits.timeout);
        self.authorize(ctx)?;
        if !self.pool.methods.contains_key(method) || !valid(instance.as_str()) {
            return Err(RouteError::Denied.into());
        }
        let principal = self.pool.principal(ctx.principal())?;
        match &binding {
            Some(route)
                if self.pool.binding_key(principal.as_ref(), &route.key.key)? != route.key =>
            {
                return Err(AffinityError::Denied.into());
            }
            None if self.pool.protected.contains(method) => {
                return Err(AffinityError::Denied.into());
            }
            _ => {}
        }
        if let Some(local) = &self.local
            && instance == local.id()
        {
            local.candidate(ctx)?;
            return local
                .deliver(ctx, instance.clone(), method, payload, principal, binding)
                .await?;
        }
        let bound_call = binding.is_some();
        let req = Request {
            contract: self.pool.clone(),
            action: Action::Deliver {
                instance: instance.clone(),
                method: method.into(),
                payload,
                principal,
                binding,
            },
        };
        // Never reselect or replay after entering the exchange. A lost reply
        // or indeterminate execution error needs application reconciliation.
        let reply = if self.targets_local_gateway(instance)? {
            Ok(self
                .invoke_local_gateway(ctx, LocalRequest::Exchange(req))
                .await?
                .ok_or(RouteError::Unavailable)?)
        } else {
            if !self.remote {
                return Err(RouteError::Unavailable.into());
            }
            let grant = self.selected(ctx, instance, bound_call).await?;
            let proxy = self.proxy(&grant)?;
            let deadline = ctx.deadline().ok_or(ScheduleError::InvalidConfiguration)?;
            tokio::time::timeout_at(deadline.into(), self.exchange(ctx, &proxy, req))
                .await
                .map_err(|_| OutcomeUnknown)?
        };
        match reply {
            Ok(Reply::Completed(value)) => Ok(value),
            Ok(Reply::Rejected(e)) => Err(e.into()),
            Ok(Reply::AffinityRejected(e)) => Err(e.into()),
            Err(e)
                if e.downcast_ref::<RemoteError>()
                    .is_some_and(RemoteError::confirmed_not_started)
                    || e.is::<ScheduleError>() =>
            {
                Err(e)
            }
            _ => Err(OutcomeUnknown.into()),
        }
    }
}
