//! Drive private activation and unwind interrupted or partially started instances.

use std::future::poll_fn;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use super::{
    Gate, Generation, Kernel, Preparation, PreparationPermit, PrepareError, Prepared,
    ResolvedSelection, Scope, StartupWaiter, poll_synchronous, run_component,
};

use crate::availability::AvailabilityBasis;
use crate::component_batch::FactoryStart;
use crate::configuration::Configuration;
use crate::exclusive::ExclusiveLease;
use crate::preparation_cancellation::PreparationAttempt;
use crate::quota::InstancePermits;
use crate::resource::Resources;
use crate::service::Started;
use crate::task::{PendingTasks, TaskOwner, TaskPool};
use crate::{ComponentEvents, ServiceFuture, StartContext, StartResult};
#[cfg(feature = "ctx")]
use crate::{Plan, Suspension};

impl Kernel {
    pub(super) fn prepare_plan(
        &self,
        scope: &str,
        selection: ResolvedSelection,
        preparation: Preparation,
        cancellation: Option<PreparationAttempt>,
    ) -> Result<Prepared, PrepareError> {
        poll_synchronous(self.prepare_plan_async(
            scope,
            selection,
            preparation,
            cancellation,
            false,
        ))
    }

    pub(super) async fn prepare_plan_async(
        &self,
        scope: &str,
        selection: ResolvedSelection,
        mut preparation: Preparation,
        cancellation: Option<PreparationAttempt>,
        allow_async: bool,
    ) -> Result<Prepared, PrepareError> {
        let ResolvedSelection {
            managed,
            plan,
            configurations,
            catalog,
            factories,
        } = selection;
        let revision = crate::rules::successor(preparation.base_revision)
            .ok_or(PrepareError::RevisionExhausted)?;
        let event_scope: Arc<str> = Arc::from(scope);
        preparation.check_current(cancellation.as_ref())?;
        if !allow_async
            && let Some(&id) = plan.startup_order().iter().find(|&&id| {
                !preparation.resources.contains(id)
                    && matches!(&factories[id].start, FactoryStart::Async(_))
            })
        {
            return Err(PrepareError::AsyncStartupRequired(id));
        }
        let requested = plan.startup_order().len() - preparation.resources.len();
        let local = preparation
            .instance_quota
            .acquire_units(requested, |limit| PrepareError::ScopeInstanceLimit {
                scope: scope.to_owned(),
                limit,
                requested,
            })?;
        let global = self
            .core
            .instance_quota
            .as_ref()
            .map(|quota| {
                quota.acquire_units(requested, |limit| PrepareError::KernelInstanceLimit {
                    limit,
                    requested,
                })
            })
            .transpose()?;
        let mut instances = InstancePermits {
            scope: local,
            kernel: global,
        };
        let new_instances = plan
            .startup_order()
            .iter()
            .copied()
            .filter(|&id| !preparation.resources.contains(id));
        let mut leases = self
            .core
            .exclusive
            .reserve(&event_scope, &catalog, new_instances)?;
        let mut tasks = PendingTasks::default();
        #[cfg(feature = "ctx")]
        let mut restricted: Option<(Plan, Vec<Suspension>)> = None;
        for &id in plan.startup_order() {
            #[cfg(feature = "ctx")]
            if restricted
                .as_ref()
                .is_some_and(|(revised, _)| revised.dependencies(id).is_none())
            {
                continue;
            }
            if preparation.resources.contains(id) {
                continue;
            }
            preparation
                .continue_starting(&mut tasks, cancellation.as_ref(), allow_async)
                .await?;
            let manifest = catalog.manifest(id).expect("registered component").clone();
            #[cfg(feature = "scheduling")]
            let manifest = match self.core.channels.bind(manifest) {
                Ok(m) => m,
                Err(error) => {
                    drop(tasks);
                    return Err(PrepareError::Component {
                        id,
                        reason: error.to_string(),
                        cleanup: preparation.resources.rollback(allow_async).await,
                    });
                }
            };
            let manifest = Arc::new(manifest);
            let events = ComponentEvents {
                owner: Arc::new(TaskOwner::new(
                    manifest.clone(),
                    revision,
                    preparation.permit.serial,
                    Arc::downgrade(&self.core.state),
                    event_scope.clone(),
                    #[cfg(feature = "scheduling")]
                    self.core.clock.clone(),
                    #[cfg(feature = "scheduling")]
                    &self.core.waits,
                )),
            };
            #[cfg(feature = "joint-scheduling")]
            if let Err(error) = self
                .core
                .channels
                .attach(id, events.owner.services.as_ref())
            {
                drop(tasks);
                return Err(PrepareError::Component {
                    id,
                    reason: error.to_string(),
                    cleanup: preparation.resources.rollback(allow_async).await,
                });
            }
            let start = &factories[id].start;
            let configuration = configurations.get(id);
            let mut lease = leases.remove(id);
            if let Some(lease) = &mut lease {
                // Once startup can affect the resource, release requires cleanup.
                lease.require_cleanup();
            }
            let result = {
                let mut starting = StartingInstance {
                    resources: &mut preparation.resources,
                    component: Some(Started::new(manifest)),
                    events,
                    configuration,
                    lease,
                    capacity: Some(instances.take_one()),
                    disposal_failure: None,
                };
                let result = {
                    let (mut context, disposal_failure) =
                        starting.context(&preparation.task_pool, &mut tasks, cancellation.as_ref());
                    match start {
                        FactoryStart::Sync(start) => {
                            run_component(|| start(&mut context, configuration))
                                .map_err(StartupFailure::Component)
                        }
                        FactoryStart::Async(start) => {
                            match run_component(|| Ok(start(&mut context, configuration))) {
                                Ok(future) => {
                                    drive_startup(
                                        future,
                                        cancellation.as_ref(),
                                        disposal_failure,
                                        StartupWait {
                                            permit: &preparation.permit,
                                            base_revision: preparation.base_revision,
                                            availability: &preparation.availability,
                                        },
                                    )
                                    .await
                                }
                                Err(reason) => Err(StartupFailure::Component(reason)),
                            }
                        }
                    }
                };
                result.and_then(|()| starting.check_exports())
            };
            #[cfg(feature = "ctx")]
            if result.is_ok()
                && let Some(slots) = &preparation.resources.offers
                && slots.values().any(|s| s.owner() == id && !s.ready)
            {
                restricted = plan.restrict_services(slots.values());
            }
            match result {
                Ok(()) => {}
                Err(StartupFailure::Interrupted(cause)) => {
                    return Err(preparation.interrupt(&mut tasks, *cause, allow_async).await);
                }
                Err(StartupFailure::Component(reason)) => {
                    if cancellation
                        .as_ref()
                        .is_some_and(PreparationAttempt::is_cancelled)
                    {
                        return Err(preparation
                            .interrupt(&mut tasks, PrepareError::Cancelled, allow_async)
                            .await);
                    }
                    drop(tasks);
                    return Err(PrepareError::Component {
                        id,
                        reason,
                        cleanup: preparation.resources.rollback(allow_async).await,
                    });
                }
            }
        }

        preparation
            .continue_starting(&mut tasks, cancellation.as_ref(), allow_async)
            .await?;
        #[cfg(feature = "ctx")]
        let (plan, managed) = if let Some((revised, suspended)) = restricted {
            let mut managed = managed;
            if let Some(target) = &mut managed {
                target.report.suspended.extend(suspended);
            }
            preparation.resources.restrict(&revised);
            (revised, managed)
        } else {
            (plan, managed)
        };
        // Factories can report an unavailable service during preparation.
        // Such a restriction cannot weaken a planned edit's retention guard.
        if let Some(&id) = preparation
            .retain
            .iter()
            .find(|&&id| plan.dependencies(id).is_none())
        {
            return Err(preparation
                .interrupt(&mut tasks, PrepareError::RetentionRequired(id), allow_async)
                .await);
        }
        #[cfg(feature = "ctx")]
        if let Err((id, reason)) = preparation
            .resources
            .start_fibers(
                &preparation.task_pool,
                &mut tasks,
                &FiberStartup {
                    cancellation: cancellation.as_ref(),
                    allow_async,
                    permit: &preparation.permit,
                    base_revision: preparation.base_revision,
                    availability: &preparation.availability,
                },
            )
            .await
        {
            drop(tasks);
            return Err(PrepareError::Component {
                id,
                reason,
                cleanup: preparation.resources.rollback(allow_async).await,
            });
        }
        if let Err((id, error)) = tasks.park(&preparation.resources, &plan) {
            drop(tasks);
            return Err(PrepareError::Component {
                id,
                reason: error.to_string(),
                cleanup: preparation.resources.rollback(allow_async).await,
            });
        }
        preparation
            .continue_starting(&mut tasks, cancellation.as_ref(), allow_async)
            .await?;
        let Preparation {
            base_revision,
            availability,
            resources,
            task_pool,
            permit,
            ..
        } = preparation;
        let owners = resources.owners();
        let imports = crate::service::ImportIndex::new(&owners, &resources.bindings);
        Ok(Prepared {
            owner: Arc::downgrade(&self.core.identity),
            base_revision,
            availability,
            tasks,
            generation: Arc::new(Generation {
                listener_index: Default::default(),
                #[cfg(feature = "ctx")]
                has_provisions: resources.offers.is_some(),
                #[cfg(feature = "scheduling")]
                job_pins: Mutex::default(),
                managed,
                child_leases: Arc::new(()),
                state: Arc::downgrade(&self.core.state),
                scope: scope.to_owned(),
                revision,
                plan,
                bindings: resources.bindings.clone(),
                imports,
                owners,
                resources: Mutex::new(Some(resources)),
                task_pool,
                gate: Gate::default(),
            }),
            permit,
            cancellation,
        })
    }
}

// Insert even a partially started instance into the private resources. The
// startup future is disposed before this guard, so deferred cleanups still
// have access to dependencies and reservations when preparation is dropped.
struct StartingInstance<'a> {
    resources: &'a mut Resources,
    component: Option<Started>,
    events: ComponentEvents,
    configuration: Option<&'a Configuration>,
    lease: Option<ExclusiveLease>,
    capacity: Option<InstancePermits>,
    disposal_failure: Option<String>,
}

impl StartingInstance<'_> {
    fn context<'a>(
        &'a mut self,
        task_pool: &'a Arc<TaskPool>,
        tasks: &'a mut PendingTasks,
        cancellation: Option<&'a PreparationAttempt>,
    ) -> (StartContext<'a>, &'a mut Option<String>) {
        (
            StartContext {
                #[cfg(feature = "ctx")]
                labels: self
                    .configuration
                    .map(|cfg| {
                        crate::service::scoped::Labels::default().configured(cfg.value.clone())
                    })
                    .unwrap_or_default(),
                bindings: &self.resources.bindings,
                component: self.component.as_mut().expect("starting component"),
                events: &self.events,
                task_pool,
                pending_tasks: tasks,
                preparation: cancellation,
            },
            &mut self.disposal_failure,
        )
    }

    fn check_exports(&self) -> Result<(), StartupFailure> {
        let component = self.component.as_ref().expect("starting component");
        for export in &component.manifest.exports {
            let service = export.key();
            #[cfg(feature = "ctx")]
            if component.local.declares(service) {
                continue;
            }
            if !component.bindings.contains_key(&service) {
                return Err(StartupFailure::Component(format!(
                    "declared service {service} was not published"
                )));
            }
        }
        Ok(())
    }
}

impl Drop for StartingInstance<'_> {
    fn drop(&mut self) {
        let mut component = self.component.take().expect("starting component");
        if let Some(reason) = self.disposal_failure.take() {
            // Record the failed Future destructor with its other cleanup
            // results so exclusive resources remain quarantined.
            component
                .cleanup
                .push(crate::service::Cleanup::Sync(Box::new(move |_| {
                    Err(reason.into())
                })));
        }
        self.resources.start(
            component,
            self.events.owner.clone(),
            self.configuration,
            self.lease.take(),
            self.capacity.take().expect("starting instance capacity"),
        );
    }
}

#[cfg(feature = "ctx")]
pub(crate) struct FiberStartup<'a> {
    pub(crate) cancellation: Option<&'a PreparationAttempt>,
    pub(crate) allow_async: bool,
    permit: &'a PreparationPermit,
    base_revision: u64,
    availability: &'a AvailabilityBasis,
}
#[cfg(feature = "ctx")]
impl FiberStartup<'_> {
    pub(crate) async fn run(&self, future: ServiceFuture<'_, StartResult>) -> Result<(), String> {
        let mut failure = None;
        drive_startup(
            future,
            self.cancellation,
            &mut failure,
            StartupWait {
                permit: self.permit,
                base_revision: self.base_revision,
                availability: self.availability,
            },
        )
        .await
        .map_err(|reason| match reason {
            StartupFailure::Component(msg) => msg,
            StartupFailure::Interrupted(reason) => reason.to_string(),
        })
    }
}
enum StartupFailure {
    Component(String),
    Interrupted(Box<PrepareError>),
}

struct StartupOperation<'call, 'record> {
    future: Option<ServiceFuture<'call, StartResult>>,
    disposal_failure: &'record mut Option<String>,
}

impl StartupOperation<'_, '_> {
    fn dispose(&mut self) {
        if let Some(future) = self.future.take()
            && let Err(reason) = run_component(|| {
                drop(future);
                Ok(())
            })
        {
            *self.disposal_failure = Some(reason);
        }
    }
}

impl Drop for StartupOperation<'_, '_> {
    fn drop(&mut self) {
        self.dispose();
    }
}

async fn drive_startup(
    future: ServiceFuture<'_, StartResult>,
    cancellation: Option<&PreparationAttempt>,
    disposal_failure: &mut Option<String>,
    startup_wait: StartupWait<'_>,
) -> Result<(), StartupFailure> {
    let mut operation = StartupOperation {
        future: Some(future),
        disposal_failure,
    };
    let wake = cancellation.map(PreparationAttempt::wake_on_cancel);
    let outcome = poll_fn(|cx| {
        let current = wake.as_ref().map_or(Ok(()), |wake| wake.check(cx.waker()));
        if let Err(cause) = current.and_then(|()| startup_wait.check(cx.waker())) {
            return Poll::Ready(Err(cause));
        }
        let step = run_component(|| {
            let future = operation.future.as_mut().expect("starting future");
            match future.as_mut().poll(cx) {
                Poll::Pending => Ok(Poll::Pending),
                Poll::Ready(result) => result.map(Poll::Ready),
            }
        });
        match step {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(())) => Poll::Ready(Ok(Ok(()))),
            Err(reason) => Poll::Ready(Ok(Err(reason))),
        }
    })
    .await;
    drop(wake);
    drop(startup_wait);
    operation.dispose();
    match outcome {
        Ok(Ok(())) if operation.disposal_failure.is_some() => Err(StartupFailure::Component(
            "asynchronous startup future failed during disposal".into(),
        )),
        Ok(result) => result.map_err(StartupFailure::Component),
        Err(cause) => Err(StartupFailure::Interrupted(Box::new(cause))),
    }
}

impl Preparation {
    async fn continue_starting(
        &mut self,
        tasks: &mut PendingTasks,
        cancellation: Option<&PreparationAttempt>,
        allow_async: bool,
    ) -> Result<(), PrepareError> {
        match self.check_current(cancellation) {
            Ok(()) => Ok(()),
            Err(cause) => Err(self.interrupt(tasks, cause, allow_async).await),
        }
    }

    async fn interrupt(
        &mut self,
        tasks: &mut PendingTasks,
        cause: PrepareError,
        allow_async: bool,
    ) -> PrepareError {
        // Stop private workers before releasing dependencies and reservations.
        drop(std::mem::take(tasks));
        let cleanup = self.resources.rollback(allow_async).await;
        if cleanup.is_empty() {
            cause
        } else {
            PrepareError::Interrupted {
                cause: Box::new(cause),
                cleanup,
            }
        }
    }

    fn check_current(&self, cancellation: Option<&PreparationAttempt>) -> Result<(), PrepareError> {
        self.permit
            .check_current(self.base_revision, &self.availability, cancellation)
    }
}

impl PreparationPermit {
    pub(super) fn catalog_current(&self, scope: &Scope) -> bool {
        !self.managed || scope.catalog_watches.contains_key(&self.serial)
    }

    fn check_current(
        &self,
        base_revision: u64,
        availability: &AvailabilityBasis,
        cancellation: Option<&PreparationAttempt>,
    ) -> Result<(), PrepareError> {
        if cancellation.is_some_and(PreparationAttempt::is_cancelled) {
            return Err(PrepareError::Cancelled);
        }
        let state = self.state.upgrade().expect("owning kernel");
        let state = state.lock().expect("kernel state");
        let scope = &state.scopes[&self.scope];
        scope.check_preparation(self, base_revision, availability)
    }
}

struct StartupWait<'a> {
    permit: &'a PreparationPermit,
    base_revision: u64,
    availability: &'a AvailabilityBasis,
}

impl StartupWait<'_> {
    fn check(&self, waker: &Waker) -> Result<(), PrepareError> {
        let waker = waker.clone();
        let previous = {
            let state = self.permit.state.upgrade().expect("owning kernel");
            let mut state = state.lock().expect("kernel state");
            let scope = state
                .scopes
                .get_mut(&self.permit.scope)
                .expect("reserved scope");
            // Check and register together so invalidation cannot miss a
            // startup that is about to yield with no source of its own wake.
            scope.check_preparation(self.permit, self.base_revision, self.availability)?;
            if let Some(waiter) = scope
                .startup_waiters
                .iter_mut()
                .find(|waiter| waiter.serial == self.permit.serial)
            {
                Some(std::mem::replace(&mut waiter.waker, waker))
            } else {
                scope.startup_waiters.push(StartupWaiter {
                    ancestors: self.permit.ancestors.clone(),
                    serial: self.permit.serial,
                    availability: self.availability.clone(),
                    waker,
                });
                None
            }
        };
        let _ = run_component(|| {
            drop(previous);
            Ok(())
        });
        Ok(())
    }
}

impl Drop for StartupWait<'_> {
    fn drop(&mut self) {
        let state = self.permit.state.upgrade().expect("owning kernel");
        let waiter = {
            let mut state = state.lock().expect("kernel state");
            let scope = state
                .scopes
                .get_mut(&self.permit.scope)
                .expect("reserved scope");
            scope
                .startup_waiters
                .iter()
                .position(|waiter| waiter.serial == self.permit.serial)
                .map(|index| scope.startup_waiters.swap_remove(index))
        };
        let _ = run_component(|| {
            drop(waiter);
            Ok(())
        });
    }
}

impl Scope {
    fn check_preparation(
        &self,
        permit: &PreparationPermit,
        base_revision: u64,
        availability: &AvailabilityBasis,
    ) -> Result<(), PrepareError> {
        use crate::rules::ActivationFault;
        self.check_open(&permit.scope)?;
        let changed = self.availability.changed_component(availability);
        let current = self.revision();
        match crate::rules::activation_fault(
            permit
                .ancestors
                .iter()
                .all(|epoch| epoch.strong_count() != 0),
            permit.catalog_current(self),
            changed.is_some(),
            base_revision,
            current,
        ) {
            None => Ok(()),
            Some(ActivationFault::Parent) => Err(PrepareError::ParentChanged),
            Some(ActivationFault::Catalog) => Err(PrepareError::TargetChanged),
            Some(ActivationFault::Availability) => Err(PrepareError::AvailabilityChanged(
                changed.expect("changed activation input"),
            )),
            Some(ActivationFault::Revision) => Err(PrepareError::Stale {
                expected: base_revision,
                current,
            }),
        }
    }
}
