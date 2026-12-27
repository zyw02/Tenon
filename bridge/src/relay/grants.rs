//! Ownership of independently retained grants that cross this relay.
use super::*;
use crate::references::{Reference, ReferencesService};
use kernel::ScheduleError;
use plugin_sdk::channel::{OutcomeUnknown, RemoteError};
use std::{collections::VecDeque, sync::Weak, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

tokio::task_local! {
    pub(super) static REFERENCES: Option<Arc<Ledger>>;
}

/// One downstream service lease. A closed ledger immediately retires
/// successful receipts that arrive after the lease's withdrawal.
pub(crate) struct Ledger {
    capacity: Arc<Semaphore>,
    children: Mutex<Option<Vec<Child>>>,
}
impl Ledger {
    pub(super) fn new(wire: &Wire) -> Self {
        Self {
            capacity: wire.relay_grants.clone(),
            children: Mutex::new(Some(Vec::new())),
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
                let downstream = permit(&self.capacity)?;
                let upstream = permit(&forward.link.wire.relay_grants)?;
                let capacity = Capacity {
                    downstream,
                    upstream,
                };
                Ok(Some(Observation::New {
                    ledger: self.clone(),
                    route,
                    parent,
                    capacity,
                }))
            }
            "release" => {
                let reference = Reference::deserialize(payload)?;
                Ok(Some(Observation::Release {
                    ledger: self.clone(),
                    route,
                    reference,
                }))
            }
            _ => Ok(None),
        }
    }

    fn record(&self, child: Child) {
        if let Some(children) = lock(&self.children).as_mut() {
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

fn permit(capacity: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit> {
    Ok(capacity
        .clone()
        .try_acquire_owned()
        .map_err(|_| ScheduleError::QueueFull)?)
}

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
}
impl Child {
    fn release(self) {
        // Drop downstream capacity immediately. Keep the upstream reservation
        // through cleanup, even across repeated downstream reconnects.
        let Self {
            route,
            reference,
            capacity: Capacity {
                downstream,
                upstream,
            },
        } = self;
        drop(downstream);
        if let Some(wire) = route.wire.upgrade() {
            Cleanup::enqueue(
                wire,
                Retirement {
                    route,
                    reference,
                    _permit: upstream,
                },
            );
        }
    }
}

struct Retirement {
    route: Route,
    reference: Reference,
    _permit: OwnedSemaphorePermit,
}

#[derive(Default)]
pub(crate) struct Cleanup(Mutex<Option<VecDeque<Retirement>>>);

impl Cleanup {
    fn enqueue(wire: Arc<Wire>, retired: Retirement) {
        {
            let mut queue = lock(&wire.reference_cleanup.0);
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
                let mut queue = lock(&wire.reference_cleanup.0);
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
            if work
                .release(&wire)
                .await
                .is_err_and(|error| retryable(&*error))
            {
                lock(&wire.reference_cleanup.0)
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
    },
    Release {
        ledger: Arc<Ledger>,
        route: Route,
        reference: Reference,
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
            } => {
                let reference = Reference::deserialize(payload)?;
                if reference == parent || !reference.same_object(&parent) {
                    return Err("invalid independent reference".into());
                }
                let child = Child {
                    route,
                    reference,
                    capacity,
                };
                if deliver {
                    ledger.record(child);
                } else {
                    child.release();
                }
            }
            Self::Release {
                ledger,
                route,
                reference,
            } => {
                ledger.forget(&route, &reference);
            }
        }
        Ok(())
    }
}
