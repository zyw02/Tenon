//! Optional transferable callbacks, live objects and deferred results. This is an
//! explicitly granted wire service. JSON is never searched for references.
//! Each grant belongs both to one plugin activation and one actual link.
use crate::catalog::Inbound;
use crate::{Peer, Result, channel::Wire, lock, valid};
use plugin_sdk::{Call, Ctx, ServiceFuture, Setup, service};
use plugin_sdk::{
    channel::Parent,
    envelope::{Body, Envelope, Failure, Outcome, ReceivedEnvelope, Stage},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;
mod deferred;
use deferred::Deferred;

type Token = [u8; 16];

/// A serialized copy denotes the *same* grant. To give independent release
/// rights to another plugin, explicitly retain a second grant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    identity: Token,
    grant: Token,
}

impl Reference {
    pub fn same_object(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

impl fmt::Debug for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Reference(..)")
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Operation {
    Call(Value),
    Get(String),
    Method(String, Value),
    Await,
}

#[service(key = "bridge.references", version = "1.0", wire)]
pub trait References {
    async fn invoke(
        &self,
        ctx: &Ctx<'_, Call>,
        reference: Reference,
        op: Operation,
    ) -> Result<Value>;
    /// Copy immediately. Use reserve + claim when the first reply can be lost.
    async fn retain(&self, reference: Reference) -> Result<Reference>;
    /// Allocate a token only. It carries no invocation rights until claimed.
    async fn reserve(&self, reference: Reference) -> Result<Reference>;
    /// Activate a received token. Retrying this step never creates a new grant.
    async fn claim(&self, reference: Reference) -> Result<()>;
    async fn release(&self, reference: Reference) -> Result<()>;
}

pub(crate) const REAP_RESERVATION: &str = "reap_reservation";

// The native Bridge advertises this maintenance operation alongside the same
// reference lease. It is outside the application-facing References contract.
#[service(
    key = "bridge.references",
    accessor = "native_reference_maintenance",
    version = "1.0",
    wire
)]
pub(crate) trait ReferenceMaintenance {
    async fn reap_reservation(&self, reference: Reference) -> Result<bool>;
}

struct ReapEndpoint {
    service: Arc<dyn Inbound>,
    scope: Scope,
    wire: Weak<Wire>,
}

impl Inbound for ReapEndpoint {
    fn run<'a>(
        &'a self,
        input: ReceivedEnvelope,
        parent: Option<&'a Parent<'_>>,
        deadline: std::time::Instant,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        let request = input.message();
        let Body::Request { method, .. } = &request.body else {
            return self.service.run(input, parent, deadline);
        };
        if method != REAP_RESERVATION {
            return self.service.run(input, parent, deadline);
        }
        Box::pin(async move {
            let request = input.message();
            let Body::Request {
                name,
                request_id,
                payload,
                ..
            } = &request.body
            else {
                return Err("expected a reference maintenance request".into());
            };
            let wire = self.wire.upgrade().ok_or("reference wire closed")?;
            wire.peer.check(request)?;
            let reject = |code: &str| Outcome::Error {
                request_id: request_id.clone(),
                error: Failure {
                    code: code.into(),
                    message: code.into(),
                    stage: Stage::Admission,
                    started: Some(false),
                },
            };
            let outcome = if request
                .check_service::<ReferenceMaintenanceService>()
                .is_err()
                || name.as_deref() != self.scope.name
            {
                reject("unsupported")
            } else if !self.service.current() {
                reject("revoked")
            } else if let Ok(reference) = Reference::deserialize(payload) {
                match self.scope.reap_expired(&wire, &reference) {
                    Some(gone) => Outcome::Ok {
                        request_id: request_id.clone(),
                        payload: gone.into(),
                    },
                    None => reject("revoked"),
                }
            } else {
                reject("invalid_payload")
            };
            Ok(wire
                .local
                .message(request.version.clone(), Body::Response(outcome)))
        })
    }

    fn cancel(&self, frame: &[u8]) -> Result<bool> {
        self.service.cancel(frame)
    }

    fn shutdown(&self) {
        self.service.shutdown();
    }

    fn current(&self) -> bool {
        self.service.current()
    }
}

type Handler = dyn for<'a, 'c> Fn(&'a Ctx<'c, Call>, Operation) -> ServiceFuture<'a, Result<Value>>
    + Send
    + Sync;
type Owner = Arc<AtomicBool>;

#[derive(Clone)]
struct Grant {
    identity: Token,
    owner: Owner,
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    Function(Arc<Handler>),
    Object(Arc<Handler>),
    Future(Arc<Deferred>),
}

struct Reservation {
    source: Reference,
    until: Instant,
}

#[derive(Default)]
struct Reservations {
    // Pending tokens never retain plugin code, objects or deferred work.
    tokens: BTreeMap<Token, Reservation>,
    deadlines: BTreeSet<(Instant, Token)>,
    sources: BTreeSet<(Token, Token)>,
}

impl Reservations {
    fn insert(&mut self, token: Token, reservation: Reservation) {
        self.deadlines.insert((reservation.until, token));
        self.sources.insert((reservation.source.grant, token));
        let previous = self.tokens.insert(token, reservation);
        debug_assert!(previous.is_none());
    }

    fn remove(&mut self, token: Token) {
        let reservation = self.tokens.remove(&token).expect("indexed reservation");
        self.deadlines.remove(&(reservation.until, token));
        self.sources.remove(&(reservation.source.grant, token));
    }

    fn reclaim_expired(&mut self, now: Instant) -> bool {
        if let Some(&(until, token)) = self.deadlines.first()
            && until <= now
        {
            self.remove(token);
            return true;
        }
        false
    }

    fn remove_source(&mut self, source: Token) {
        let children = (source, [0; 16])..=(source, [u8::MAX; 16]);
        while let Some((_, token)) = self.sources.range(children.clone()).next().copied() {
            self.remove(token);
        }
    }
}

#[derive(Default)]
struct State {
    wire: Weak<Wire>,
    futures: Option<deferred::Budget>,
    grants: BTreeMap<Token, Grant>,
    reservations: Reservations,
}

impl State {
    fn allocate(&mut self, capacity: usize, key: &Token) -> Result<()> {
        // Every insert needs just one slot. Back-to-back requests at capacity
        // only inspect the earliest deadline and reclaim at most one entry.
        if self.grants.len() + self.reservations.tokens.len() >= capacity
            && !self.reservations.reclaim_expired(Instant::now())
        {
            return Err("reference capacity exhausted".into());
        }
        if self.grants.contains_key(key) || self.reservations.tokens.contains_key(key) {
            return Err("reference already in use".into());
        }
        Ok(())
    }
}

/// Created by the local host. Bind the returned scope in the same component
/// that owns the callbacks. One peer can use a separate named service slot.
#[derive(Clone)]
pub struct Scope {
    state: Arc<Mutex<State>>,
    capacity: usize,
    name: Option<&'static str>,
}

impl Peer {
    /// Add the reference operation service to ordinary transit. The relay
    /// must opt in on both legs. This never creates a grant on its own.
    pub fn transit_references(&mut self) -> &mut Self {
        self.relay_references = true;
        self.transit()
    }

    /// Reserve a local service for this peer. Not included in discover().
    pub fn share_references(
        &mut self,
        name: Option<&'static str>,
        capacity: usize,
    ) -> Result<Scope> {
        if self.references.is_some() || !(1..=65536).contains(&capacity) {
            return Err("invalid reference limit or duplicate reference service".into());
        }
        self.export_methods::<ReferencesService>(name, ReferencesService::METHODS)?;
        let scope = Scope {
            state: Default::default(),
            capacity,
            name,
        };
        self.references = Some(scope.clone());
        Ok(scope)
    }
}

impl Scope {
    pub(crate) fn maintenance(
        &self,
        wire: &Wire,
        service: Arc<dyn Inbound>,
    ) -> Option<Arc<dyn Inbound>> {
        let bound = lock(&self.state).wire.clone();
        std::ptr::eq(bound.as_ptr(), wire).then(|| {
            Arc::new(ReapEndpoint {
                service,
                scope: self.clone(),
                wire: bound,
            }) as Arc<dyn Inbound>
        })
    }

    pub(crate) fn name(&self) -> Option<&'static str> {
        self.name
    }

    fn reap_expired(&self, wire: &Wire, reference: &Reference) -> Option<bool> {
        let mut state = lock(&self.state);
        if !std::ptr::eq(state.wire.as_ptr(), wire)
            || wire.stop.is_cancelled()
            || wire.finish.is_cancelled()
        {
            return None;
        }
        // Claim and reap check the same map under the same lock. An active
        // grant is never changed by the maintenance operation.
        if state.grants.contains_key(&reference.grant) {
            return Some(false);
        }
        match state.reservations.tokens.get(&reference.grant) {
            Some(pending) => {
                if pending.source.identity != reference.identity || Instant::now() < pending.until {
                    return Some(false);
                }
                state.reservations.remove(reference.grant);
                Some(true)
            }
            None => Some(true),
        }
    }

    pub(crate) fn connected(&self, wire: &Arc<Wire>) {
        // Never run plugin destructors while holding a registry lock.
        let old = {
            let mut state = lock(&self.state);
            state.wire = Arc::downgrade(wire);
            state.futures = Some(deferred::Budget::new(wire, self.capacity));
            (
                std::mem::take(&mut state.grants),
                std::mem::take(&mut state.reservations),
            )
        };
        drop(old);
    }

    pub(crate) fn disconnected(&self, wire: &Wire) {
        let old = {
            let mut state = lock(&self.state);
            if !std::ptr::eq(state.wire.as_ptr(), wire) {
                return;
            }
            state.wire = Weak::new();
            state.futures = None;
            (
                std::mem::take(&mut state.grants),
                std::mem::take(&mut state.reservations),
            )
        };
        drop(old);
    }

    /// Install the operation endpoint and register cleanup with this plugin.
    /// Clones of a publisher cannot create grants after its plugin is removed.
    pub fn provide(&self, ctx: &mut Ctx<'_, Setup>) -> Result<Publisher> {
        let publisher = Publisher {
            scope: self.clone(),
            owner: Arc::new(AtomicBool::new(true)),
        };
        let cleanup = publisher.clone();
        ctx.defer(move |_| {
            cleanup.close();
            Ok(())
        });
        match self.name {
            Some(name) => ctx.provide_named::<ReferencesService>(name, publisher.clone())?,
            None => ctx.provide::<ReferencesService>(publisher.clone())?,
        };
        Ok(publisher)
    }
}

fn random() -> Result<Token> {
    let mut value = [0; 16];
    getrandom::getrandom(&mut value)?;
    Ok(value)
}

/// Plugin-owned half of the service. Use a fresh publisher for each activation.
#[derive(Clone)]
pub struct Publisher {
    scope: Scope,
    owner: Owner,
}

impl Publisher {
    pub fn function<F>(&self, f: F) -> Result<Reference>
    where
        F: for<'a, 'c> Fn(&'a Ctx<'c, Call>, Value) -> ServiceFuture<'a, Result<Value>>
            + Send
            + Sync
            + 'static,
    {
        self.publish(|_, _| {
            let f: Arc<Handler> = Arc::new(move |ctx, op| match op {
                Operation::Call(args) => f(ctx, args),
                _ => Box::pin(async { Err("not an object".into()) }),
            });
            Ok((Kind::Function(f), ()))
        })
        .map(|(reference, ())| reference)
    }

    /// The plugin implements its own property and method allowlist.
    pub fn object<F>(&self, f: F) -> Result<Reference>
    where
        F: for<'a, 'c> Fn(&'a Ctx<'c, Call>, Operation) -> ServiceFuture<'a, Result<Value>>
            + Send
            + Sync
            + 'static,
    {
        self.publish(|_, _| Ok((Kind::Object(Arc::new(f)), ())))
            .map(|(reference, ())| reference)
    }

    /// Start one deferred computation. All grants to it observe the same
    /// settlement. Dropping an await does not cancel the computation, but
    /// releasing its last grant, revocation and link loss stop pending work.
    /// The timeout cannot exceed the host's configured connection timeout.
    pub fn future<F>(&self, timeout: Duration, work: F) -> Result<Reference>
    where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        let runtime = tokio::runtime::Handle::try_current()?;
        let (reference, producer) = self.publish(|state, wire| {
            if timeout.is_zero() || timeout > wire.limits.timeout {
                return Err("invalid deferred reference timeout".into());
            }
            let budget = state.futures.as_ref().ok_or("reference scope closed")?;
            let (deferred, producer) = Deferred::reserve(wire, budget, timeout)?;
            Ok((Kind::Future(Arc::new(deferred)), producer))
        })?;
        producer.spawn(runtime, work);
        Ok(reference)
    }

    fn publish<T>(
        &self,
        create: impl FnOnce(&State, &Wire) -> Result<(Kind, T)>,
    ) -> Result<(Reference, T)> {
        let reference = Reference {
            identity: random()?,
            grant: random()?,
        };
        let mut state = lock(&self.scope.state);
        let wire = self.available(&state)?;
        state.allocate(self.scope.capacity, &reference.grant)?;
        let (kind, start) = create(&state, &wire)?;
        state.grants.insert(
            reference.grant,
            Grant {
                identity: reference.identity,
                owner: self.owner.clone(),
                kind,
            },
        );
        Ok((reference, start))
    }

    fn available(&self, state: &State) -> Result<Arc<Wire>> {
        state
            .wire
            .upgrade()
            .filter(|wire| {
                self.owner.load(Ordering::Acquire)
                    && !wire.stop.is_cancelled()
                    && !wire.finish.is_cancelled()
            })
            .ok_or_else(|| "reference scope closed".into())
    }

    fn get<'a>(&self, state: &'a State, reference: &Reference) -> Result<&'a Grant> {
        self.available(state)?;
        state
            .grants
            .get(&reference.grant)
            .filter(|entry| {
                entry.identity == reference.identity && Arc::ptr_eq(&self.owner, &entry.owner)
            })
            .ok_or_else(|| "unknown or revoked reference".into())
    }

    fn close(&self) {
        let mut state = lock(&self.scope.state);
        self.owner.store(false, Ordering::Release);
        let retired: Vec<_> = state
            .grants
            .extract_if(.., |_, entry| Arc::ptr_eq(&entry.owner, &self.owner))
            .collect();
        for (key, _) in &retired {
            state.reservations.remove_source(*key);
        }
        drop(state);
        drop(retired);
    }

    /// The owner can withdraw every grant to an object, including retained
    /// copies. Calls already admitted follow the normal kernel drain rules.
    /// Pending deferred work and its waiters are stopped.
    pub fn revoke(&self, reference: &Reference) -> Result<()> {
        let mut state = lock(&self.scope.state);
        self.available(&state)?;
        let retired: Vec<_> = state
            .grants
            .extract_if(.., |_, entry| {
                entry.identity == reference.identity && Arc::ptr_eq(&entry.owner, &self.owner)
            })
            .collect();
        for (key, _) in &retired {
            state.reservations.remove_source(*key);
        }
        drop(state);
        if retired.is_empty() {
            return Err("unknown or revoked reference".into());
        }
        drop(retired);
        Ok(())
    }
}

impl References for Publisher {
    async fn invoke(
        &self,
        ctx: &Ctx<'_, Call>,
        reference: Reference,
        op: Operation,
    ) -> Result<Value> {
        if ctx.cancelled() {
            return Err("cancelled reference operation".into());
        }
        let kind = self.get(&lock(&self.scope.state), &reference)?.kind.clone();
        match (kind, &op) {
            (Kind::Function(handler), Operation::Call(_)) => handler(ctx, op).await,
            (Kind::Object(handler), Operation::Get(name) | Operation::Method(name, _))
                if valid(name) =>
            {
                handler(ctx, op).await
            }
            (Kind::Future(deferred), Operation::Await) => {
                let waiter = deferred.waiter();
                // Pending calls do not retain the grant or keep its work alive.
                drop(deferred);
                waiter.wait().await
            }
            _ => Err("invalid reference operation".into()),
        }
    }

    async fn retain(&self, reference: Reference) -> Result<Reference> {
        let key = random()?;
        let mut state = lock(&self.scope.state);
        let entry = self.get(&state, &reference)?.clone();
        state.allocate(self.scope.capacity, &key)?;
        state.grants.insert(key, entry);
        Ok(Reference {
            identity: reference.identity,
            grant: key,
        })
    }

    async fn reserve(&self, source: Reference) -> Result<Reference> {
        let key = random()?;
        let mut state = lock(&self.scope.state);
        self.get(&state, &source)?;
        let until = Instant::now() + self.available(&state)?.limits.timeout;
        state.allocate(self.scope.capacity, &key)?;
        let identity = source.identity;
        state
            .reservations
            .insert(key, Reservation { source, until });
        Ok(Reference {
            identity,
            grant: key,
        })
    }

    async fn claim(&self, reference: Reference) -> Result<()> {
        let mut state = lock(&self.scope.state);
        if self.get(&state, &reference).is_ok() {
            return Ok(());
        }
        let reservation = state
            .reservations
            .tokens
            .get(&reference.grant)
            .filter(|r| r.source.identity == reference.identity && Instant::now() < r.until)
            .ok_or("unknown or expired reservation")?;
        let entry = self.get(&state, &reservation.source)?.clone();
        state.reservations.remove(reference.grant);
        state.grants.insert(reference.grant, entry);
        Ok(())
    }

    async fn release(&self, reference: Reference) -> Result<()> {
        let retired = {
            let mut state = lock(&self.scope.state);
            if let Some(reservation) = state
                .reservations
                .tokens
                .get(&reference.grant)
                .filter(|r| r.source.identity == reference.identity)
            {
                self.get(&state, &reservation.source)?;
                state.reservations.remove(reference.grant);
                return Ok(());
            }
            self.get(&state, &reference)?;
            let removed = state.grants.remove(&reference.grant);
            state.reservations.remove_source(reference.grant);
            removed
        };
        drop(retired);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Limits, channel::Address};

    #[tokio::test(start_paused = true)]
    async fn full_registry_reclaims_only_one_expired_reservation_per_allocation() -> Result<()> {
        let mut state = State::default();
        let source = Reference {
            identity: [10; 16],
            grant: [11; 16],
        };
        let other = Reference {
            identity: [20; 16],
            grant: [21; 16],
        };
        let now = Instant::now();
        let later = now + Duration::from_secs(60);
        state.reservations.insert(
            [1; 16],
            Reservation {
                source: other,
                until: later,
            },
        );
        for byte in 2..=3 {
            state.reservations.insert(
                [byte; 16],
                Reservation {
                    source: source.clone(),
                    until: now,
                },
            );
        }
        for (expired, fresh) in [(2, 4), (3, 5)] {
            state.allocate(3, &[fresh; 16])?;
            assert!(!state.reservations.tokens.contains_key(&[expired; 16]));
            assert_eq!(state.reservations.tokens.len(), 2);
            state.reservations.insert(
                [fresh; 16],
                Reservation {
                    source: source.clone(),
                    until: later,
                },
            );
        }
        assert!(state.allocate(3, &[6; 16]).is_err());
        state.reservations.remove_source(source.grant);
        assert_eq!(state.reservations.tokens.len(), 1);
        assert!(state.reservations.tokens.contains_key(&[1; 16]));
        assert_eq!(state.reservations.deadlines.len(), 1);
        assert_eq!(state.reservations.sources.len(), 1);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn reservations_charge_capacity_without_holding_live_objects() -> Result<()> {
        let address = |peer: &str| Address {
            id: peer.into(),
            scope: "scope".into(),
            epoch: 1,
        };
        let (wire, _frames) = Wire::new(
            address("owner"),
            address("reader"),
            Limits::default(),
            Duration::ZERO,
        );
        let scope = Scope {
            state: Default::default(),
            capacity: 2,
            name: None,
        };
        scope.connected(&wire);
        let owner = Publisher {
            scope: scope.clone(),
            owner: Arc::new(AtomicBool::new(true)),
        };
        let root = owner.function(|_, v| Box::pin(async { Ok(v) }))?;
        let lost = owner.reserve(root.clone()).await?;
        assert!(owner.retain(root.clone()).await.is_err());
        assert!(owner.retain(lost.clone()).await.is_err());
        tokio::time::advance(wire.limits.timeout).await;
        assert!(owner.claim(lost.clone()).await.is_err());
        // A lost reservation must not permanently consume the spare slot.
        let live = owner.reserve(root.clone()).await?;
        assert!(owner.release(lost).await.is_err());
        owner.claim(live.clone()).await?;
        owner.claim(live.clone()).await?;
        owner.release(root).await?;
        let cancelled = owner.reserve(live.clone()).await?;
        owner.release(cancelled.clone()).await?;
        assert!(owner.claim(cancelled).await.is_err());
        let pending = owner.reserve(live.clone()).await?;
        owner.release(live).await?;
        assert!(owner.claim(pending).await.is_err());
        let root = owner.function(|_, v| Box::pin(async { Ok(v) }))?;
        let pending = owner.reserve(root.clone()).await?;
        owner.revoke(&root)?;
        assert!(owner.claim(pending).await.is_err());
        let root = owner.function(|_, v| Box::pin(async { Ok(v) }))?;
        let pending = owner.reserve(root).await?;
        owner.close();
        assert!(owner.claim(pending).await.is_err());
        let state = lock(&scope.state);
        assert!(state.grants.is_empty());
        assert!(state.reservations.tokens.is_empty());
        assert!(state.reservations.deadlines.is_empty());
        assert!(state.reservations.sources.is_empty());
        Ok(())
    }
}
