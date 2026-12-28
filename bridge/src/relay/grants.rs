//! Ownership of independently retained grants that cross this relay.
use super::*;
use crate::references::{
    REAP_RESERVATION, Reference, ReferenceMaintenanceService, ReferencesService,
};
use kernel::ScheduleError;
use plugin_sdk::channel::{OutcomeUnknown, RemoteError};
use std::{collections::VecDeque, ops::Bound, sync::Weak, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

tokio::task_local! {
    pub(super) static REFERENCES: Option<Arc<Ledger>>;
}

/// One downstream service lease. A closed ledger immediately retires
/// successful receipts that arrive after the lease's withdrawal.
pub(crate) struct Ledger {
    capacity: Arc<Budget>,
    children: Mutex<Option<Vec<Child>>>,
    can_reap: bool,
}
impl Ledger {
    pub(super) fn new(wire: &Wire, can_reap: bool) -> Self {
        Self {
            capacity: wire.relay_grants.clone(),
            children: Mutex::new(Some(Vec::new())),
            can_reap,
        }
    }

    pub(crate) fn close(&self) {
        let retired = lock(&self.children).take();
        if let Some(children) = retired {
            for child in children {
                child.release();
            }
        }
    }

    pub(super) fn observe(
        self: &Arc<Self>,
        forward: &Forward,
        payload: &Value,
    ) -> Result<Option<Observation>> {
        let route = Route {
            wire: Arc::downgrade(&forward.link.wire),
            lease: forward.link.lease,
            name: forward.name.clone(),
        };
        match forward.method.as_str() {
            "retain" | "reserve" => {
                let parent = Reference::deserialize(payload)?;
                let children = lock(&self.children);
                if children.is_none() {
                    return Err(ScheduleError::PermissionDenied.into());
                }
                let downstream = self.capacity.acquire()?;
                let upstream = forward.link.wire.relay_grants.acquire()?;
                let capacity = Capacity {
                    downstream,
                    upstream,
                };
                Ok(Some(Observation::New {
                    ledger: self.clone(),
                    route,
                    parent,
                    capacity,
                    reservation: forward.method == "reserve",
                }))
            }
            "release" | REAP_RESERVATION => {
                let reference = Reference::deserialize(payload)?;
                Ok(Some(Observation::Release {
                    ledger: self.clone(),
                    route,
                    reference,
                    conditional: forward.method == REAP_RESERVATION,
                }))
            }
            _ => Ok(None),
        }
    }

    fn record(self: &Arc<Self>, mut child: Child, reservation: bool) {
        if let Some(children) = lock(&self.children).as_mut() {
            if reservation
                && self.can_reap
                && let Some(wire) = child.route.wire.upgrade()
            {
                child.probe = Some(Registration::new(self, &wire, &child));
            }
            children.push(child);
            return;
        }
        child.release();
    }

    fn forget(&self, route: &Route, reference: &Reference) {
        let mut state = lock(&self.children);
        if let Some(children) = state.as_mut()
            && let Some(at) = children.iter().position(|c| {
                c.route.lease == route.lease
                    && Weak::ptr_eq(&c.route.wire, &route.wire)
                    && &c.reference == reference
            })
        {
            children.swap_remove(at);
        }
    }
}

pub(crate) struct Budget {
    permits: Arc<Semaphore>,
    pending: Mutex<Candidates>,
}

#[derive(Default)]
struct Candidates {
    registrations: BTreeMap<usize, Weak<Candidate>>,
    cursor: usize,
    next_probe: Option<Instant>,
}

impl Budget {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(limit)),
            pending: Mutex::new(Candidates::default()),
        }
    }

    fn acquire(&self) -> Result<OwnedSemaphorePermit> {
        self.permits.clone().try_acquire_owned().map_err(|_| {
            self.probe();
            ScheduleError::QueueFull.into()
        })
    }

    fn probe(&self) {
        let candidate = {
            let mut state = lock(&self.pending);
            let now = Instant::now();
            if state.next_probe.is_some_and(|next| now < next) {
                return;
            }
            let Some((&id, candidate)) = state
                .registrations
                .range((Bound::Excluded(state.cursor), Bound::Unbounded))
                .next()
                .or_else(|| state.registrations.first_key_value())
            else {
                return;
            };
            let candidate = candidate.upgrade();
            state.cursor = id;
            state.next_probe = Some(now + Duration::from_millis(10));
            candidate
        };
        if let Some(candidate) = candidate
            && let Some(wire) = candidate.route.wire.upgrade()
            && let Ok(permit) = wire.reference_cleanup.probe.clone().try_acquire_owned()
        {
            Cleanup::enqueue(
                wire,
                Work::Probe {
                    candidate,
                    _permit: permit,
                },
            );
        }
    }
}

struct Candidate {
    ledger: Weak<Ledger>,
    reference: Reference,
    route: Route,
    budgets: [Weak<Budget>; 2],
}

struct Registration(Arc<Candidate>);
impl Registration {
    fn new(ledger: &Arc<Ledger>, wire: &Wire, child: &Child) -> Self {
        let budgets = [&ledger.capacity, &wire.relay_grants];
        let candidate = Arc::new(Candidate {
            ledger: Arc::downgrade(ledger),
            reference: child.reference.clone(),
            route: child.route.clone(),
            budgets: budgets.map(Arc::downgrade),
        });
        let id = Arc::as_ptr(&candidate) as usize;
        for budget in budgets {
            lock(&budget.pending)
                .registrations
                .insert(id, Arc::downgrade(&candidate));
        }
        Self(candidate)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let id = Arc::as_ptr(&self.0) as usize;
        for budget in self.0.budgets.iter().filter_map(Weak::upgrade) {
            lock(&budget.pending).registrations.remove(&id);
        }
    }
}

#[derive(Clone)]
pub(crate) struct Route {
    wire: Weak<Wire>,
    lease: u64,
    name: Option<String>,
}

pub(crate) struct Capacity {
    downstream: OwnedSemaphorePermit,
    upstream: OwnedSemaphorePermit,
}

struct Child {
    route: Route,
    reference: Reference,
    capacity: Capacity,
    probe: Option<Registration>,
}
impl Child {
    fn release(self) {
        // Drop downstream capacity immediately. Keep the upstream reservation
        // through cleanup, even across repeated downstream reconnects.
        let Self {
            route,
            reference,
            probe,
            capacity: Capacity {
                downstream,
                upstream,
            },
        } = self;
        drop(probe);
        drop(downstream);
        if let Some(wire) = route.wire.upgrade() {
            Cleanup::enqueue(
                wire,
                Work::Release(Retirement {
                    route,
                    reference,
                    _permit: upstream,
                }),
            );
        }
    }
}

struct Retirement {
    route: Route,
    reference: Reference,
    _permit: OwnedSemaphorePermit,
}

enum Work {
    Release(Retirement),
    Probe {
        candidate: Arc<Candidate>,
        _permit: OwnedSemaphorePermit,
    },
}

pub(crate) struct Cleanup {
    work: Mutex<Option<VecDeque<Work>>>,
    probe: Arc<Semaphore>,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            work: Mutex::new(None),
            probe: Arc::new(Semaphore::new(1)),
        }
    }
}

impl Cleanup {
    fn enqueue(wire: Arc<Wire>, retired: Work) {
        {
            let mut queue = lock(&wire.reference_cleanup.work);
            if let Some(work) = queue.as_mut() {
                work.push_back(retired);
                return;
            }
            *queue = Some(VecDeque::from([retired]));
        }
        tokio::spawn(Self::run(wire));
    }

    async fn run(wire: Arc<Wire>) {
        let first_delay = Duration::from_millis(10);
        let mut delay = first_delay;
        loop {
            let work = {
                let mut queue = lock(&wire.reference_cleanup.work);
                if wire.stop.is_cancelled() || wire.finish.is_cancelled() {
                    queue.take();
                    return;
                }
                let Some(work) = queue.as_mut().and_then(VecDeque::pop_front) else {
                    queue.take();
                    return;
                };
                work
            };
            // A retry still targets the original lease and grant.
            if work.perform(&wire).await {
                lock(&wire.reference_cleanup.work)
                    .as_mut()
                    .expect("running cleanup")
                    .push_back(work);
                tokio::select! {
                    _ = wire.stop.cancelled() => {}
                    _ = wire.finish.cancelled() => {}
                    _ = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(Duration::from_secs(1));
            } else {
                delay = first_delay;
            }
        }
    }
}

impl Work {
    async fn perform(&self, wire: &Arc<Wire>) -> bool {
        match self {
            Self::Release(work) => work
                .release(wire)
                .await
                .is_err_and(|error| retryable(&*error)),
            Self::Probe { candidate, .. } => {
                if let Some(ledger) = candidate.ledger.upgrade()
                    && candidate.reap(wire).await.is_ok_and(|gone| gone)
                {
                    ledger.forget(&candidate.route, &candidate.reference);
                }
                false
            }
        }
    }
}

struct Release(Outgoing);
impl Exchange for Release {
    fn exchange<'a>(
        &'a self,
        request: Envelope,
        parent: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        self.0.cleanup(request, parent)
    }
    fn cancel(&self, request: Envelope) {
        self.0.cancel(request);
    }
}

impl Retirement {
    async fn release(&self, wire: &Arc<Wire>) -> Result<()> {
        let link = Outgoing {
            wire: wire.clone(),
            lease: self.route.lease,
            methods: Arc::new(BTreeSet::from(["release".into()])),
        };
        let proxy = Remote::<ReferencesService>::new(
            wire.local.identity()?,
            wire.peer.identity()?,
            Release(link),
        );
        let proxy = match &self.route.name {
            Some(name) => proxy.named(name),
            None => proxy,
        };
        proxy
            .request("release", serde_json::to_value(&self.reference)?, None)
            .await?;
        Ok(())
    }
}

impl Candidate {
    async fn reap(&self, wire: &Arc<Wire>) -> Result<bool> {
        let link = Outgoing {
            wire: wire.clone(),
            lease: self.route.lease,
            methods: Arc::new(BTreeSet::from([REAP_RESERVATION.into()])),
        };
        let proxy = Remote::<ReferenceMaintenanceService>::new(
            wire.local.identity()?,
            wire.peer.identity()?,
            Release(link),
        );
        let proxy = match &self.route.name {
            Some(name) => proxy.named(name),
            None => proxy,
        };
        Ok(proxy
            .request(
                REAP_RESERVATION,
                serde_json::to_value(&self.reference)?,
                None,
            )
            .await?
            .as_bool()
            == Some(true))
    }
}

pub(super) fn retryable(error: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        error.downcast_ref::<ScheduleError>(),
        Some(ScheduleError::QueueFull | ScheduleError::DeadlineExceeded)
    ) || error.is::<OutcomeUnknown>()
        || error.downcast_ref::<RemoteError>().is_some_and(|e| {
            e.confirmed_not_started()
                && matches!(
                    e.0.code.as_str(),
                    "queue_full" | "deadline_exceeded" | "busy"
                )
        })
}

pub(crate) enum Observation {
    New {
        ledger: Arc<Ledger>,
        route: Route,
        parent: Reference,
        capacity: Capacity,
        reservation: bool,
    },
    Release {
        ledger: Arc<Ledger>,
        route: Route,
        reference: Reference,
        conditional: bool,
    },
}
impl Observation {
    pub(crate) fn creates_grant(&self) -> bool {
        matches!(self, Self::New { .. })
    }

    pub(crate) fn receive(self, response: &Body, deliver: bool) -> Result<()> {
        let Body::Response(Outcome::Ok { payload, .. }) = response else {
            return Ok(());
        };
        match self {
            Self::New {
                ledger,
                route,
                parent,
                capacity,
                reservation,
            } => {
                let reference = Reference::deserialize(payload)?;
                if reference == parent || !reference.same_object(&parent) {
                    return Err("invalid independent reference".into());
                }
                let child = Child {
                    route,
                    reference,
                    capacity,
                    probe: None,
                };
                if deliver {
                    ledger.record(child, reservation);
                } else {
                    child.release();
                }
            }
            Self::Release {
                ledger,
                route,
                reference,
                conditional,
            } => {
                let removed = if conditional {
                    payload.as_bool() == Some(true)
                } else {
                    payload.is_null()
                };
                if removed {
                    ledger.forget(&route, &reference);
                }
            }
        }
        Ok(())
    }
}
