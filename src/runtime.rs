//! Runtime state and public types shared by the lifecycle modules.
//! Registration changes the catalog. Preparation reserves one candidate,
//! startup builds it privately, and publication switches the active view.
//! Withdrawal revokes access on faults. Retirement drains old views and
//! delegates resumable cleanup to the reaper.

mod admission;
mod builder;
mod composition;
mod diagnostics;
mod events;
mod preparation;
mod publication;
mod reaper;
mod reconciliation;
mod registration;
mod retirement;
mod startup;
mod tasks;
mod withdrawal;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::availability::{Availability, AvailabilityBasis};
use crate::component_batch::{Factory, FactoryRegistration, FactoryStart};
use crate::configuration::{Configuration, Configurations};
use crate::exclusive::{ExclusiveLease, ExclusiveResources};
use crate::inline_event::{Listeners, Snapshot};
use crate::message::{EventWaits, MessageLimits, Messages, WakeBatch};
use crate::preparation_cancellation::PreparationAttempt;
use crate::quota::{InstancePermits, Permit, Quota, ScopeLimits};
use crate::resource::{Owners, Resources};
use crate::service::{Bindings, Started};
use crate::task::{AsyncTaskExecutor, InstanceId, PendingTasks, TaskOwner, TaskPool};
use crate::{
    AssemblyError, AvailabilityError, CallError, Catalog, CommitEvent, ComponentBatch,
    ComponentEvents, ComponentInstance, ComponentSelection, ComponentState,
    ExclusiveResourceConflict, ExclusiveResourceFailure, Plan, RegisteredService, RegistrySnapshot,
    ScopeChange, ScopePhase, Service, ServiceFuture, ServiceKey, StaleRegistry, StartResult,
    Suspension,
};

use composition::Managed;
pub(crate) use composition::{ParentView, Recovery};
pub use composition::{Target, TargetReport};
#[cfg(feature = "scheduling")]
pub use diagnostics::ProviderSnapshot;
pub use diagnostics::ScopeSnapshot;

struct ResolvedSelection {
    managed: Option<Managed>,
    plan: Plan,
    configurations: Arc<Configurations>,
    catalog: Arc<Catalog>,
    factories: BTreeMap<&'static str, Factory>,
}

fn unconfigured<'a>(selected: &[&'a str]) -> Vec<ComponentSelection<'a>> {
    selected
        .iter()
        .copied()
        .map(ComponentSelection::new)
        .collect()
}

fn poll_synchronous<T>(operation: impl Future<Output = T>) -> T {
    let mut operation = std::pin::pin!(operation);
    match operation
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(result) => result,
        Poll::Pending => unreachable!("synchronous preparation suspended"),
    }
}

#[derive(Default)]
pub struct KernelBuilder {
    components: ComponentBatch,
    #[cfg(feature = "scheduling")]
    channels: crate::scheduling::Channels,
    #[cfg(feature = "scheduling")]
    blocking: Option<crate::BlockingLimits>,
    #[cfg(all(feature = "scheduling", feature = "ctx"))]
    wait_timer: Option<Box<crate::scheduling::WaitTimer>>,
    default_scope_limits: ScopeLimits,
    kernel_call_limit: Option<NonZeroUsize>,
    kernel_task_limit: Option<NonZeroUsize>,
    kernel_instance_limit: Option<NonZeroUsize>,
    async_task_executor: Option<Arc<AsyncTaskExecutor>>,
    reaper_executor: Option<Arc<reaper::ReaperExecutor>>,
    scope_limit: Option<NonZeroUsize>,
    preparation_limit: Option<NonZeroUsize>,
}

/// A native component runtime with an independent committed assembly per scope.
pub struct Kernel {
    core: Arc<Runtime>,
}

struct Runtime {
    #[cfg(feature = "scheduling")]
    channels: crate::scheduling::Channels,
    #[cfg(feature = "scheduling")]
    clock: crate::scheduling::Clock,
    #[cfg(feature = "scheduling")]
    waits: std::sync::OnceLock<crate::scheduling::WaitGraph>,
    components: RwLock<Arc<ComponentBatch>>,
    identity: Arc<()>,
    exclusive: ExclusiveResources,
    instance_quota: Option<Arc<Quota>>,
    scope_limit: usize,
    preparation_limit: usize,
    state: Arc<Mutex<State>>,
}

pub(crate) struct State {
    #[cfg(feature = "scheduling")]
    blocking: Option<Arc<crate::scheduling::BlockingPool>>,
    runtime: Weak<Runtime>,
    scopes: BTreeMap<String, Scope>,
    default_scope_limits: ScopeLimits,
    task_quota: Option<Arc<Quota>>,
    async_task_executor: Option<Arc<AsyncTaskExecutor>>,
    reaper_executor: Option<Arc<reaper::ReaperExecutor>>,
    call_quota: Option<Arc<Quota>>,
    preparing: usize,
    pub(crate) events_changed: Arc<Condvar>,
}

impl State {
    #[cfg(feature = "ctx")]
    pub(crate) fn current_owner(&self, owner: &TaskOwner) -> Option<&Arc<Generation>> {
        self.scopes.get(owner.scope.as_ref())?.generation_for(owner)
    }

    #[cfg(feature = "ctx")]
    pub(crate) fn fiber_frame(
        &self,
        owner: &TaskOwner,
        fiber: &crate::Fiber,
    ) -> Option<crate::service::scoped::Frame> {
        self.current_owner(owner)?
            .resources
            .lock()
            .expect("assembly resources")
            .as_ref()?
            .fiber_frame(fiber)
    }

    #[cfg(feature = "ctx")]
    pub(crate) fn current_offer(
        &self,
        owner: &TaskOwner,
        token: &Arc<crate::service::scoped::RegistrationKey>,
    ) -> Option<(crate::service::scoped::Offer, u64)> {
        let generation = self.current_owner(owner)?;
        let resources = generation.resources.lock().expect("assembly resources");
        let offer = resources.as_ref()?.offers.as_ref()?.get(&token.key)?;
        Arc::ptr_eq(&offer.token, token).then(|| (offer.clone(), generation.revision))
    }
    fn scope_or_insert(&mut self, name: &str, limit: usize) -> Result<&mut Scope, PrepareError> {
        let full = self.scopes.len() == limit;
        let scope = match self.scopes.entry(name.to_owned()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) if !full => entry.insert(Scope::new(
                self.default_scope_limits,
                self.task_quota.clone(),
                self.async_task_executor.clone(),
                #[cfg(feature = "scheduling")]
                self.blocking.as_ref().map(Arc::downgrade),
                false,
            )),
            std::collections::btree_map::Entry::Vacant(_) => {
                return Err(PrepareError::ScopeLimit(limit));
            }
        };
        Ok(scope)
    }
}

pub(crate) struct Scope {
    identity: Arc<()>,
    epoch: Arc<()>,
    managed_failure: Option<String>,
    capacity_wait: Option<composition::CapacityWait>,
    last_reclamation_failure: Option<Arc<RetiredAssembly>>,
    phase: ScopePhase,
    limits: ScopeLimits,
    explicitly_opened: bool,
    active: Option<Arc<Generation>>,
    retired: Vec<Retirement>,
    events: VecDeque<CommitEvent>,
    availability: Availability,
    observations_issued: u64,
    observations_applied: u64,
    preparing: usize,
    preparations_issued: u64,
    preparing_components: BTreeMap<&'static str, usize>,
    catalog_watches: BTreeMap<u64, BTreeSet<String>>,
    startup_waiters: Vec<StartupWaiter>,
    task_pool: Arc<TaskPool>,
    call_quota: Option<Arc<Quota>>,
    instance_quota: Arc<Quota>,
    pub(crate) messages: Messages,
    pub(crate) event_waits: EventWaits,
}

impl Scope {
    fn new(
        limits: ScopeLimits,
        kernel_task_quota: Option<Arc<Quota>>,
        async_task_executor: Option<Arc<AsyncTaskExecutor>>,
        #[cfg(feature = "scheduling")] blocking: Option<Weak<crate::scheduling::BlockingPool>>,
        explicitly_opened: bool,
    ) -> Self {
        Self {
            identity: Arc::new(()),
            epoch: Arc::new(()),
            managed_failure: None,
            capacity_wait: None,
            last_reclamation_failure: None,
            phase: ScopePhase::Open,
            limits,
            explicitly_opened,
            active: None,
            retired: Vec::new(),
            events: VecDeque::new(),
            availability: Availability::default(),
            observations_issued: 0,
            observations_applied: 0,
            preparing: 0,
            preparations_issued: 0,
            preparing_components: BTreeMap::new(),
            catalog_watches: BTreeMap::new(),
            startup_waiters: Vec::new(),
            task_pool: Arc::new(TaskPool::new(
                limits.background_tasks.get(),
                kernel_task_quota,
                async_task_executor,
                #[cfg(feature = "scheduling")]
                blocking,
            )),
            call_quota: limits.concurrent_calls.map(Quota::new),
            instance_quota: Quota::new(limits.component_instances.unwrap_or(NonZeroUsize::MAX)),
            messages: Messages::new(MessageLimits {
                per_topic: limits.messages_per_topic.get(),
                per_scope: limits.message_history.get(),
                payload_bytes: limits.message_history_bytes.map(NonZeroUsize::get),
            }),
            event_waits: EventWaits::new(limits.async_event_waits.get()),
        }
    }

    fn check_open(&self, name: &str) -> Result<(), PrepareError> {
        if self.phase != ScopePhase::Open {
            return Err(PrepareError::ScopeClosing(name.to_owned()));
        }
        Ok(())
    }

    fn matches_registry(&self, snapshot: &RegistrySnapshot) -> bool {
        self.matches_revision(snapshot.revision, &snapshot.incarnation)
    }

    fn matches_revision(&self, revision: u64, incarnation: &Weak<()>) -> bool {
        self.phase == ScopePhase::Open
            && self.revision() == revision
            && self.matches_incarnation(incarnation)
    }

    fn matches_observed_scope(&self, incarnation: &Weak<()>) -> bool {
        self.phase != ScopePhase::Purging && self.matches_incarnation(incarnation)
    }

    fn matches_incarnation(&self, incarnation: &Weak<()>) -> bool {
        incarnation.ptr_eq(&Arc::downgrade(&self.identity))
    }

    fn generation_for(&self, owner: &TaskOwner) -> Option<&Arc<Generation>> {
        self.active.as_ref().filter(|generation| {
            generation.parents_current()
                && generation
                    .owners
                    .get(owner.id.component)
                    .is_some_and(|active| std::ptr::eq(active.as_ref(), owner))
        })
    }

    pub(crate) fn revision(&self) -> u64 {
        self.events.back().map_or(0, |event| event.revision)
    }

    fn wake_startups(&mut self, wakes: &mut WakeBatch) {
        for waiter in self.startup_waiters.drain(..) {
            wakes.push(waiter.waker);
        }
    }

    fn unavailable(&self, plan: &Plan) -> Option<&'static str> {
        let available = self.availability.usable();
        if available.is_none() && !self.availability.has_faults() {
            return None;
        }
        plan.startup_order().iter().copied().find(|id| {
            self.availability.revoked(id) || available.is_some_and(|set| !set.contains(id))
        })
    }
}

impl Kernel {
    /// Combined finite-job load. Use execution_load for the breakdown.
    #[cfg(feature = "scheduling")]
    pub fn blocking_load(&self) -> Option<crate::Load> {
        Some(self.execution_load()?.total)
    }

    #[cfg(feature = "scheduling")]
    pub fn execution_load(&self) -> Option<crate::ExecutionLoad> {
        Some(self.execution_resources()?.load)
    }

    /// Atomic breakdown of finite async and blocking queue charges.
    /// Does not change service limits or grant an execution permit.
    #[cfg(feature = "scheduling")]
    pub fn execution_resources(&self) -> Option<crate::ExecutionResources> {
        let pool = self
            .core
            .state
            .lock()
            .expect("kernel state")
            .blocking
            .clone()?;
        Some(pool.snapshot())
    }

    /// Inspect a failed resource cleanup before repairing the resource.
    pub fn exclusive_resource_failure(&self, resource: &str) -> Option<ExclusiveResourceFailure> {
        self.core.exclusive.failure(resource)
    }

    /// Allow the resource to be claimed again after confirming external cleanup.
    /// An old observation cannot clear a different failure or a live reservation.
    pub fn release_failed_resource(&self, failure: ExclusiveResourceFailure) -> bool {
        self.core.exclusive.release_failed(failure)
    }

    /// Open an empty scope with a product-specific resource policy. It occupies
    /// a scope slot until closed and collected, even before the first commit.
    /// Opening an existing name cannot replace its policy.
    pub fn open_scope(&self, name: &str, limits: ScopeLimits) -> Result<(), OpenScopeError> {
        let mut state = self.core.state.lock().expect("kernel state");
        if state.scopes.contains_key(name) {
            return Err(OpenScopeError::NameInUse(name.to_owned()));
        }
        if state.scopes.len() == self.core.scope_limit {
            return Err(OpenScopeError::ScopeLimit(self.core.scope_limit));
        }
        let scope = Scope::new(
            limits,
            state.task_quota.clone(),
            state.async_task_executor.clone(),
            #[cfg(feature = "scheduling")]
            state.blocking.as_ref().map(Arc::downgrade),
            true,
        );
        state.scopes.insert(name.to_owned(), scope);
        Ok(())
    }

    /// Inspect the limits of a scope, including empty and closing scopes.
    pub fn scope_limits(&self, name: &str) -> Option<ScopeLimits> {
        Some(
            self.core
                .state
                .lock()
                .expect("kernel state")
                .scopes
                .get(name)?
                .limits,
        )
    }
}

/// A prepared assembly tied to a single runtime and base revision.
#[must_use = "drop the prepared assembly to discard it, or submit it to the kernel"]
pub struct Prepared {
    owner: Weak<()>,
    base_revision: u64,
    availability: AvailabilityBasis,
    // Abort and join private tasks before releasing their resources.
    tasks: PendingTasks,
    generation: Arc<Generation>,
    // Drop the private resources before returning the capacity reservation.
    permit: PreparationPermit,
    cancellation: Option<PreparationAttempt>,
}

/// A configured target and its expected instance changes relative to a scope revision.
///
/// Clones share the plan, configuration objects, and registration identities.
/// Each preparation checks the same revision and eligibility. Cloning alone
/// starts nothing and reserves nothing.
#[derive(Clone)]
#[must_use = "inspect the changes or use the preview to prepare the selection"]
pub struct AssemblyPreview {
    target: Option<Arc<Target>>,
    scope: String,
    base_revision: u64,
    incarnation: Weak<()>,
    plan: Plan,
    configurations: Arc<Configurations>,
    registrations: Arc<BTreeMap<&'static str, FactoryRegistration>>,
    availability: AvailabilityBasis,
    changes: Arc<[ComponentChange]>,
    capacity: AssemblyCapacity,
    exclusive_conflicts: Vec<ExclusiveResourceConflict>,
}

impl AssemblyPreview {
    pub fn scope(&self) -> &str {
        &self.scope
    }

    pub fn base_revision(&self) -> u64 {
        self.base_revision
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Target instances in startup order, followed by removals in reverse
    /// dependency order.
    pub fn changes(&self) -> &[ComponentChange] {
        &self.changes
    }

    /// Capacity observed while previewing this selection. It reserves nothing,
    /// and concurrent work can change usage without advancing the revision.
    /// Preparation and commit independently enforce the current limits.
    pub fn capacity(&self) -> AssemblyCapacity {
        self.capacity
    }

    /// Occupied exclusive resources requested by instances that need to start.
    /// Each entry reflects the owner's state when read, which can change even
    /// without a new scope revision. Preparation checks ownership again.
    pub fn exclusive_resource_conflicts(&self) -> &[ExclusiveResourceConflict] {
        &self.exclusive_conflicts
    }
}

/// Usage and configured limit observed for one assembly resource.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct CapacityUsage {
    pub in_use: usize,
    /// `None` means this resource has no configured limit.
    pub limit: Option<usize>,
}

impl CapacityUsage {
    /// Unallocated units under the configured limit, if any.
    pub fn remaining(&self) -> Option<usize> {
        self.limit.map(|limit| limit.saturating_sub(self.in_use))
    }

    fn fits(&self, units: usize) -> bool {
        self.remaining().is_none_or(|remaining| units <= remaining)
    }
}

/// The instance demand and capacity observed for one assembly preview.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct AssemblyCapacity {
    /// Instances to start or restart before publication. Removed instances
    /// may still occupy slots during preparation and retirement.
    pub new_instances: usize,
    pub scope_instances: CapacityUsage,
    /// Only tracked when a kernel-wide instance limit is configured.
    pub kernel_instances: Option<CapacityUsage>,
    pub scope_preparations: CapacityUsage,
    pub kernel_preparations: CapacityUsage,
    /// A commit needs one retirement slot if it replaces an active assembly.
    pub scope_retirements: Option<CapacityUsage>,
}

impl AssemblyCapacity {
    /// Capacity blockers at observation time. This can report several limits
    /// even though a preparation or commit returns the first error it meets.
    pub fn blockers(self) -> impl Iterator<Item = CapacityBlocker> {
        [
            (!self.scope_preparations.fits(1)).then_some(CapacityBlocker::ScopePreparations),
            (!self.kernel_preparations.fits(1)).then_some(CapacityBlocker::KernelPreparations),
            (!self.scope_instances.fits(self.new_instances))
                .then_some(CapacityBlocker::ScopeInstances),
            self.kernel_instances
                .filter(|usage| !usage.fits(self.new_instances))
                .map(|_| CapacityBlocker::KernelInstances),
            self.scope_retirements
                .filter(|usage| !usage.fits(1))
                .map(|_| CapacityBlocker::ScopeRetirements),
        ]
        .into_iter()
        .flatten()
    }
}

/// A capacity limit that would prevent preparation or publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CapacityBlocker {
    ScopePreparations,
    KernelPreparations,
    ScopeInstances,
    KernelInstances,
    ScopeRetirements,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComponentChange {
    Start(&'static str),
    Retain(&'static str),
    Restart {
        component: &'static str,
        reason: RestartReason,
    },
    Remove(&'static str),
}

impl ComponentChange {
    fn new_instance(&self) -> Option<&'static str> {
        match self {
            Self::Start(component) | Self::Restart { component, .. } => Some(component),
            Self::Retain(_) | Self::Remove(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestartReason {
    Withdrawn,
    ConfigurationChanged,
    DependenciesChanged,
    DependencyRestarted(&'static str),
}

enum ReconcileAvailability<'a> {
    Report {
        scope: &'a str,
        available: &'a [&'a str],
    },
    Recorded(&'a RegistrySnapshot),
}

struct Preparation {
    base_revision: u64,
    availability: AvailabilityBasis,
    resources: Resources,
    task_pool: Arc<TaskPool>,
    instance_quota: Arc<Quota>,
    permit: PreparationPermit,
    retain: Vec<&'static str>,
}

struct PreparationPermit {
    managed: bool,
    published: bool,
    parent_scope: Option<(String, Weak<TaskPool>)>,
    ancestors: Vec<Weak<()>>,
    state: Weak<Mutex<State>>,
    scope: String,
    serial: u64,
    components: Vec<&'static str>,
}

#[cfg(feature = "ctx")]
pub(crate) struct FiberStartup<'a> {
    pub(crate) cancellation: Option<&'a PreparationAttempt>,
    pub(crate) allow_async: bool,
    permit: &'a PreparationPermit,
    base_revision: u64,
    availability: &'a AvailabilityBasis,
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

enum StartupFailure {
    Component(String),
    Interrupted(Box<PrepareError>),
}

struct StartupOperation<'call, 'record> {
    future: Option<ServiceFuture<'call, StartResult>>,
    disposal_failure: &'record mut Option<String>,
}

struct StartupWait<'a> {
    permit: &'a PreparationPermit,
    base_revision: u64,
    availability: &'a AvailabilityBasis,
}

struct StartupWaiter {
    ancestors: Vec<Weak<()>>,
    serial: u64,
    availability: AvailabilityBasis,
    waker: Waker,
}

#[derive(Clone)]
struct Retirement {
    observer: Option<Arc<reaper::CallObserver>>,
    cleanup: Arc<reaper::CleanupSlot>,
    generation: Arc<Generation>,
    owners: BTreeSet<InstanceId>,
}

pub(crate) struct Generation {
    listener_index: std::sync::OnceLock<BTreeMap<crate::TopicId, Listeners>>,
    #[cfg(feature = "ctx")]
    pub(crate) has_provisions: bool,
    // Only concurrent jobs with the same owner and revision share a pin.
    // A weak cache must not extend the lifetime of the last job.
    #[cfg(feature = "scheduling")]
    job_pins: Mutex<BTreeMap<&'static str, Weak<Resources>>>,
    managed: Option<Managed>,
    child_leases: Arc<()>,
    state: Weak<Mutex<State>>,
    scope: String,
    revision: u64,
    plan: Plan,
    pub(crate) bindings: Bindings,
    pub(crate) imports: crate::service::ImportIndex,
    resources: Mutex<Option<Resources>>,
    owners: Owners,
    task_pool: Arc<TaskPool>,
    gate: Gate,
}

impl Generation {
    #[cfg(feature = "ctx")]
    pub(crate) fn registration_owner(&self, id: &str) -> Option<&Arc<TaskOwner>> {
        self.owners.get(id)
    }
    #[cfg(feature = "ctx")]
    pub(crate) fn local_registry(
        &self,
        owner: &crate::Context,
        labels: &crate::service::scoped::Labels,
    ) -> Vec<crate::Fiber> {
        self.resources
            .lock()
            .expect("assembly resources")
            .as_ref()
            .map_or_else(Vec::new, |resources| {
                resources.fibers.registered(owner, labels)
            })
    }
    #[cfg(feature = "scheduling")]
    pub(crate) fn task_origin(&self, id: &'static str) -> (&Arc<TaskOwner>, &Arc<TaskPool>) {
        (&self.owners[id], &self.task_pool)
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn listener_pool(
        &self,
        component: &'static str,
    ) -> Option<&crate::scheduling::ServicePool> {
        self.owners[component].services.as_deref()
    }

    pub(crate) fn check_effect_registration(
        &self,
        component: &'static str,
    ) -> Result<(), CallError> {
        if !self.parents_current() {
            return Err(CallError::Retired);
        }
        self.gate
            .state
            .lock()
            .expect("call gate")
            .check_open(component)
    }

    // A call or inherited view pins these resources until after the callback.
    // Only mutate the stack here. Never run component code under these locks.
    #[cfg(feature = "ctx")]
    pub(crate) fn fiber_frame(
        &self,
        fiber: &crate::Fiber,
    ) -> Option<crate::service::scoped::Frame> {
        self.resources
            .lock()
            .expect("assembly resources")
            .as_ref()?
            .fiber_frame(fiber)
    }
    #[cfg(feature = "ctx")]
    pub(crate) fn edit_owner_stack(
        &self,
        component: &'static str,
        branch: Option<&crate::Fiber>,
        edit: impl FnOnce(&mut Vec<crate::service::Cleanup>),
    ) {
        self.resources
            .lock()
            .expect("assembly resources")
            .as_ref()
            .expect("admitted service view")
            .edit_owner_stack(component, branch, edit);
    }
    pub(crate) fn edit_effects(
        &self,
        component: &'static str,
        edit: impl FnOnce(&mut Vec<crate::service::Cleanup>),
    ) {
        self.resources
            .lock()
            .expect("assembly resources")
            .as_ref()
            .expect("admitted service view")
            .edit_effects(component, edit);
    }

    pub(crate) fn pin_imports(&self, keys: BTreeSet<ServiceKey>) -> Resources {
        self.resources
            .lock()
            .expect("assembly resources")
            .as_ref()
            .expect("leased ancestor")
            .pin_imports(&self.plan, keys)
    }

    fn depth(&self) -> usize {
        let mut depth = 0;
        let mut cursor = self.bindings.parent.as_deref();
        while let Some(view) = cursor {
            depth += 1;
            cursor = view.generation.bindings.parent.as_deref();
        }
        depth
    }

    fn parents_current(&self) -> bool {
        self.bindings
            .parent
            .as_ref()
            .is_none_or(|view| view.current())
    }

    pub(crate) fn collect_settings(
        &self,
        kind: std::any::TypeId,
        result: &mut Vec<Arc<crate::context::Contribution>>,
    ) {
        if let Some(parent) = &self.bindings.parent
            && !parent.isolated_settings.contains(&kind)
        {
            parent.generation.collect_settings(kind, result);
        }
        let activity = self.gate.state.lock().expect("call gate");
        self.resources
            .lock()
            .expect("assembly resources")
            .as_ref()
            .expect("admitted generation")
            .collect_settings(kind, |id| !activity.withdrawn.contains(id), result);
    }

    pub(crate) fn listeners(&self, topic: crate::TopicId) -> Snapshot<'_> {
        self.listener_index
            .get_or_init(|| {
                self.resources
                    .lock()
                    .expect("assembly resources")
                    .as_ref()
                    .expect("admitted generation")
                    .listener_index()
            })
            .get(&topic)
            .map_or_else(|| Snapshot::Shared([].iter()), Listeners::snapshot)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn scope(&self) -> &str {
        &self.scope
    }

    pub(crate) fn events_for(&self, component: &'static str) -> ComponentEvents {
        ComponentEvents {
            owner: self.owners[component].clone(),
        }
    }
}

// The producers release their call or task locks before checking for waiters.
// The pool identity prevents delayed notifications reaching a reopened scope.
pub(crate) fn wake_retirement_waiters(
    state: &Weak<Mutex<State>>,
    name: &str,
    pool: &Arc<TaskPool>,
) {
    let Some(state) = state.upgrade() else {
        return;
    };
    let mut wakes = WakeBatch::default();
    let mut state = state.lock().expect("kernel state");
    if let Some(scope) = state.scopes.get_mut(name)
        && Arc::ptr_eq(&scope.task_pool, pool)
    {
        scope.event_waits.wake_retirement(&mut wakes);
        let sweep = state.auto_sweep(name);
        drop(state);
        drop(wakes);
        if let Some(sweep) = sweep {
            sweep.start();
        }
    }
}

pub(crate) fn run_component<T>(
    run: impl FnOnce() -> Result<T, crate::ComponentError>,
) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(|| {
        run().map_err(|error| error.to_string())
    })) {
        Ok(result) => result,
        Err(payload) => {
            let panic_message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("non-string panic");
            Err(format!("component panicked: {panic_message}"))
        }
    }
}

#[derive(Default)]
struct Gate {
    state: Mutex<Activity>,
    idle: Condvar,
    withdrawals: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Activity {
    count: crate::rules::CallGate,
    withdrawn: BTreeSet<&'static str>,
}

pub(crate) struct Admission {
    generation: Option<Arc<Generation>>,
    scope_permit: Option<Permit>,
    kernel_permit: Option<Permit>,
}

/// Failure to start or reserve an asynchronous wait for retired work.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RetirementWaitError {
    StaleScope,
    AsyncWaitLimit(usize),
}

impl fmt::Display for RetirementWaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleScope => f.write_str("the inspected scope no longer exists"),
            Self::AsyncWaitLimit(limit) => {
                write!(f, "the scope reached its async wait limit of {limit}")
            }
        }
    }
}

impl Error for RetirementWaitError {}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct ScopeStatus {
    pub revision: u64,
    pub components: Vec<&'static str>,
}

/// Resource use observed in one scope, including work draining after a switch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ScopeUsage {
    /// Bounded pending jobs, distinct from running/activation task reservations.
    #[cfg(feature = "scheduling")]
    pub queued_tasks: usize,
    pub phase: ScopePhase,
    pub revision: u64,
    /// Preparations holding a slot, including private cleanup.
    pub preparations: usize,
    /// Retirements holding a slot, including cleanups already running.
    pub retirements: usize,
    /// Admitted service operations across active and retiring revisions.
    pub in_flight_calls: usize,
    /// Reserved and running tasks, including private and retiring tasks.
    pub managed_tasks: usize,
    /// Reserved and live instances, counting each retained instance once.
    pub component_instances: usize,
    /// Lifecycle records retained by the bus.
    pub lifecycle_events: usize,
    /// Topic records retained by the bus. A purging scope has detached them.
    pub topic_messages: usize,
    /// Bytes charged to retained messages, if the scope enables byte accounting.
    pub accounted_payload_bytes: Option<usize>,
    /// Registered asynchronous topic and lifecycle waits.
    pub async_event_waits: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ScopeClosure {
    Draining {
        preparations: usize,
        retirements: usize,
    },
    Closed,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ClosedScope {
    pub scope: String,
    pub message_drop_failures: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CleanupFailure {
    pub component: &'static str,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetiredAssembly {
    pub scope: String,
    pub revision: u64,
    pub failures: Vec<CleanupFailure>,
    pub task_failures: Vec<TaskFailure>,
    pub omitted_task_failures: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ReapReport {
    pub cleaned: Vec<RetiredAssembly>,
    pub pending: usize,
    pub pending_retirements: Vec<PendingRetirement>,
    pub closed_scopes: Vec<ClosedScope>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskInfo {
    pub id: u64,
    pub component: &'static str,
    pub name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskFailure {
    pub task: TaskInfo,
    pub reason: String,
}

#[derive(Debug, Eq, PartialEq)]
pub struct PendingRetirement {
    pub scope: String,
    pub revision: u64,
    pub active_calls: usize,
    pub tasks: Vec<TaskInfo>,
    pub retained_components: Vec<&'static str>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum OpenScopeError {
    NameInUse(String),
    ScopeLimit(usize),
}

impl fmt::Display for OpenScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NameInUse(name) => write!(f, "scope {name} already exists"),
            Self::ScopeLimit(limit) => write!(f, "the kernel reached its scope limit of {limit}"),
        }
    }
}

impl Error for OpenScopeError {}

#[derive(Debug, Eq, PartialEq)]
pub enum PrepareError {
    Plan(AssemblyError),
    InvalidTarget(String),
    RetentionRequired(&'static str),
    ParentChanged,
    TargetChanged,
    Cancelled,
    CancellationAlreadyUsed,
    AsyncStartupRequired(&'static str),
    StaleRegistry,
    Stale {
        expected: u64,
        current: u64,
    },
    RegistrationChanged(&'static str),
    ConfigurationRequired(&'static str),
    UnexpectedConfiguration(&'static str),
    ConfigurationMismatch {
        component: &'static str,
        expected: &'static str,
        actual: &'static str,
    },
    ExclusiveResourceBusy {
        resource: &'static str,
        component: &'static str,
        holder_scope: String,
        holder_component: &'static str,
        cleanup_failed: bool,
    },
    Unavailable(&'static str),
    AvailabilityChanged(&'static str),
    ScopeClosing(String),
    ScopeLimit(usize),
    PreparationLimit(usize),
    ScopePreparationLimit {
        scope: String,
        limit: usize,
    },
    ScopeInstanceLimit {
        scope: String,
        limit: usize,
        requested: usize,
    },
    KernelInstanceLimit {
        limit: usize,
        requested: usize,
    },
    Component {
        id: &'static str,
        reason: String,
        cleanup: Vec<CleanupFailure>,
    },
    /// Preparation lost its basis while running and at least one cleanup failed.
    Interrupted {
        cause: Box<PrepareError>,
        cleanup: Vec<CleanupFailure>,
    },
    RevisionExhausted,
    PreparationExhausted,
}

impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan(error) => error.fmt(f),
            Self::InvalidTarget(reason) => write!(f, "invalid target: {reason}"),
            Self::RetentionRequired(id) => write!(
                f,
                "automatic assembly cannot replace or remove protected component {id}"
            ),
            Self::TargetChanged => f.write_str("a selected registration changed during assembly"),
            Self::ParentChanged => f.write_str("an ancestor scope changed during assembly"),
            Self::Cancelled => f.write_str("the assembly preparation was cancelled"),
            Self::CancellationAlreadyUsed => {
                f.write_str("the cancellation control already belongs to a preparation")
            }
            Self::AsyncStartupRequired(id) => {
                write!(
                    f,
                    "component {id} requires asynchronous assembly preparation"
                )
            }
            Self::StaleRegistry => StaleRegistry.fmt(f),
            Self::Stale { expected, current } => {
                write!(
                    f,
                    "assembly preparation used revision {expected}; current revision is {current}"
                )
            }
            Self::RegistrationChanged(id) => {
                write!(f, "component {id} changed registration during planning")
            }
            Self::ConfigurationRequired(component) => {
                write!(f, "component {component} requires configuration")
            }
            Self::UnexpectedConfiguration(component) => {
                write!(f, "component {component} does not accept configuration")
            }
            Self::ConfigurationMismatch {
                component,
                expected,
                actual,
            } => write!(
                f,
                "component {component} requires configuration of type {expected}, received {actual}"
            ),
            Self::ExclusiveResourceBusy {
                resource,
                component,
                holder_scope,
                holder_component,
                cleanup_failed,
            } => {
                write!(
                    f,
                    "{component} cannot reserve {resource}; held by {holder_component} in {holder_scope}"
                )?;
                if *cleanup_failed {
                    f.write_str(" after a failed cleanup")?;
                }
                Ok(())
            }
            Self::Unavailable(id) => write!(f, "component {id} is currently unavailable"),
            Self::AvailabilityChanged(id) => {
                write!(
                    f,
                    "component {id} changed availability during assembly preparation"
                )
            }
            Self::ScopeClosing(scope) => write!(f, "scope {scope} is closing"),
            Self::ScopeLimit(limit) => write!(f, "kernel scope limit of {limit} reached"),
            Self::PreparationLimit(limit) => {
                write!(f, "kernel preparation limit of {limit} reached")
            }
            Self::ScopePreparationLimit { scope, limit } => {
                write!(f, "scope {scope} reached its preparation limit of {limit}")
            }
            Self::ScopeInstanceLimit {
                scope,
                limit,
                requested,
            } => {
                write!(
                    f,
                    "scope {scope} cannot reserve {requested} component instances within its limit of {limit}"
                )
            }
            Self::KernelInstanceLimit { limit, requested } => {
                write!(
                    f,
                    "kernel cannot reserve {requested} component instances within its limit of {limit}"
                )
            }
            Self::Component {
                id,
                reason,
                cleanup,
            } => {
                write!(
                    f,
                    "component {id} failed to start: {reason} ({} cleanup failures)",
                    cleanup.len()
                )
            }
            Self::Interrupted { cause, cleanup } => {
                write!(f, "{cause} ({} cleanup failures)", cleanup.len())
            }
            Self::RevisionExhausted => f.write_str("the scope has no remaining revision numbers"),
            Self::PreparationExhausted => {
                f.write_str("the scope has no remaining preparation numbers")
            }
        }
    }
}

impl Error for PrepareError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Plan(error) => Some(error),
            Self::Interrupted { cause, .. } => Some(cause.as_ref()),
            _ => None,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum CommitError {
    ForeignKernel,
    ParentChanged,
    TargetChanged { cleanup: Vec<CleanupFailure> },
    Cancelled { cleanup: Vec<CleanupFailure> },
    ScopeClosing(String),
    Stale { expected: u64, current: u64 },
    Unavailable(&'static str),
    AvailabilityChanged(&'static str),
    RetirementBacklog { pending: usize, limit: usize },
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForeignKernel => f.write_str("the assembly was prepared by a different kernel"),
            Self::TargetChanged { cleanup } => write!(
                f,
                "a selected registration changed during assembly ({} cleanup failures)",
                cleanup.len()
            ),
            Self::ParentChanged => f.write_str("an ancestor scope changed during assembly"),
            Self::Cancelled { cleanup } => write!(
                f,
                "the assembly was cancelled before publication ({} cleanup failures)",
                cleanup.len()
            ),
            Self::ScopeClosing(scope) => write!(f, "scope {scope} is closing"),
            Self::Stale { expected, current } => write!(
                f,
                "expected revision {expected}, but the active revision is {current}"
            ),
            Self::Unavailable(id) => write!(f, "component {id} is currently unavailable"),
            Self::AvailabilityChanged(id) => {
                write!(
                    f,
                    "component {id} changed availability during assembly preparation"
                )
            }
            Self::RetirementBacklog { pending, limit } => write!(
                f,
                "scope has {pending} retired assemblies waiting for cleanup (limit {limit})"
            ),
        }
    }
}

impl Error for CommitError {}

#[derive(Debug, Eq, PartialEq)]
pub struct ReconcileReport {
    pub revision: u64,
    pub suspended: Vec<Suspension>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ReconcileError {
    Prepare(PrepareError),
    Commit(CommitError),
    Descendant {
        scope: String,
        cause: Box<ReconcileError>,
    },
    Reclamation {
        published: bool,
        issues: Vec<RetiredAssembly>,
        cause: Option<Box<ReconcileError>>,
    },
}

impl fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prepare(error) => error.fmt(f),
            Self::Commit(error) => error.fmt(f),
            Self::Descendant { scope, cause } => {
                write!(f, "failed to refresh child scope {scope}: {cause}")
            }
            Self::Reclamation {
                published, issues, ..
            } => write!(
                f,
                "{} retirements reported errors (target published: {published})",
                issues.len()
            ),
        }
    }
}

impl Error for ReconcileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Prepare(error) => Some(error),
            Self::Commit(error) => Some(error),
            Self::Descendant { cause, .. } => Some(cause),
            Self::Reclamation { cause, .. } => cause.as_deref().map(|cause| cause as _),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Manifest;

    #[cfg(feature = "ctx")]
    #[test]
    fn guarded_preparation_rolls_back_if_startup_suspends_a_required_export() {
        struct Data;
        impl Service for Data {
            const ID: crate::ServiceId = crate::ServiceId {
                name: "retirement.test",
                major: 1,
            };
            type Api = ();
        }

        let mut builder = KernelBuilder::new();
        builder
            .register_configured(
                Manifest::new("data").provides::<Data>(0),
                |ctx, ready: &bool| {
                    let ready = *ready;
                    ctx.register_provision::<Data>(
                        None,
                        Some(Box::new(())),
                        Some(Box::new(move || ready)),
                    )?;
                    Ok(())
                },
            )
            .unwrap();
        builder
            .register(Manifest::new("export").requires::<Data>(0), |_| Ok(()))
            .unwrap();
        let kernel = builder.build();
        let target = |ready| {
            [
                ComponentSelection::configured("data", ready),
                ComponentSelection::new("export"),
            ]
        };
        let live = kernel.prepare_configured("app", &target(true)).unwrap();
        kernel.commit(live).unwrap();
        let registry = kernel.registry("app").unwrap();

        // The public edit rejects this restart at preflight. Exercise its
        // defensive final-plan check directly with a real non-ready offer.
        let (plan, work) = kernel
            .reserve_selection("app", &target(false), Some(&registry))
            .unwrap();
        assert!(plan.plan.dependencies("export").is_some());
        let prepared = kernel.prepare_plan("app", plan, work, None).unwrap();
        assert!(prepared.generation.plan.dependencies("export").is_none());
        drop(prepared);

        let (plan, mut work) = kernel
            .reserve_selection("app", &target(false), Some(&registry))
            .unwrap();
        work.retain.push("export");
        assert!(matches!(
            kernel.prepare_plan("app", plan, work, None),
            Err(PrepareError::RetentionRequired("export"))
        ));
        let current = kernel.registry("app").unwrap();
        assert_eq!(current.revision(), registry.revision());
        assert_eq!(current.components, registry.components);
        assert!(kernel.service::<Data>("app").is_some());
    }

    #[test]
    fn a_plan_from_before_reregistration_cannot_reserve_the_new_registration() {
        let mut builder = KernelBuilder::new();
        builder
            .register(Manifest::new("component"), |_| Ok(()))
            .unwrap();
        let kernel = builder.build();
        let old = Kernel::resolve_selection(
            &kernel.registered_components(),
            &[ComponentSelection::new("component")],
        )
        .unwrap();

        kernel.unregister_components(&["component"]).unwrap();
        let mut added = ComponentBatch::new();
        added
            .register(Manifest::new("component"), |_| Ok(()))
            .unwrap();
        kernel.register_components(added).unwrap();

        let mut state = kernel.core.state.lock().unwrap();
        assert!(matches!(
            kernel.reserve_preparation(&mut state, "scope", &old, None),
            Err(PrepareError::RegistrationChanged("component"))
        ));
        assert!(!state.scopes.contains_key("scope"));
    }
}
