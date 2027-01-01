use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::future::poll_fn;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use crate::availability::{Availability, AvailabilityBasis};
mod composition;
mod reaper;
use crate::component_batch::{Factory, FactoryRegistration, FactoryStart};
use crate::configuration::{Configuration, Configurations};
use crate::exclusive::{ExclusiveLease, ExclusiveResources};
use crate::inline_event::{EmitError, Listeners, Snapshot};
use crate::message::{
    EventInterest, EventWaits, MessageLimits, Messages, WaitRegistration, WakeBatch,
};
use crate::preparation_cancellation::PreparationAttempt;
use crate::quota::{InstancePermits, Permit, Quota, ScopeLimits};
use crate::resource::{Owners, Resources};
use crate::service::{Binding, Bindings, Started};
use crate::task::{
    AsyncTask, AsyncTaskExecutor, InstanceId, PendingTasks, TaskOwner, TaskPool, TaskTicket,
};
use crate::{
    AssemblyError, AvailabilityError, AvailabilityObservation, CallError, Catalog, CommitEvent,
    ComponentBatch, ComponentEvents, ComponentInstance, ComponentSelection, ComponentState,
    EventBatch, EventCursor, EventError, EventWaitError, ExclusiveResourceConflict,
    ExclusiveResourceFailure, Manifest, MessageError, Plan, PreparationCancellation,
    RegisteredService, RegistrySnapshot, ScopeChange, ScopePhase, Service, ServiceFuture,
    ServiceHandle, ServiceKey, StaleRegistry, StartContext, StartResult, Suspension, TaskContext,
    UnregisterError,
};
use composition::Managed;
pub(crate) use composition::ParentView;
pub(crate) use composition::Recovery;
pub use composition::{Target, TargetReport};

struct ResolvedSelection {
    managed: Option<Managed>,
    plan: Plan,
    configurations: Arc<Configurations>,
    catalog: Arc<Catalog>,
    factories: BTreeMap<&'static str, Factory>,
}

impl ResolvedSelection {
    fn filter_available(self, availability: &Availability) -> (Self, Vec<Suspension>) {
        let Some(usable) = availability.usable() else {
            return (self, Vec::new());
        };
        let (plan, suspended) = self.plan.resolve_available(usable);
        (
            Self {
                managed: self.managed,
                plan,
                configurations: self.configurations,
                catalog: self.catalog,
                factories: self.factories,
            },
            suspended,
        )
    }
}

enum ReconcileAvailability<'a> {
    Report {
        scope: &'a str,
        available: &'a [&'a str],
    },
    Recorded(&'a RegistrySnapshot),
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
    scope_limit: Option<NonZeroUsize>,
    preparation_limit: Option<NonZeroUsize>,
}

impl KernelBuilder {
    /// Read registered declarations without starting a plugin. Used by
    /// optional host adapters to prepare typed proxy factories.
    #[cfg(feature = "contract-metadata")]
    pub fn manifests(&self) -> impl ExactSizeIterator<Item = &Manifest> {
        self.components.catalog.manifests()
    }
    /// Explicitly authorize a plugin to look up a service without requiring
    /// the plugin to declare an activation dependency in its own manifest.
    #[cfg(feature = "ctx")]
    pub fn allow_lookup<S: Service>(&mut self, consumer: &str) -> Result<&mut Self, AssemblyError> {
        Arc::make_mut(&mut self.components.catalog).grant_lookup::<S>(consumer)?;
        Ok(self)
    }
    /// Enable the same mandatory admission path for subsequently added
    /// batches, including legacy factories in a mixed SDK host.
    #[cfg(feature = "scheduling")]
    pub fn require_service_channels(&mut self) -> &mut Self {
        self.channels.require_channel = true;
        self
    }

    /// SDK registration uses the same factory table at startup and on a live
    /// host. Do not expose any mutable catalog of a running kernel.
    #[cfg(feature = "scheduling")]
    #[doc(hidden)]
    pub fn service_components(&mut self) -> &mut ComponentBatch {
        self.require_service_channels();
        &mut self.components
    }

    /// Install a batch of SDK factories before building the kernel.
    #[cfg(feature = "scheduling")]
    #[doc(hidden)]
    pub fn register_service_components(
        &mut self,
        batch: ComponentBatch,
    ) -> Result<(), AssemblyError> {
        self.components = self.components.merged(&batch)?;
        self.require_service_channels();
        Ok(())
    }

    /// Require a channel for every service and inline listener, including
    /// future registrations. Typed providers with any async service or
    /// listener share one adaptive budget. Unknown and sync-only providers
    /// keep one slot unless explicitly configured. Async senders
    /// wait even with no message buffer.
    /// This does not override a declared schedule or a host's tighter budget.
    #[cfg(feature = "scheduling")]
    pub fn with_service_channels() -> Self {
        let mut builder = Self::new();
        builder.channels.require_channel = true;
        builder
    }

    /// Choose how asynchronous calls react to a full service channel.
    /// Managed SDK hosts wait by default. Disable only when the caller
    /// explicitly needs an immediate Busy/QueueFull result. Synchronous
    /// calls never block an executor thread waiting for a permit.
    #[cfg(feature = "scheduling")]
    pub fn service_backpressure(&mut self, enabled: bool) -> &mut Self {
        self.channels.backpressure = Some(enabled);
        self
    }

    /// Supply an adapter's existing declaration for a registered component
    /// that has no native schedule. A host budget alone cannot imply reentrancy.
    /// This changes only this registration, never a later reuse of the same id.
    #[cfg(feature = "scheduling")]
    pub fn declare_service_schedule(
        &mut self,
        provider: &str,
        schedule: crate::ServiceSchedule,
    ) -> Result<&mut Self, crate::ScheduleError> {
        Arc::make_mut(&mut self.components.catalog).declare_schedule(provider, schedule)?;
        Ok(self)
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        manifest: Manifest,
        start: impl for<'a> Fn(&mut StartContext<'a>) -> StartResult + Send + Sync + 'static,
    ) -> Result<(), AssemblyError> {
        self.components.register(manifest, start)
    }

    /// Register a native component whose factory requires typed configuration.
    pub fn register_configured<C: Send + Sync + 'static>(
        &mut self,
        manifest: Manifest,
        start: impl for<'a> Fn(&mut StartContext<'a>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<(), AssemblyError> {
        self.components.register_configured(manifest, start)
    }

    pub fn register_async(
        &mut self,
        manifest: Manifest,
        start: impl for<'call, 'context> Fn(
            &'call mut StartContext<'context>,
        ) -> ServiceFuture<'call, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), AssemblyError> {
        self.components.register_async(manifest, start)
    }

    pub fn register_configured_async<C: Send + Sync + 'static>(
        &mut self,
        manifest: Manifest,
        start: impl for<'call, 'context> Fn(
            &'call mut StartContext<'context>,
            &'call C,
        ) -> ServiceFuture<'call, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), AssemblyError> {
        self.components.register_configured_async(manifest, start)
    }

    /// Number of recent commit events retained for each scope. Defaults to 32.
    pub fn event_capacity(&mut self, capacity: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.lifecycle_history = capacity;
        self
    }

    /// Number of messages retained per topic and scope. Defaults to 32.
    pub fn message_capacity(&mut self, capacity: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.messages_per_topic = capacity;
        self
    }

    /// Total messages retained across topics in one scope. Defaults to 256.
    pub fn scope_message_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.message_history = limit;
        self
    }

    /// Limit the accounted payload size retained across topics in one scope.
    /// Subscriber-held payloads and journal metadata are outside this budget.
    pub fn scope_message_bytes(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.message_history_bytes = Some(limit);
        self
    }

    /// Maximum registered asynchronous event waits per scope. Defaults to 64.
    pub fn async_event_wait_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.async_event_waits = limit;
        self
    }

    /// Limit concurrent top-level service calls across every scope.
    pub fn kernel_call_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.kernel_call_limit = Some(limit);
        self
    }

    /// Limit concurrent top-level service calls in each scope, across revisions.
    pub fn scope_call_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.concurrent_calls = Some(limit);
        self
    }

    /// Maximum number of reserved and running tasks per scope. Defaults to 64.
    pub fn task_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.background_tasks = limit;
        self
    }

    /// Limit reserved and running background tasks across all scopes.
    pub fn kernel_task_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.kernel_task_limit = Some(limit);
        self
    }

    /// Limit reserved and live component instances in implicitly opened scopes.
    pub fn scope_instance_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.component_instances = Some(limit);
        self
    }

    /// Limit reserved and live component instances across all product scopes.
    pub fn kernel_instance_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.kernel_instance_limit = Some(limit);
        self
    }

    /// Maximum number of assemblies waiting for cleanup per scope. Defaults to 8.
    pub fn retirement_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.retired_assemblies = limit;
        self
    }

    /// Maximum number of open or draining scopes. Defaults to 256.
    pub fn scope_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.scope_limit = Some(limit);
        self
    }

    /// Maximum number of private preparations across the kernel. Defaults to 32.
    pub fn preparation_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.preparation_limit = Some(limit);
        self
    }

    /// Maximum number of private preparations in one scope. Defaults to 4.
    pub fn scope_preparation_limit(&mut self, limit: NonZeroUsize) -> &mut Self {
        self.default_scope_limits.preparations = limit;
        self
    }

    /// Dispatch managed asynchronous work to the host's executor. Dispatch
    /// runs outside runtime locks and may immediately poll the task. Dispatch
    /// should return promptly and leave pending work to the executor. An
    /// executor that cannot keep the task must drop it to release its slot.
    pub fn async_task_executor(
        &mut self,
        dispatch: impl Fn(ServiceFuture<'static, ()>) + Send + Sync + 'static,
    ) -> &mut Self {
        self.async_task_executor = Some(Arc::new(dispatch));
        self
    }

    /// Use the host's timer for finite context sleeps. Deadlines and
    /// cancellation remain kernel decisions. The default is the shared clock.
    ///
    /// The factory must return promptly. The future must wake its latest
    /// task at the supplied monotonic instant and cancel on drop. It may be
    /// polled on another thread. Keep its driver alive through shutdown.
    #[cfg(all(feature = "scheduling", feature = "ctx"))]
    pub fn wait_timer<F: Future<Output = ()> + Send + 'static>(
        &mut self,
        make: impl Fn(Instant) -> F + Send + Sync + 'static,
    ) -> &mut Self {
        self.wait_timer = Some(Box::new(move |at| Box::pin(make(at))));
        self
    }

    /// Apply a bounded request channel to every provider without a more specific host rule.
    /// The provider need not submit jobs, manage a queue or change its registration.
    #[cfg(feature = "scheduling")]
    pub fn default_service_channel(&mut self, limits: crate::ChannelLimits) -> &mut Self {
        self.channels.default = Some(limits);
        self
    }

    /// Select a product budget by provider id, shared by all exports of each activation.
    #[cfg(feature = "scheduling")]
    pub fn service_channel(
        &mut self,
        provider: &'static str,
        limits: crate::ChannelLimits,
    ) -> &mut Self {
        self.channels.providers.insert(provider, limits);
        self
    }

    /// Bind the existing handlers of a fixed, stateless or singleton provider
    /// to local execution lanes. Reuse the same lanes across providers that
    /// compete for the same downstream capacity. No thread is created here.
    #[cfg(feature = "joint-scheduling")]
    pub fn service_lanes(
        &mut self,
        provider: &'static str,
        lanes: &crate::ExecutionLanes,
        assignment: &[usize],
    ) -> Result<&mut Self, crate::ScheduleError> {
        self.channels.place(provider, lanes, assignment)?;
        Ok(self)
    }

    /// Enable a kernel-wide, lazy pool for finite ctx.spawn_blocking jobs.
    #[cfg(feature = "scheduling")]
    pub fn blocking_pool(&mut self, limits: crate::BlockingLimits) -> &mut Self {
        self.blocking = Some(limits);
        self
    }

    pub fn build(self) -> Kernel {
        #[cfg(all(feature = "scheduling", feature = "ctx"))]
        let clock = crate::scheduling::Clock::with_wait_timer(self.wait_timer);
        #[cfg(all(feature = "scheduling", not(feature = "ctx")))]
        let clock = crate::scheduling::Clock::default();
        let task_quota = self.kernel_task_limit.map(Quota::new);
        Kernel {
            core: Arc::new_cyclic(|core| Runtime {
                #[cfg(feature = "scheduling")]
                channels: self.channels,
                #[cfg(feature = "scheduling")]
                clock: clock.clone(),
                #[cfg(feature = "scheduling")]
                waits: std::sync::OnceLock::new(),
                components: RwLock::new(Arc::new(self.components)),
                identity: Arc::new(()),
                exclusive: ExclusiveResources::default(),
                instance_quota: self.kernel_instance_limit.map(Quota::new),
                scope_limit: self.scope_limit.map_or(256, NonZeroUsize::get),
                preparation_limit: self.preparation_limit.map_or(32, NonZeroUsize::get),
                state: Arc::new(Mutex::new(State {
                    runtime: core.clone(),
                    #[cfg(feature = "scheduling")]
                    blocking: self.blocking.map(|policy| {
                        crate::scheduling::BlockingPool::new(policy, clock, task_quota.clone())
                    }),
                    default_scope_limits: self.default_scope_limits,
                    task_quota,
                    async_task_executor: self.async_task_executor,
                    call_quota: self.kernel_call_limit.map(Quota::new),
                    scopes: BTreeMap::new(),
                    preparing: 0,
                    events_changed: Arc::new(Condvar::new()),
                })),
            }),
        }
    }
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

    #[cfg(feature = "scheduling")]
    pub(crate) fn exhausted(&self, scope: &str, error: &CallError) -> Option<Arc<Quota>> {
        match error {
            CallError::ScopeCallLimit(_) => self.scopes.get(scope)?.call_quota.clone(),
            CallError::KernelCallLimit(_) => self.call_quota.clone(),
            _ => None,
        }
    }

    // The checked binding and admission refer to exactly the same view.
    // Keep this strong reference through the call, avoiding a second
    // registry lookup and a second Weak::upgrade on every invocation.
    pub(crate) fn admit(
        &self,
        scope: &str,
        service: ServiceKey,
        expected: &Weak<Binding>,
        grant: Option<&Weak<()>>,
    ) -> Result<(Admission, Arc<Binding>), CallError> {
        let scope = self.scopes.get(scope).ok_or(CallError::Retired)?;
        let (generation, binding) = Self::authorized(scope, service, expected, grant)?;
        let admission = generation.admit(
            binding.component(),
            scope.call_quota.as_ref(),
            self.call_quota.as_ref(),
        )?;
        Ok((admission, binding))
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn recheck(
        &self,
        scope: &str,
        service: ServiceKey,
        expected: &Weak<Binding>,
        grant: Option<&Weak<()>>,
    ) -> Result<(), CallError> {
        let scope = self.scopes.get(scope).ok_or(CallError::Retired)?;
        let (generation, binding) = Self::authorized(scope, service, expected, grant)?;
        generation.check_effect_registration(binding.component())
    }

    fn authorized<'a>(
        scope: &'a Scope,
        service: ServiceKey,
        expected: &Weak<Binding>,
        grant: Option<&Weak<()>>,
    ) -> Result<(&'a Arc<Generation>, Arc<Binding>), CallError> {
        let generation = scope.active.as_ref().ok_or(CallError::Retired)?;
        let current = generation.plan.inherited(service);
        let binding = generation
            .bindings
            .services
            .get(&service)
            .filter(|binding| {
                crate::rules::handle_authorized(
                    binding.ptr_eq(expected),
                    grant.is_some(),
                    current.is_some(),
                    grant.zip(current).is_some_and(|(issued, now)| {
                        std::ptr::eq(issued.as_ptr(), Arc::as_ptr(&now.grant))
                    }),
                )
            })
            .and_then(Weak::upgrade)
            .ok_or(CallError::Retired)?;
        Ok((generation, binding))
    }

    pub(crate) fn admit_task(&self, owner: &TaskOwner) -> Result<Admission, CallError> {
        let scope = self
            .scopes
            .get(owner.scope.as_ref())
            .ok_or(CallError::Retired)?;
        let generation = scope.generation_for(owner).ok_or(CallError::Retired)?;
        generation.admit(
            owner.id.component,
            scope.call_quota.as_ref(),
            self.call_quota.as_ref(),
        )
    }

    pub(crate) fn event_scope(&self, events: &ComponentEvents) -> Result<&Scope, MessageError> {
        let scope = self
            .scopes
            .get(events.owner.scope.as_ref())
            .ok_or(MessageError::Inactive(events.owner.id.component))?;
        scope.check_event_access(&events.owner)?;
        Ok(scope)
    }

    pub(crate) fn begin_emit(&self, events: &ComponentEvents) -> Result<Admission, EmitError> {
        // One view lookup and one admission under State. A second access
        // check would take the same gate lock twice for every notification.
        let id = events.owner.id.component;
        let scope = self
            .scopes
            .get(events.owner.scope.as_ref())
            .ok_or(MessageError::Inactive(id))?;
        let generation = scope
            .generation_for(&events.owner)
            .ok_or(MessageError::Inactive(id))?;
        generation
            .admit(id, scope.call_quota.as_ref(), self.call_quota.as_ref())
            .map_err(|error| match error {
                CallError::Withdrawn(_) => MessageError::Withdrawn(id).into(),
                CallError::Retired => MessageError::Inactive(id).into(),
                other => other.into(),
            })
    }

    pub(crate) fn event_scope_mut(
        &mut self,
        events: &ComponentEvents,
    ) -> Result<&mut Scope, MessageError> {
        let scope = self
            .scopes
            .get_mut(events.owner.scope.as_ref())
            .ok_or(MessageError::Inactive(events.owner.id.component))?;
        scope.check_event_access(&events.owner)?;
        Ok(scope)
    }

    pub(crate) fn remove_event_wait(&mut self, scope: &str, identity: &Arc<()>) -> Option<Waker> {
        self.scopes.get_mut(scope)?.event_waits.remove(identity)
    }

    pub(crate) fn report_critical_task_failure(
        &mut self,
        name: &str,
        owner: &Arc<TaskOwner>,
        failure: TaskFailure,
        wakes: &mut WakeBatch,
    ) -> Option<Recovery> {
        let mut recovery = None;
        if let Some(scope) = self.scopes.get_mut(name)
            && scope.withdraw_failed_instance(name, owner, failure, wakes)
        {
            recovery = scope.recover_after_failure(
                name,
                owner.id.component,
                &self.runtime,
                &self.async_task_executor,
            );
            scope.event_waits.wake_revision(wakes);
            self.wake_stale_children(wakes);
            self.events_changed.notify_all();
        }
        self.propagate_withdrawals(wakes);
        recovery
    }

    // A normal switch keeps old calls valid. Only a fault closes the same
    // required dependency edges in descendant snapshots, including retired ones.
    fn propagate_withdrawals(&self, wakes: &mut WakeBatch) {
        let mut descendants: Vec<_> = self
            .scopes
            .values()
            .flat_map(|scope| {
                scope
                    .active
                    .iter()
                    .chain(scope.retired.iter().map(|r| &r.generation))
            })
            .filter(|generation| generation.bindings.parent.is_some())
            .collect();
        descendants.sort_by_key(|generation| generation.depth());
        for generation in descendants {
            generation.withdraw_missing_imports(wakes);
        }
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

    fn ready_to_purge(&self) -> bool {
        self.phase == ScopePhase::Closing && self.preparing == 0 && self.retired.is_empty()
    }

    fn has_event_identity(&self) -> bool {
        self.explicitly_opened || self.revision() != 0 || self.phase != ScopePhase::Open
    }

    fn bind_event_cursor(&self, expected: &mut Option<Weak<()>>) -> Result<(), EventError> {
        if expected.is_some() || self.has_event_identity() {
            let incarnation = Arc::downgrade(&self.identity);
            let expected = expected.get_or_insert_with(|| incarnation.clone());
            if !expected.ptr_eq(&incarnation) || self.phase != ScopePhase::Open {
                return Err(EventError::ScopeClosed);
            }
        }
        Ok(())
    }

    fn holds_component(&self, id: &str) -> bool {
        self.preparing_components.contains_key(id)
            || self
                .active
                .iter()
                .chain(self.retired.iter().map(|retired| &retired.generation))
                .any(|generation| generation.plan.dependencies(id).is_some())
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

    fn close(&mut self, wakes: &mut WakeBatch) -> ScopeClosure {
        if self.phase == ScopePhase::Open {
            self.phase = ScopePhase::Closing;
            self.capacity_wait = None;
            self.epoch = Arc::new(());
            self.wake_startups(wakes);
            if let Some(active) = self.active.take() {
                self.retired.push(Retirement::new(active, None, wakes));
            }
        }
        ScopeClosure::Draining {
            preparations: self.preparing,
            retirements: self.retired.len(),
        }
    }

    fn preparation(
        &self,
        selection: &ResolvedSelection,
        availability: AvailabilityBasis,
        permit: PreparationPermit,
    ) -> Preparation {
        let mut resources =
            Resources::new(selection.plan.startup_order().to_vec(), &selection.plan);
        if let Some(parent) = selection.managed.as_ref().and_then(|m| m.parent.as_ref()) {
            resources.inherit(parent, &selection.plan);
        }
        if let Some(previous) = &self.active {
            let activity = previous.gate.state.lock().expect("call gate");
            let previous_resources = previous.resources.lock().expect("assembly resources");
            resources.reuse(
                previous_resources.as_ref().expect("active resources"),
                &selection.plan,
                &previous.plan,
                &activity.withdrawn,
                &selection.configurations,
            );
        }
        Preparation {
            base_revision: self.revision(),
            availability,
            resources,
            task_pool: self.task_pool.clone(),
            instance_quota: self.instance_quota.clone(),
            permit,
            retain: Vec::new(),
        }
    }

    fn matches_selection(&self, selection: &ResolvedSelection) -> bool {
        self.active
            .as_ref()
            .map_or(selection.plan.startup_order().is_empty(), |current| {
                let activity = current.gate.state.lock().expect("call gate");
                activity.withdrawn.is_empty()
                    && current.plan == selection.plan
                    && current
                        .resources
                        .lock()
                        .expect("assembly resources")
                        .as_ref()
                        .expect("active resources")
                        .matches_configurations(&selection.configurations)
            })
    }

    fn changes(&self, selection: &ResolvedSelection) -> Vec<ComponentChange> {
        let Some(current) = &self.active else {
            return selection
                .plan
                .startup_order()
                .iter()
                .copied()
                .map(ComponentChange::Start)
                .collect();
        };
        let activity = current.gate.state.lock().expect("call gate");
        let resources = current.resources.lock().expect("assembly resources");
        resources
            .as_ref()
            .expect("active resources")
            .changes(
                &selection.plan,
                &current.plan,
                &activity.withdrawn,
                &selection.configurations,
            )
            .collect()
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

    fn check_event_access(&self, owner: &TaskOwner) -> Result<(), MessageError> {
        let id = owner.id.component;
        let generation = self
            .generation_for(owner)
            .ok_or(MessageError::Inactive(id))?;
        generation
            .gate
            .state
            .lock()
            .expect("call gate")
            .check_open(id)
            .map_err(|error| match error {
                CallError::Withdrawn(_) => MessageError::Withdrawn(id),
                _ => MessageError::Inactive(id),
            })
    }

    pub(crate) fn revision(&self) -> u64 {
        self.events.back().map_or(0, |event| event.revision)
    }

    fn status(&self) -> ScopeStatus {
        let components = self.active.as_ref().map_or_else(Vec::new, |generation| {
            if !generation.parents_current() {
                return Vec::new();
            }
            let activity = generation.gate.state.lock().expect("call gate");
            generation
                .plan
                .startup_order()
                .iter()
                .copied()
                .filter(|component| !activity.withdrawn.contains(component))
                .collect()
        });
        ScopeStatus {
            revision: self.revision(),
            components,
        }
    }

    fn usage(&self) -> ScopeUsage {
        let (managed_tasks, _queued_tasks) = self.task_pool.counts();
        let in_flight_calls = self
            .active
            .iter()
            .chain(self.retired.iter().map(|retirement| &retirement.generation))
            .map(|generation| generation.gate.state.lock().expect("call gate").count.calls)
            .fold(0usize, usize::saturating_add);
        ScopeUsage {
            phase: self.phase,
            revision: self.revision(),
            preparations: self.preparing,
            retirements: self.retired.len(),
            in_flight_calls,
            managed_tasks,
            #[cfg(feature = "scheduling")]
            queued_tasks: _queued_tasks,
            component_instances: self.instance_quota.in_use(),
            lifecycle_events: self.events.len(),
            topic_messages: self.messages.retained_messages(),
            accounted_payload_bytes: self.messages.accounted_payload_bytes(),
            async_event_waits: self.event_waits.len(),
        }
    }

    fn registry(&self, name: &str) -> Option<RegistrySnapshot> {
        let revision = self.revision();
        if revision == 0 && !self.explicitly_opened {
            return None;
        }
        let (components, services) = self.active.as_ref().map_or_else(
            || (Vec::new(), Vec::new()),
            |generation| {
                let activity = generation.gate.state.lock().expect("call gate");
                let components = generation
                    .plan
                    .startup_order()
                    .iter()
                    .map(|&component| {
                        let state = if !generation.parents_current()
                            || activity.withdrawn.contains(component)
                        {
                            ComponentState::Withdrawn
                        } else {
                            ComponentState::Active
                        };
                        ComponentInstance {
                            component,
                            owner: generation.plan.owner(component),
                            activation_revision: generation.owners[component].id.revision,
                            state,
                        }
                    })
                    .collect();
                let services = generation
                    .plan
                    .bindings()
                    .map(|binding| RegisteredService {
                        origin: generation
                            .plan
                            .inherited_from(binding.key())
                            .unwrap_or_else(|| &generation.owners[binding.provider].context)
                            .clone(),
                        binding: binding.clone(),
                        available: generation.parents_current()
                            && !activity.withdrawn.contains(binding.provider),
                    })
                    .collect();
                (components, services)
            },
        );
        Some(RegistrySnapshot {
            scope: name.to_owned(),
            revision,
            incarnation: Arc::downgrade(&self.identity),
            routes: self
                .active
                .as_ref()
                .map_or_else(Arc::default, |active| active.plan.routes.clone()),
            phase: self.phase,
            components,
            services,
        })
    }

    fn record(&mut self, event: CommitEvent, wakes: &mut WakeBatch) {
        self.epoch = Arc::new(());
        if self.events.len() == self.limits.lifecycle_history.get() {
            self.events.pop_front();
        }
        self.events.push_back(event);
        self.wake_startups(wakes);
    }

    fn wake_startups(&mut self, wakes: &mut WakeBatch) {
        for waiter in self.startup_waiters.drain(..) {
            wakes.push(waiter.waker);
        }
    }

    pub(crate) fn poll_events(&self, revision: &mut u64) -> EventBatch {
        if self
            .events
            .front()
            .is_some_and(|first| *revision < first.revision - 1)
        {
            let status = self.status();
            *revision = status.revision;
            return EventBatch::Resync(status);
        }
        let events: Vec<_> = self
            .events
            .iter()
            .filter(|event| event.revision > *revision)
            .cloned()
            .collect();
        if let Some(last) = events.last() {
            *revision = last.revision;
        }
        EventBatch::Events(events)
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

    fn observe(
        &mut self,
        scope: &str,
        available: BTreeSet<&'static str>,
        catalog: &Catalog,
        wakes: &mut WakeBatch,
    ) -> Option<bool> {
        let withdrawn = if let Some(generation) = &self.active {
            let mut activity = generation.gate.state.lock().expect("call gate");
            let withdrawn = generation.new_withdrawals(|id| available.contains(id), &activity);
            if !withdrawn.is_empty() {
                crate::rules::successor(self.revision())?;
                generation.withdraw(&mut activity, &withdrawn, wakes);
            }
            withdrawn
        } else {
            Vec::new()
        };
        for generation in self.retired.iter().map(|retired| &retired.generation) {
            let mut activity = generation.gate.state.lock().expect("call gate");
            let withdrawn = generation.new_withdrawals(|id| available.contains(id), &activity);
            generation.withdraw(&mut activity, &withdrawn, wakes);
        }
        self.availability.record(available, catalog);
        if withdrawn.is_empty() {
            // A private target can change eligibility before any active
            // component is withdrawn or a lifecycle revision is issued.
            let availability = &self.availability;
            for waiter in self.startup_waiters.extract_if(.., |waiter| {
                availability
                    .changed_component(&waiter.availability)
                    .is_some()
            }) {
                wakes.push(waiter.waker);
            }
            return Some(false);
        }
        let revision = self.revision() + 1;
        let components = self.status().components;
        self.record(
            CommitEvent {
                scope: scope.to_owned(),
                revision,
                components,
                change: ScopeChange::Withdrawal(withdrawn),
            },
            wakes,
        );
        Some(true)
    }

    fn withdraw_failed_instance(
        &mut self,
        name: &str,
        owner: &Arc<TaskOwner>,
        failure: TaskFailure,
        wakes: &mut WakeBatch,
    ) -> bool {
        let withdrawn = self.active.as_ref().map_or_else(Vec::new, |generation| {
            generation.withdraw_failed_instance(owner, wakes)
        });
        for retirement in &self.retired {
            retirement.generation.withdraw_failed_instance(owner, wakes);
        }
        if withdrawn.is_empty() {
            return false;
        }
        let Some(revision) = crate::rules::successor(self.revision()) else {
            self.close(wakes);
            return true;
        };
        self.record(
            CommitEvent {
                scope: name.to_owned(),
                revision,
                components: self.status().components,
                change: ScopeChange::CriticalTaskFailure { failure, withdrawn },
            },
            wakes,
        );
        true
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

    /// Read a stable snapshot of the component declarations currently registered.
    pub fn catalog(&self) -> Arc<Catalog> {
        self.core
            .components
            .read()
            .expect("component registry")
            .catalog
            .clone()
    }

    /// Whether a late registration inherits mandatory service admission.
    /// This policy is immutable after the builder is consumed.
    #[cfg(feature = "scheduling")]
    pub fn requires_service_channels(&self) -> bool {
        self.core.channels.require_channel
    }

    /// Publish all declarations and factories in one update. Previously
    /// registered component IDs and contracts retain their original meaning.
    pub fn register_components(&self, added: ComponentBatch) -> Result<(), AssemblyError> {
        poll_synchronous(self.install_components(added, false))
    }

    /// Publish factories and allow waiting targets to run asynchronous startup.
    pub async fn register_components_async(
        &self,
        added: ComponentBatch,
    ) -> Result<(), AssemblyError> {
        self.install_components(added, true).await
    }

    async fn install_components(
        &self,
        added: ComponentBatch,
        allow_async: bool,
    ) -> Result<(), AssemblyError> {
        if added.factories.is_empty() {
            return Ok(());
        }
        let changed = added.factories.keys().copied().collect();
        {
            let mut wakes = WakeBatch::default();
            let mut state = self.core.state.lock().expect("kernel state");
            let mut components = self.core.components.write().expect("component registry");
            let merged = components.merged(&added)?;
            *components = Arc::new(merged);
            state.invalidate_catalog(&changed, &mut wakes);
        }
        self.registered_targets(&changed, allow_async).await;
        Ok(())
    }

    /// Remove a batch after all scopes release its components. Canonical
    /// interface and topic types remain valid for existing readers.
    pub fn unregister_components(&self, selected: &[&str]) -> Result<(), UnregisterError> {
        poll_synchronous(self.remove_components(selected, false))
    }

    /// Remove registrations and refresh any waiting asynchronous targets.
    pub async fn unregister_components_async(
        &self,
        selected: &[&str],
    ) -> Result<(), UnregisterError> {
        self.remove_components(selected, true).await
    }

    async fn remove_components(
        &self,
        selected: &[&str],
        allow_async: bool,
    ) -> Result<(), UnregisterError> {
        if selected.is_empty() {
            return Ok(());
        }
        let (previous, removed) = {
            let mut wakes = WakeBatch::default();
            let mut state = self.core.state.lock().expect("kernel state");
            let mut components = self.core.components.write().expect("component registry");
            let removed: BTreeSet<_> = selected
                .iter()
                .map(|&id| {
                    components
                        .catalog
                        .manifest(id)
                        .map(|manifest| manifest.id)
                        .ok_or_else(|| UnregisterError::UnknownComponent(id.to_owned()))
                })
                .collect::<Result<_, _>>()?;
            for (name, scope) in &state.scopes {
                if let Some(&component) = removed.iter().find(|&&id| scope.holds_component(id)) {
                    return Err(UnregisterError::InUse {
                        scope: name.clone(),
                        component,
                    });
                }
            }
            let replacement = Arc::new(components.without(&removed));
            for scope in state.scopes.values_mut() {
                scope.availability.forget_components(&removed);
                // Outstanding complete reports may describe the removed registration.
                scope.observations_applied = scope.observations_issued;
            }
            state.invalidate_catalog(&removed, &mut wakes);
            (std::mem::replace(&mut *components, replacement), removed)
        };
        drop(previous);
        self.registered_targets(&removed, allow_async).await;
        Ok(())
    }

    fn registered_components(&self) -> Arc<ComponentBatch> {
        // Retain metadata for preparation without holding the registry lock across callbacks.
        self.core
            .components
            .read()
            .expect("component registry")
            .clone()
    }

    pub fn plan(&self, selected: &[&str]) -> Result<Plan, AssemblyError> {
        self.catalog().plan(selected)
    }

    /// The required Rust configuration type, reported as a diagnostic name.
    pub fn configuration_type(&self, component: &str) -> Option<&'static str> {
        self.core
            .components
            .read()
            .expect("component registry")
            .factories
            .get(component)?
            .configuration
            .map(|kind| kind.name)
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

    /// Reserve an observation sequence before dispatching an availability check.
    /// The observation follows the scope across assembly revisions until purged.
    pub fn begin_availability_observation(
        &self,
        snapshot: &RegistrySnapshot,
    ) -> Result<AvailabilityObservation, AvailabilityError> {
        let mut state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get_mut(&snapshot.scope)
            .filter(|scope| scope.matches_observed_scope(&snapshot.incarnation))
            .ok_or(AvailabilityError::StaleScope)?;
        let sequence = scope
            .observations_issued
            .checked_add(1)
            .ok_or(AvailabilityError::ObservationExhausted)?;
        scope.observations_issued = sequence;
        Ok(AvailabilityObservation {
            scope: snapshot.scope.clone(),
            incarnation: snapshot.incarnation.clone(),
            sequence,
        })
    }

    /// Apply a complete availability report. A scope with a Target automatically
    /// recomputes its runnable subset and updates its descendants.
    pub fn report_availability(
        &self,
        observation: AvailabilityObservation,
        available: &[&str],
    ) -> Result<ScopeStatus, AvailabilityError> {
        let status = self.record_observation(&observation, available)?;
        if let Some(status) = status {
            return Ok(status);
        }
        poll_synchronous(self.refresh_report(&observation.scope, &observation.incarnation, false))
    }

    /// Drive asynchronous factories after recording the same immediate fault withdrawal.
    pub async fn report_availability_async(
        &self,
        observation: AvailabilityObservation,
        available: &[&str],
    ) -> Result<ScopeStatus, AvailabilityError> {
        if let Some(status) = self.record_observation(&observation, available)? {
            return Ok(status);
        }
        self.refresh_report(&observation.scope, &observation.incarnation, true)
            .await
    }

    fn record_observation(
        &self,
        observation: &AvailabilityObservation,
        available: &[&str],
    ) -> Result<Option<ScopeStatus>, AvailabilityError> {
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get_mut(&observation.scope)
            .ok_or(AvailabilityError::StaleScope)?;
        let current = scope.matches_observed_scope(&observation.incarnation);
        if !crate::rules::accept_report(current, observation.sequence, scope.observations_applied) {
            return Err(if current {
                AvailabilityError::StaleObservation
            } else {
                AvailabilityError::StaleScope
            });
        }
        let catalog = self.catalog();
        let available = Self::available_components(&catalog, available);
        let changed = scope
            .observe(&observation.scope, available, &catalog, &mut wakes)
            .ok_or(AvailabilityError::RevisionExhausted)?;
        scope.observations_applied = observation.sequence;
        let status = scope
            .active
            .as_ref()
            .and_then(|g| g.managed.as_ref())
            .is_none()
            .then(|| scope.status());
        if changed {
            scope.event_waits.wake_revision(&mut wakes);
            state.wake_stale_children(&mut wakes);
            state.events_changed.notify_all();
        }
        state.propagate_withdrawals(&mut wakes);
        Ok(status)
    }

    /// Validate a configured assembly without executing any component.
    pub fn plan_configured(
        &self,
        selected: &[ComponentSelection<'_>],
    ) -> Result<Plan, PrepareError> {
        Ok(Self::resolve_selection(&self.registered_components(), selected)?.plan)
    }

    fn resolve_selection(
        components: &ComponentBatch,
        selected: &[ComponentSelection<'_>],
    ) -> Result<ResolvedSelection, PrepareError> {
        Self::resolve_in(components, selected, None)
    }

    fn resolve_in(
        components: &ComponentBatch,
        selected: &[ComponentSelection<'_>],
        inherited: Option<&crate::assembly::InheritedServices>,
    ) -> Result<ResolvedSelection, PrepareError> {
        let plan = components
            .catalog
            .plan_in(
                selected
                    .iter()
                    .map(|choice| (choice.id, Some(&choice.routes))),
                inherited,
            )
            .map_err(PrepareError::Plan)?;
        let mut configurations = Configurations::new();
        let mut factories = BTreeMap::new();
        for choice in selected {
            let (&id, factory) = components
                .factories
                .get_key_value(choice.id)
                .expect("planned component");
            match (factory.configuration, choice.configuration.as_ref()) {
                (None, None) => {}
                (Some(_), None) => return Err(PrepareError::ConfigurationRequired(id)),
                (None, Some(_)) => return Err(PrepareError::UnexpectedConfiguration(id)),
                (Some(expected), Some(value)) if !expected.matches(value.kind) => {
                    return Err(PrepareError::ConfigurationMismatch {
                        component: id,
                        expected: expected.name,
                        actual: value.kind.name,
                    });
                }
                (Some(_), Some(value)) => {
                    configurations.insert(id, value.clone());
                }
            }
            factories.insert(id, factory.clone());
        }
        Ok(ResolvedSelection {
            managed: None,
            plan,
            configurations: Arc::new(configurations),
            catalog: components.catalog.clone(),
            factories,
        })
    }

    // Called with the state lock held, so removal cannot race a successful check.
    fn check_registration(&self, selection: &ResolvedSelection) -> Result<(), PrepareError> {
        let components = self.core.components.read().expect("component registry");
        for (&id, factory) in &selection.factories {
            if !components
                .factories
                .get(id)
                .is_some_and(|registered| registered.same_registration(factory))
            {
                return Err(PrepareError::RegistrationChanged(id));
            }
        }
        Ok(())
    }

    /// Validate and start a candidate privately. A failed candidate leaves the
    /// active assembly alone. Start callbacks and cleanup run outside state locks.
    pub fn prepare(&self, scope: &str, selected: &[&str]) -> Result<Prepared, PrepareError> {
        self.prepare_configured(scope, &unconfigured(selected))
    }

    /// Prepare only when the inspected scope is still current. A subsequent
    /// concurrent change can still make the prepared assembly stale at commit.
    pub fn prepare_at(
        &self,
        snapshot: &RegistrySnapshot,
        selected: &[&str],
    ) -> Result<Prepared, PrepareError> {
        self.prepare_configured_at(snapshot, &unconfigured(selected))
    }

    /// Prepare a selection with typed configuration for each applicable component.
    pub fn prepare_configured(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
    ) -> Result<Prepared, PrepareError> {
        self.prepare_selection(scope, selected, None, None)
    }

    /// Prepare a selection with one-shot host cancellation. Components can
    /// cooperate through their startup context. Cancellation prevents publication
    /// if accepted before the commit claims the attempt.
    pub fn prepare_configured_cancellable(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
        cancellation: &PreparationCancellation,
    ) -> Result<Prepared, PrepareError> {
        self.prepare_selection(scope, selected, None, Some(cancellation.begin()?))
    }

    /// Prepare synchronous and asynchronous components on the caller's executor.
    /// The first poll reserves capacity. Dropping the future discards its private
    /// work. The kernel wakes suspended startup on invalidation or explicit
    /// cancellation so the executor can poll again and drive cleanup.
    pub async fn prepare_configured_async(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
        cancellation: Option<&PreparationCancellation>,
    ) -> Result<Prepared, PrepareError> {
        let cancellation = cancellation
            .map(PreparationCancellation::begin)
            .transpose()?;
        let (selection, preparation) = self.reserve_selection(scope, selected, None)?;
        self.prepare_plan_async(scope, selection, preparation, cancellation, true)
            .await
    }

    /// Prepare a configured selection only if the inspected scope is still current.
    pub fn prepare_configured_at(
        &self,
        snapshot: &RegistrySnapshot,
        selected: &[ComponentSelection<'_>],
    ) -> Result<Prepared, PrepareError> {
        self.prepare_selection(&snapshot.scope, selected, Some(snapshot), None)
    }

    /// Inspect exactly which instances a configured selection would change.
    /// This validates component declarations and the availability basis without
    /// starting components or reserving preparation capacity or resources.
    pub fn preview_configured_at(
        &self,
        snapshot: &RegistrySnapshot,
        selected: &[ComponentSelection<'_>],
    ) -> Result<AssemblyPreview, PrepareError> {
        let selection = Self::resolve_selection(&self.registered_components(), selected)?;
        self.preview_selection_at(snapshot, selection)
    }

    fn preview_selection_at(
        &self,
        snapshot: &RegistrySnapshot,
        selection: ResolvedSelection,
    ) -> Result<AssemblyPreview, PrepareError> {
        let (availability, changes, capacity) = {
            let state = self.core.state.lock().expect("kernel state");
            let scope = state
                .scopes
                .get(&snapshot.scope)
                .filter(|scope| scope.matches_registry(snapshot))
                .ok_or(PrepareError::StaleRegistry)?;
            self.check_registration(&selection)?;
            if let Some(id) = scope.unavailable(&selection.plan) {
                return Err(PrepareError::Unavailable(id));
            }
            let changes = scope.changes(&selection);
            let new_instances = changes
                .iter()
                .filter_map(ComponentChange::new_instance)
                .count();
            let capacity = self.assembly_capacity(&state, scope, new_instances);
            (
                scope.availability.capture(selection.plan.startup_order()),
                changes,
                capacity,
            )
        };
        let exclusive_conflicts = self.core.exclusive.conflicts(
            &selection.catalog,
            changes.iter().filter_map(ComponentChange::new_instance),
        );
        Ok(AssemblyPreview {
            target: selection.managed.map(|m| m.target),
            scope: snapshot.scope.clone(),
            base_revision: snapshot.revision,
            incarnation: snapshot.incarnation.clone(),
            plan: selection.plan,
            configurations: selection.configurations,
            registrations: Arc::new(
                selection
                    .factories
                    .iter()
                    .map(|(&id, factory)| (id, factory.registration()))
                    .collect(),
            ),
            availability,
            changes: changes.into(),
            capacity,
            exclusive_conflicts,
        })
    }

    /// Refresh the capacity and exclusive resource observations for the same
    /// preview. This reserves nothing and preserves the inspected plan and
    /// configuration. The scope revision, registrations, and availability
    /// must still match, just as for [Self::prepare_preview].
    ///
    /// An error leaves the preview unchanged. Preparation and commit check
    /// current usage again.
    pub fn refresh_preview(&self, preview: &mut AssemblyPreview) -> Result<(), PrepareError> {
        let (capacity, catalog) = {
            let state = self.core.state.lock().expect("kernel state");
            let registered = self.registered_components();
            let scope = Self::check_preview(&state, preview, &registered)?;
            let capacity = self.assembly_capacity(&state, scope, preview.capacity.new_instances);
            (capacity, registered.catalog.clone())
        };
        preview.exclusive_conflicts = self.core.exclusive.conflicts(
            &catalog,
            preview
                .changes
                .iter()
                .filter_map(ComponentChange::new_instance),
        );
        preview.capacity = capacity;
        Ok(())
    }

    fn assembly_capacity(
        &self,
        state: &State,
        scope: &Scope,
        new_instances: usize,
    ) -> AssemblyCapacity {
        AssemblyCapacity {
            new_instances,
            scope_instances: CapacityUsage {
                in_use: scope.instance_quota.in_use(),
                limit: scope.limits.component_instances.map(NonZeroUsize::get),
            },
            kernel_instances: self
                .core
                .instance_quota
                .as_ref()
                .map(|quota| CapacityUsage {
                    in_use: quota.in_use(),
                    limit: Some(quota.limit()),
                }),
            scope_preparations: CapacityUsage {
                in_use: scope.preparing,
                limit: Some(scope.limits.preparations.get()),
            },
            kernel_preparations: CapacityUsage {
                in_use: state.preparing,
                limit: Some(self.core.preparation_limit),
            },
            scope_retirements: scope.active.as_ref().map(|_| CapacityUsage {
                in_use: scope.retired.len(),
                limit: Some(scope.limits.retired_assemblies.get()),
            }),
        }
    }

    /// Prepare the exact selection from a preview if its scope, registrations,
    /// and observed component availability are still current.
    ///
    /// Pass a clone to retain the original preview for another attempt.
    pub fn prepare_preview(&self, preview: AssemblyPreview) -> Result<Prepared, PrepareError> {
        self.prepare_preview_selection(preview, None)
    }

    /// Prepare an inspected change with one-shot host cancellation.
    pub fn prepare_preview_cancellable(
        &self,
        preview: AssemblyPreview,
        cancellation: &PreparationCancellation,
    ) -> Result<Prepared, PrepareError> {
        self.prepare_preview_selection(preview, Some(cancellation.begin()?))
    }

    /// Prepare exactly the inspected selection on the caller's executor.
    pub async fn prepare_preview_async(
        &self,
        preview: AssemblyPreview,
        cancellation: Option<&PreparationCancellation>,
    ) -> Result<Prepared, PrepareError> {
        let cancellation = cancellation
            .map(PreparationCancellation::begin)
            .transpose()?;
        let (scope, selection, preparation) = self.reserve_preview(preview)?;
        self.prepare_plan_async(&scope, selection, preparation, cancellation, true)
            .await
    }

    fn prepare_preview_selection(
        &self,
        preview: AssemblyPreview,
        cancellation: Option<PreparationAttempt>,
    ) -> Result<Prepared, PrepareError> {
        let (scope, selection, preparation) = self.reserve_preview(preview)?;
        self.prepare_plan(&scope, selection, preparation, cancellation)
    }

    fn reserve_preview(
        &self,
        preview: AssemblyPreview,
    ) -> Result<(String, ResolvedSelection, Preparation), PrepareError> {
        if preview.target.is_some() {
            return Err(PrepareError::InvalidTarget(
                "use commit_target_preview to preserve the approved child grants".into(),
            ));
        }
        let name;
        let selection;
        let preparation = {
            let mut state = self.core.state.lock().expect("kernel state");
            let registered = self.registered_components();
            Self::check_preview(&state, &preview, &registered)?;
            let AssemblyPreview {
                scope,
                plan,
                configurations,
                registrations,
                availability,
                ..
            } = preview;
            name = scope;
            let factories = registrations
                .keys()
                .map(|&id| (id, registered.factories[id].clone()))
                .collect();
            selection = ResolvedSelection {
                managed: None,
                plan,
                configurations,
                catalog: registered.catalog.clone(),
                factories,
            };
            self.reserve_preparation(&mut state, &name, &selection, Some(availability))?
        };
        Ok((name, selection, preparation))
    }

    fn check_preview<'a>(
        state: &'a State,
        preview: &AssemblyPreview,
        registered: &ComponentBatch,
    ) -> Result<&'a Scope, PrepareError> {
        let scope = state
            .scopes
            .get(&preview.scope)
            .filter(|scope| scope.matches_revision(preview.base_revision, &preview.incarnation))
            .ok_or(PrepareError::StaleRegistry)?;
        if let Some(id) = scope.availability.changed_component(&preview.availability) {
            return Err(PrepareError::AvailabilityChanged(id));
        }
        for (&id, registration) in preview.registrations.iter() {
            if !registered
                .factories
                .get(id)
                .is_some_and(|factory| registration.ptr_eq(&factory.registration()))
            {
                return Err(PrepareError::RegistrationChanged(id));
            }
        }
        Ok(scope)
    }

    fn prepare_selection(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
        snapshot: Option<&RegistrySnapshot>,
        cancellation: Option<PreparationAttempt>,
    ) -> Result<Prepared, PrepareError> {
        let (selection, preparation) = self.reserve_selection(scope, selected, snapshot)?;
        self.prepare_plan(scope, selection, preparation, cancellation)
    }

    fn reserve_selection(
        &self,
        scope: &str,
        selected: &[ComponentSelection<'_>],
        snapshot: Option<&RegistrySnapshot>,
    ) -> Result<(ResolvedSelection, Preparation), PrepareError> {
        let selection = Self::resolve_selection(&self.registered_components(), selected)?;
        let preparation = {
            let mut state = self.core.state.lock().expect("kernel state");
            if let Some(snapshot) = snapshot
                && !state
                    .scopes
                    .get(scope)
                    .is_some_and(|scope| scope.matches_registry(snapshot))
            {
                return Err(PrepareError::StaleRegistry);
            }
            self.reserve_preparation(&mut state, scope, &selection, None)?
        };
        Ok((selection, preparation))
    }

    fn reserve_preparation(
        &self,
        state: &mut State,
        name: &str,
        selection: &ResolvedSelection,
        availability: Option<AvailabilityBasis>,
    ) -> Result<Preparation, PrepareError> {
        self.check_registration(selection)?;
        if let Some(scope) = state.scopes.get(name) {
            scope.check_open(name)?;
            if selection.managed.is_none()
                && scope.active.as_ref().is_some_and(|g| g.managed.is_some())
            {
                return Err(PrepareError::InvalidTarget(
                    "use set_target for a managed scope".into(),
                ));
            }
            if let Some(id) = scope.unavailable(&selection.plan) {
                return Err(PrepareError::Unavailable(id));
            }
            let limit = scope.limits.preparations.get();
            if scope.preparing == limit {
                return Err(PrepareError::ScopePreparationLimit {
                    scope: name.to_owned(),
                    limit,
                });
            }
        }
        if state.preparing == self.core.preparation_limit {
            return Err(PrepareError::PreparationLimit(self.core.preparation_limit));
        }
        let scope = state.scope_or_insert(name, self.core.scope_limit)?;
        scope.preparations_issued = scope
            .preparations_issued
            .checked_add(1)
            .ok_or(PrepareError::PreparationExhausted)?;
        scope.preparing += 1;
        let components: Vec<_> = selection.factories.keys().copied().collect();
        for &id in &components {
            *scope.preparing_components.entry(id).or_default() += 1;
        }
        let mut ancestors = Vec::new();
        let mut parent = selection.managed.as_ref().and_then(|m| m.parent.as_ref());
        let parent_scope = parent.map(|p| {
            (
                p.generation.scope.clone(),
                Arc::downgrade(&p.generation.task_pool),
            )
        });
        while let Some(view) = parent {
            ancestors.push(view.epoch.clone());
            parent = view.generation.bindings.parent.as_ref();
        }
        if let Some(managed) = &selection.managed {
            scope
                .catalog_watches
                .insert(scope.preparations_issued, managed.catalog_keys());
        }
        let permit = PreparationPermit {
            managed: selection.managed.is_some(),
            published: false,
            parent_scope,
            ancestors,
            state: Arc::downgrade(&self.core.state),
            scope: name.to_owned(),
            serial: scope.preparations_issued,
            components,
        };
        let availability = availability
            .unwrap_or_else(|| scope.availability.capture(selection.plan.startup_order()));
        let preparation = scope.preparation(selection, availability, permit);
        state.preparing += 1;
        Ok(preparation)
    }

    /// Apply the transitive subset of a valid configuration that can currently run.
    /// `available` is the complete set of component IDs currently usable in this
    /// scope. The latest report also constrains manual preparations and commits.
    /// Withdrawals take effect before preparing replacements, including when the
    /// new configuration is invalid or preparation fails.
    pub fn reconcile(
        &self,
        scope: &str,
        configured: &[&str],
        available: &[&str],
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_configured(scope, &unconfigured(configured), available)
    }

    /// Reconcile availability and a selection with typed component configuration.
    pub fn reconcile_configured(
        &self,
        scope: &str,
        configured: &[ComponentSelection<'_>],
        available: &[&str],
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_selection(
            configured,
            ReconcileAvailability::Report { scope, available },
        )
    }

    /// Apply a desired selection using the scope's recorded availability.
    /// The registry snapshot authorizes only the inspected scope revision.
    /// Without an availability report, every registered component is eligible.
    pub fn reconcile_recorded_at(
        &self,
        snapshot: &RegistrySnapshot,
        configured: &[ComponentSelection<'_>],
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_selection(configured, ReconcileAvailability::Recorded(snapshot))
    }

    /// Apply the report on the first poll, then prepare and commit its runnable
    /// selection on the caller's executor. Cancellation and dropping the future
    /// discard private startup work. Withdrawals from the report remain effective.
    /// A cancellation control is bound only when a new assembly is needed.
    pub async fn reconcile_configured_async(
        &self,
        scope: &str,
        configured: &[ComponentSelection<'_>],
        available: &[&str],
        cancellation: Option<&PreparationCancellation>,
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_selection_async(
            configured,
            ReconcileAvailability::Report { scope, available },
            cancellation,
            true,
        )
        .await
    }

    /// Reconcile on the caller's executor using the availability and revision
    /// rules of [Kernel::reconcile_recorded_at].
    pub async fn reconcile_recorded_at_async(
        &self,
        snapshot: &RegistrySnapshot,
        configured: &[ComponentSelection<'_>],
        cancellation: Option<&PreparationCancellation>,
    ) -> Result<ReconcileReport, ReconcileError> {
        self.reconcile_selection_async(
            configured,
            ReconcileAvailability::Recorded(snapshot),
            cancellation,
            true,
        )
        .await
    }

    fn reconcile_selection(
        &self,
        configured: &[ComponentSelection<'_>],
        availability: ReconcileAvailability<'_>,
    ) -> Result<ReconcileReport, ReconcileError> {
        poll_synchronous(self.reconcile_selection_async(configured, availability, None, false))
    }

    async fn reconcile_selection_async(
        &self,
        configured: &[ComponentSelection<'_>],
        availability: ReconcileAvailability<'_>,
        cancellation: Option<&PreparationCancellation>,
        allow_async: bool,
    ) -> Result<ReconcileReport, ReconcileError> {
        let scope = match &availability {
            ReconcileAvailability::Report { scope, .. } => *scope,
            ReconcileAvailability::Recorded(snapshot) => &snapshot.scope,
        };
        // Keep these factory owners outside the state lock, even on a rejected selection.
        let registered = self.registered_components();
        let target = Self::resolve_selection(&registered, configured);
        let mut wakes = WakeBatch::default();
        let (target, suspended, preparation) = {
            let mut state = self.core.state.lock().expect("kernel state");
            if state
                .scopes
                .get(scope)
                .and_then(|s| s.active.as_ref())
                .is_some_and(|g| g.managed.is_some())
            {
                return Err(ReconcileError::Prepare(PrepareError::InvalidTarget(
                    "use set_target or report_availability for a managed scope".into(),
                )));
            }
            let target = match target {
                Err(error)
                    if matches!(&availability, ReconcileAvailability::Report { .. })
                        && !state.scopes.contains_key(scope) =>
                {
                    return Err(ReconcileError::Prepare(error));
                }
                result => result,
            };
            let current_scope = match availability {
                ReconcileAvailability::Report { available, .. } => {
                    let signal = state.events_changed.clone();
                    let current_scope = state
                        .scope_or_insert(scope, self.core.scope_limit)
                        .map_err(ReconcileError::Prepare)?;
                    let catalog = self.catalog();
                    let usable = Self::available_components(&catalog, available);
                    let changed = current_scope
                        .observe(scope, usable, &catalog, &mut wakes)
                        .ok_or(ReconcileError::Prepare(PrepareError::RevisionExhausted))?;
                    current_scope.observations_applied = current_scope.observations_issued;
                    if changed {
                        current_scope.event_waits.wake_revision(&mut wakes);
                        signal.notify_all();
                    }
                    current_scope
                }
                ReconcileAvailability::Recorded(snapshot) => state
                    .scopes
                    .get_mut(scope)
                    .filter(|scope| scope.matches_registry(snapshot))
                    .ok_or(ReconcileError::Prepare(PrepareError::StaleRegistry))?,
            };
            current_scope
                .check_open(scope)
                .map_err(ReconcileError::Prepare)?;
            let target = target.map_err(ReconcileError::Prepare)?;
            let availability = current_scope
                .availability
                .capture(target.plan.startup_order());
            let (target, suspended) = target.filter_available(&current_scope.availability);
            if current_scope.matches_selection(&target) {
                self.check_registration(&target)
                    .map_err(ReconcileError::Prepare)?;
                return Ok(ReconcileReport {
                    revision: current_scope.revision(),
                    suspended,
                });
            }
            let preparation = self
                .reserve_preparation(&mut state, scope, &target, Some(availability))
                .map_err(ReconcileError::Prepare)?;
            (target, suspended, preparation)
        };
        drop(wakes);
        drop(registered);
        let cancellation = cancellation
            .map(PreparationCancellation::begin)
            .transpose()
            .map_err(ReconcileError::Prepare)?;
        let prepared = self
            .prepare_plan_async(scope, target, preparation, cancellation, allow_async)
            .await
            .map_err(ReconcileError::Prepare)?;
        let revision = self.commit(prepared).map_err(ReconcileError::Commit)?;
        Ok(ReconcileReport {
            revision,
            suspended,
        })
    }

    fn available_components(catalog: &Catalog, available: &[&str]) -> BTreeSet<&'static str> {
        available
            .iter()
            .filter_map(|id| catalog.manifest(id).map(|manifest| manifest.id))
            .collect()
    }

    fn prepare_plan(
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

    async fn prepare_plan_async(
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

    /// Atomically publish a candidate prepared against the current scope revision.
    ///
    /// The same prepared value cannot be submitted twice.
    ///
    /// ```compile_fail
    /// use kernel::KernelBuilder;
    /// let kernel = KernelBuilder::new().build();
    /// let candidate = kernel.prepare("scope", &[]).unwrap();
    /// kernel.commit(candidate).unwrap();
    /// kernel.commit(candidate).unwrap();
    /// ```
    pub fn commit(&self, mut prepared: Prepared) -> Result<u64, CommitError> {
        let generation = &prepared.generation;
        if !prepared
            .owner
            .upgrade()
            .is_some_and(|candidate| Arc::ptr_eq(&self.core.identity, &candidate))
        {
            return Err(CommitError::ForeignKernel);
        }
        if prepared
            .cancellation
            .as_ref()
            .is_some_and(PreparationAttempt::is_cancelled)
        {
            return Err(prepared.discard_cancelled());
        }
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        let scope_state = state
            .scopes
            .get_mut(&generation.scope)
            .expect("reserved scope");
        use crate::rules::PublicationFault;
        let current = scope_state.revision();
        let unavailable = scope_state.unavailable(&generation.plan);
        let changed = scope_state
            .availability
            .changed_component(&prepared.availability);
        let pending = scope_state.retired.len();
        let limit = scope_state.limits.retired_assemblies.get();
        if let Some(fault) = crate::rules::publication_fault(crate::rules::Publication {
            open: scope_state.phase == ScopePhase::Open,
            parents: generation.parents_current(),
            catalog: prepared.permit.catalog_current(scope_state),
            base: prepared.base_revision,
            current,
            unavailable: unavailable.is_some(),
            changed: changed.is_some(),
            room: scope_state.active.is_none() || pending < limit,
        }) {
            return Err(match fault {
                PublicationFault::Closed => CommitError::ScopeClosing(generation.scope.clone()),
                PublicationFault::Ancestor => CommitError::ParentChanged,
                PublicationFault::Catalog => {
                    drop(state);
                    CommitError::TargetChanged {
                        cleanup: prepared.discard_private(),
                    }
                }
                PublicationFault::Stale => CommitError::Stale {
                    expected: prepared.base_revision,
                    current,
                },
                PublicationFault::Unavailable => {
                    CommitError::Unavailable(unavailable.expect("unavailable component"))
                }
                PublicationFault::AvailabilityChanged => {
                    CommitError::AvailabilityChanged(changed.expect("changed component"))
                }
                PublicationFault::Capacity => CommitError::RetirementBacklog { pending, limit },
            });
        }
        if prepared
            .cancellation
            .as_ref()
            .is_some_and(|attempt| !attempt.claim_publication())
        {
            drop(state);
            return Err(prepared.discard_cancelled());
        }
        let scope = generation.scope.clone();
        let revision = generation.revision;
        let components = generation.plan.startup_order().to_vec();
        scope_state.availability.release_removed(|id| {
            generation
                .managed
                .as_ref()
                .is_some_and(|m| m.target.contains_component(id))
        });
        scope_state.managed_failure = None;
        scope_state.capacity_wait = None;
        #[cfg(feature = "ctx")]
        let transitions = {
            let mut slot = generation.resources.lock().expect("assembly resources");
            let resources = slot.as_mut().expect("committing prepared generation");
            #[cfg(feature = "scheduling")]
            for branch in resources.fibers.task_branches() {
                branch.publish(revision)
            }
            resources.fibers.publish()
        };
        if let Some(previous) = scope_state.active.replace(generation.clone()) {
            scope_state
                .retired
                .push(Retirement::new(previous, Some(generation), &mut wakes));
        }
        scope_state.record(
            CommitEvent {
                scope,
                revision,
                components,
                change: ScopeChange::Assembly,
            },
            &mut wakes,
        );
        scope_state.event_waits.wake_revision(&mut wakes);
        state.wake_stale_children(&mut wakes);
        state.events_changed.notify_all();
        drop(state);
        prepared.permit.published = true;
        drop(prepared.permit);
        #[cfg(feature = "ctx")]
        drop(transitions);
        prepared.tasks.activate();
        drop(wakes);
        Ok(revision)
    }

    pub fn status(&self, scope: &str) -> ScopeStatus {
        self.core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .get(scope)
            .map_or_else(ScopeStatus::default, Scope::status)
    }

    /// Inspect a committed scope or an explicitly opened scope. An explicitly
    /// opened scope without a commit has revision zero and an empty registry.
    pub fn registry(&self, scope: &str) -> Option<RegistrySnapshot> {
        self.core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .get(scope)?
            .registry(scope)
    }

    /// Active subscriber owners at one checked revision. Reporting a name
    /// conveys no callback, service handle, or authority to run the listener.
    #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
    pub fn listener_components_at(
        &self,
        snapshot: &RegistrySnapshot,
        topic: crate::TopicId,
    ) -> Result<Vec<&'static str>, crate::StaleRegistry> {
        self.watch_listener_components_at(snapshot, topic, None)
    }

    /// The scope owner can supply one stable wake target per listener.
    /// A once handler or manual disposal invalidates its advertisement even
    /// without a registry commit. The first waker is retained for its lifetime.
    #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
    pub fn watch_listener_components_at(
        &self,
        snapshot: &RegistrySnapshot,
        topic: crate::TopicId,
        withdrawn: Option<&std::task::Waker>,
    ) -> Result<Vec<&'static str>, crate::StaleRegistry> {
        let state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get(snapshot.scope())
            .filter(|s| s.matches_registry(snapshot))
            .ok_or(crate::StaleRegistry)?;
        let Some(current) = scope.active.as_ref() else {
            return Ok(Vec::new());
        };
        if !current.parents_current() {
            return Ok(Vec::new());
        }
        let activity = current.gate.state.lock().expect("call gate");
        Ok(current
            .listeners(topic)
            .filter(|entry| {
                !activity.withdrawn.contains(entry.component)
                    && entry.slot.upgrade().is_some_and(|slot| {
                        if let Some(w) = withdrawn {
                            slot.watch(w);
                        }
                        slot.available()
                    })
            })
            .map(|entry| entry.component)
            .collect())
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

    /// Observe the scope's current resource use without running cleanup or
    /// calling any component. Calls and tasks can finish during the read.
    /// Returns `None` if the name does not currently have a scope.
    pub fn scope_usage(&self, name: &str) -> Option<ScopeUsage> {
        self.core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .get(name)
            .map(Scope::usage)
    }

    /// Revoke the current scope and begin draining its work. Use
    /// `collect_scope_retired` to finish reclamation and free the scope's slot.
    pub fn close_scope(&self, name: &str) -> ScopeClosure {
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        let report = state.close_tree(name, &mut wakes);
        state.events_changed.notify_all();
        report
    }

    /// Shut down the inspected scope only if its incarnation and revision
    /// still match the snapshot.
    pub fn close_scope_at(
        &self,
        snapshot: &RegistrySnapshot,
    ) -> Result<ScopeClosure, StaleRegistry> {
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        state
            .scopes
            .get(&snapshot.scope)
            .filter(|scope| scope.matches_registry(snapshot))
            .ok_or(StaleRegistry)?;
        let report = state.close_tree(&snapshot.scope, &mut wakes);
        state.events_changed.notify_all();
        Ok(report)
    }

    /// Start from the current scope status and observe later revisions.
    /// Use [Self::subscribe_registry] to start from the full registry instead.
    pub fn subscribe(&self, scope: &str) -> (ScopeStatus, EventCursor) {
        let state = self.core.state.lock().expect("kernel state");
        let current = state.scopes.get(scope);
        let status = current.map_or_else(ScopeStatus::default, Scope::status);
        let incarnation = current
            .filter(|scope| scope.has_event_identity())
            .map(|scope| Arc::downgrade(&scope.identity));
        let cursor = self.event_cursor(scope, status.revision, incarnation);
        (status, cursor)
    }

    /// Read the full registry and subscribe to later lifecycle revisions
    /// of that same scope in one operation.
    ///
    /// An explicitly opened empty scope starts at revision zero. Returns
    /// `None` if the scope has no registry yet or is closing. If history
    /// expires, call this again to get a fresh registry and matching cursor.
    pub fn subscribe_registry(&self, scope: &str) -> Option<(RegistrySnapshot, EventCursor)> {
        let state = self.core.state.lock().expect("kernel state");
        let current = state
            .scopes
            .get(scope)
            .filter(|scope| scope.phase == ScopePhase::Open)?;
        let registry = current.registry(scope)?;
        let cursor =
            self.event_cursor(scope, registry.revision, Some(registry.incarnation.clone()));
        Some((registry, cursor))
    }

    fn event_cursor(
        &self,
        scope: &str,
        revision: u64,
        incarnation: Option<Weak<()>>,
    ) -> EventCursor {
        EventCursor {
            owner: Arc::downgrade(&self.core.identity),
            scope: scope.to_owned(),
            incarnation,
            revision,
        }
    }

    /// Read pending commit notifications without running subscriber code in the kernel.
    pub fn poll_events(&self, cursor: &mut EventCursor) -> Result<EventBatch, EventError> {
        self.check_event_cursor(cursor)?;
        let state = self.core.state.lock().expect("kernel state");
        let Some(scope) = state.scopes.get(&cursor.scope) else {
            return if cursor.incarnation.is_some() {
                Err(EventError::ScopeClosed)
            } else {
                Ok(EventBatch::Events(Vec::new()))
            };
        };
        scope.bind_event_cursor(&mut cursor.incarnation)?;
        Ok(scope.poll_events(&mut cursor.revision))
    }

    /// Await lifecycle changes on the caller's executor. Open the scope
    /// explicitly to await its first commit. An unopened scope cannot
    /// reserve wait capacity.
    ///
    /// Shares the scope's asynchronous wait limit with components. Dropping
    /// the future releases its wait slot without advancing the cursor.
    pub async fn wait_events_async(
        &self,
        cursor: &mut EventCursor,
    ) -> Result<EventBatch, EventWaitError> {
        self.check_event_cursor(cursor)?;
        let name = &cursor.scope;
        let incarnation = &mut cursor.incarnation;
        let revision = &mut cursor.revision;
        let mut registration = WaitRegistration::new(Arc::downgrade(&self.core.state), name);
        poll_fn(|context| {
            // The executor's waker may run code when cloned or dropped.
            let mut waker = Some(context.waker().clone());
            let mut state = self.core.state.lock().expect("kernel state");
            let scope = state.scopes.get_mut(name).ok_or_else(|| {
                if incarnation.is_some() {
                    EventWaitError::from(EventError::ScopeClosed)
                } else {
                    EventWaitError::ScopeNotOpen
                }
            })?;
            scope.bind_event_cursor(incarnation)?;
            if incarnation.is_none() {
                return Poll::Ready(Err(EventWaitError::ScopeNotOpen));
            }
            if scope.revision() > *revision {
                return Poll::Ready(Ok(scope.poll_events(revision)));
            }
            registration
                .register(
                    &mut scope.event_waits,
                    &EventInterest::Lifecycle,
                    &mut waker,
                )
                .map_err(EventWaitError::AsyncWaitLimit)?;
            Poll::Pending
        })
        .await
    }

    fn check_event_cursor(&self, cursor: &EventCursor) -> Result<(), EventError> {
        if !cursor.owner.ptr_eq(&Arc::downgrade(&self.core.identity)) {
            return Err(EventError::ForeignKernel);
        }
        Ok(())
    }

    pub fn service<S: Service>(&self, scope: &str) -> Option<ServiceHandle<S>> {
        self.service_key::<S>(scope, ServiceKey::unnamed(S::ID))
    }

    /// Acquire the current service for this name and interface.
    pub fn service_named<S: Service>(
        &self,
        scope: &str,
        name: &'static str,
    ) -> Option<ServiceHandle<S>> {
        self.service_key::<S>(scope, ServiceKey::named(S::ID, name))
    }

    fn service_key<S: Service>(&self, scope: &str, key: ServiceKey) -> Option<ServiceHandle<S>> {
        let state = self.core.state.lock().expect("kernel state");
        let generation = state.scopes.get(scope)?.active.as_ref()?;
        self.service_handle::<S>(scope, generation, key)
    }

    /// Acquire a service from the assembly inspected by the caller. If the
    /// scope has changed, take a fresh registry before retrying the lookup.
    pub fn service_at<S: Service>(
        &self,
        snapshot: &RegistrySnapshot,
    ) -> Result<Option<ServiceHandle<S>>, StaleRegistry> {
        self.service_key_at::<S>(snapshot, ServiceKey::unnamed(S::ID))
    }

    /// Acquire a named service only from the inspected scope revision.
    pub fn service_named_at<S: Service>(
        &self,
        snapshot: &RegistrySnapshot,
        name: &'static str,
    ) -> Result<Option<ServiceHandle<S>>, StaleRegistry> {
        self.service_key_at::<S>(snapshot, ServiceKey::named(S::ID, name))
    }

    fn service_key_at<S: Service>(
        &self,
        snapshot: &RegistrySnapshot,
        key: ServiceKey,
    ) -> Result<Option<ServiceHandle<S>>, StaleRegistry> {
        let state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get(&snapshot.scope)
            .filter(|scope| scope.matches_registry(snapshot))
            .ok_or(StaleRegistry)?;
        Ok(scope
            .active
            .as_ref()
            .and_then(|generation| self.service_handle::<S>(&snapshot.scope, generation, key)))
    }

    fn service_handle<S: Service>(
        &self,
        scope: &str,
        generation: &Generation,
        key: ServiceKey,
    ) -> Option<ServiceHandle<S>> {
        let expected = generation.bindings.services.get(&key)?;
        let binding = expected.upgrade()?;
        (generation.parents_current()
            && binding.matches::<S>(key)
            && generation.provider_available(binding.component()).is_ok())
        .then(|| ServiceHandle {
            #[cfg(feature = "scheduling")]
            pool: binding.pool().map(Arc::downgrade),
            #[cfg(feature = "scheduling")]
            clock: self.core.clock.clone(),
            state: Arc::downgrade(&self.core.state),
            scope: scope.to_owned(),
            key,
            expected: expected.clone(),
            grant: generation
                .plan
                .inherited(key)
                .map(|item| Arc::downgrade(&item.grant)),
            marker: std::marker::PhantomData,
        })
    }

    /// Wait up to `budget` for retired calls to drain, then run ready cleanups.
    /// The budget covers calls, tasks and other collectors. Instances still held
    /// by another view remain pending. Synchronous cleanup runs to completion.
    pub fn collect_retired(&self, budget: Duration) -> ReapReport {
        crate::context::wait_cleanup(self.collect_retirements(budget, |_, _| true))
    }

    /// Poll ready retirements on the calling executor. If the caller stops
    /// waiting, automatic scopes resume the same cleanup. For manual, reviewed
    /// or closing scopes the next explicit collector resumes it.
    pub async fn collect_retired_async(&self) -> ReapReport {
        self.collect_retirements(Duration::ZERO, |_, _| true).await
    }

    /// Reclaim retired assemblies and a pending closure in one scope.
    /// The report only covers the scope incarnation found at entry. Returns
    /// `None` if the name had no scope at entry.
    /// The budget covers calls, tasks and other collectors in this scope.
    /// Synchronous cleanup runs to completion.
    pub fn collect_scope_retired(&self, name: &str, budget: Duration) -> Option<ReapReport> {
        self.collect_scope_retired_matching(name, None, budget)
    }

    /// Reclaim retirements only in the scope observed in `snapshot`.
    /// Later revisions of the same scope, including its closure, are eligible.
    /// A scope opened under the same name after closure is a different target.
    /// Waiting and cleanup follow the rules of `collect_scope_retired`.
    pub fn collect_scope_retired_at(
        &self,
        snapshot: &RegistrySnapshot,
        budget: Duration,
    ) -> Result<ReapReport, StaleRegistry> {
        self.collect_scope_retired_matching(&snapshot.scope, Some(&snapshot.incarnation), budget)
            .ok_or(StaleRegistry)
    }

    /// Wait for the calls and affected tasks of assemblies already retired
    /// when first polled. Later retirements remain separate.
    ///
    /// The scope's asynchronous wait budget is shared with event readers.
    /// Dropping the future releases its slot. This runs no cleanup callbacks.
    /// Use [Self::collect_scope_retired_at] to reclaim resources afterwards.
    /// Private candidates and other views can still hold retiring instances.
    pub async fn wait_retired_work(
        &self,
        snapshot: &RegistrySnapshot,
    ) -> Result<(), RetirementWaitError> {
        self.wait_retirements(snapshot, None).await
    }

    /// Wait until existing retirements through `revision` have left this
    /// scope's registry, including cleanups already owned by another collector.
    /// Later publications and a new incarnation of the same name are separate.
    /// Does not run cleanup. A managed scope or a separate collector must
    /// drive it. Bound the wait when other views may still retain resources.
    /// Check the collector's report or the managed target's reclamation
    /// failure for callback errors. Uses the same wait budget as event readers.
    pub async fn wait_reclaimed_at(
        &self,
        snapshot: &RegistrySnapshot,
        revision: u64,
    ) -> Result<(), RetirementWaitError> {
        self.wait_retirements(snapshot, Some(revision)).await
    }

    async fn wait_retirements(
        &self,
        snapshot: &RegistrySnapshot,
        reclaim_through: Option<u64>,
    ) -> Result<(), RetirementWaitError> {
        let name = &snapshot.scope;
        let through_revision = {
            let state = self.core.state.lock().expect("kernel state");
            state
                .scopes
                .get(name)
                .filter(|scope| scope.matches_incarnation(&snapshot.incarnation))
                .ok_or(RetirementWaitError::StaleScope)?
                .retired
                .last()
                .map(|retired| retired.generation.revision)
        };
        let Some(through_revision) = through_revision else {
            return Ok(());
        };
        let through_revision = through_revision.min(reclaim_through.unwrap_or(u64::MAX));
        let mut registration = WaitRegistration::new(Arc::downgrade(&self.core.state), name);
        poll_fn(|cx| {
            let mut waker = Some(cx.waker().clone());
            let mut state = self.core.state.lock().expect("kernel state");
            let scope = state.scopes.get_mut(name);
            let Some(scope) =
                scope.filter(|scope| scope.matches_incarnation(&snapshot.incarnation))
            else {
                // The scope observed at entry was reclaimed elsewhere.
                return Poll::Ready(Ok(()));
            };
            // Retirements are appended in revision order and removed after
            // cleanup. A revision bound observes the original work without
            // holding generations alive while an executor parks this future.
            // A racing completion acquires the same lock before notifying.
            if scope
                .retired
                .iter()
                .take_while(|retired| retired.generation.revision <= through_revision)
                .all(|retired| reclaim_through.is_none() && retired.work_is_idle())
            {
                return Poll::Ready(Ok(()));
            }
            registration
                .register(
                    &mut scope.event_waits,
                    &EventInterest::Retirement,
                    &mut waker,
                )
                .map_err(RetirementWaitError::AsyncWaitLimit)?;
            Poll::Pending
        })
        .await
    }

    fn collect_scope_retired_matching(
        &self,
        name: &str,
        expected: Option<&Weak<()>>,
        budget: Duration,
    ) -> Option<ReapReport> {
        let identity = {
            let state = self.core.state.lock().expect("kernel state");
            let scope = state.scopes.get(name)?;
            if expected.is_some_and(|identity| !scope.matches_incarnation(identity)) {
                return None;
            }
            Arc::downgrade(&scope.identity)
        };
        Some(crate::context::wait_cleanup(
            self.collect_retirements(budget, |candidate, scope| {
                candidate == name && scope.matches_incarnation(&identity)
            }),
        ))
    }

    async fn collect_retirements(
        &self,
        budget: Duration,
        includes: impl Fn(&str, &Scope) -> bool,
    ) -> ReapReport {
        let mut retired: Vec<_> = self
            .core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .iter()
            .filter(|(name, scope)| includes(name, scope))
            .flat_map(|(_, scope)| scope.retired.iter().cloned())
            .collect();
        let start = Instant::now();
        let mut cleaned = Vec::new();
        // Release children's snapshot leases before evaluating their ancestors.
        retired.sort_by_key(|r| std::cmp::Reverse(r.generation.depth()));
        retired.reverse();
        let mut batch = reaper::ReapBatch {
            kernel: self,
            remaining: retired,
        };
        while let Some(retired) = batch.remaining.last() {
            let generation = &retired.generation;
            let idle = if budget.is_zero() {
                retired.work_is_idle()
            } else {
                generation
                    .gate
                    .wait_for_idle(budget.saturating_sub(start.elapsed()))
                    && generation
                        .task_pool
                        .wait_for_idle(&retired.owners, budget.saturating_sub(start.elapsed()))
            };
            if idle
                && let Some(failures) = retired.finish(budget.saturating_sub(start.elapsed())).await
            {
                cleaned.push(self.complete_retirement(retired, failures));
            }
            batch.remaining.pop();
        }
        let pending_retirements: Vec<_> = self
            .core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .iter()
            .filter(|(name, scope)| includes(name, scope))
            .flat_map(|(_, scope)| &scope.retired)
            .map(|retired| {
                let generation = &retired.generation;
                let activity = generation.gate.state.lock().expect("call gate");
                PendingRetirement {
                    scope: generation.scope.clone(),
                    revision: generation.revision,
                    active_calls: activity.count.calls,
                    tasks: generation.task_pool.pending(&retired.owners),
                    retained_components: generation.retained(&retired.owners),
                }
            })
            .collect();
        ReapReport {
            cleaned,
            pending: pending_retirements.len(),
            pending_retirements,
            closed_scopes: self.purge_closed_scopes(includes),
        }
    }

    fn purge_closed_scopes(&self, includes: impl Fn(&str, &Scope) -> bool) -> Vec<ClosedScope> {
        let ready: Vec<_> = self
            .core
            .state
            .lock()
            .expect("kernel state")
            .scopes
            .iter()
            .filter(|(name, scope)| includes(name, scope) && scope.ready_to_purge())
            .map(|(name, scope)| (name.clone(), scope.identity.clone()))
            .collect();
        let mut closed = Vec::new();
        for (scope, identity) in ready {
            let messages = {
                let mut state = self.core.state.lock().expect("kernel state");
                let Some(entry) = state.scopes.get_mut(&scope).filter(|entry| {
                    entry.ready_to_purge() && Arc::ptr_eq(&entry.identity, &identity)
                }) else {
                    continue;
                };
                entry.phase = ScopePhase::Purging;
                entry.messages.detach()
            };
            let message_drop_failures = messages.purge();
            let removed = self
                .core
                .state
                .lock()
                .expect("kernel state")
                .scopes
                .remove(&scope);
            drop(removed);
            closed.push(ClosedScope {
                scope,
                message_drop_failures,
            });
        }
        closed
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let mut wakes = WakeBatch::default();
        let mut state = self.state.lock().expect("kernel state");
        for scope in state.scopes.values_mut() {
            if let Some(generation) = &scope.active {
                generation.gate.close();
                generation
                    .task_pool
                    .cancel(generation.owners.values().map(Arc::as_ref), &mut wakes);
            }
            scope.event_waits.wake_all(&mut wakes);
        }
        state.events_changed.notify_all();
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

impl Prepared {
    fn discard_cancelled(&mut self) -> CommitError {
        CommitError::Cancelled {
            cleanup: self.discard_private(),
        }
    }

    fn discard_private(&mut self) -> Vec<CleanupFailure> {
        drop(std::mem::take(&mut self.tasks));
        let mut resources = self
            .generation
            .resources
            .lock()
            .expect("assembly resources")
            .take()
            .expect("private resources");
        resources.finish()
    }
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

struct Preparation {
    base_revision: u64,
    availability: AvailabilityBasis,
    resources: Resources,
    task_pool: Arc<TaskPool>,
    instance_quota: Arc<Quota>,
    permit: PreparationPermit,
    retain: Vec<&'static str>,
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

impl PreparationPermit {
    fn catalog_current(&self, scope: &Scope) -> bool {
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

struct StartupWaiter {
    ancestors: Vec<Weak<()>>,
    serial: u64,
    availability: AvailabilityBasis,
    waker: Waker,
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

impl Drop for PreparationPermit {
    fn drop(&mut self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let (removed, local, parent, ready) = {
            let mut state = state.lock().expect("kernel state");
            state.preparing -= 1;
            let scope = state.scopes.get_mut(&self.scope).expect("reserved scope");
            scope.preparing -= 1;
            scope.catalog_watches.remove(&self.serial);
            for id in &self.components {
                let held = scope
                    .preparing_components
                    .get_mut(id)
                    .expect("reserved component");
                *held -= 1;
                if *held == 0 {
                    scope.preparing_components.remove(id);
                }
            }
            let removed = if !scope.explicitly_opened
                && scope.phase == ScopePhase::Open
                && scope.preparing == 0
                && scope.active.is_none()
                && scope.availability.usable().is_none()
            {
                state.scopes.remove(&self.scope)
            } else {
                None
            };
            // A rejected or cancelled candidate can be the last owner of
            // reused instances and of a parent view. Wake both after releasing
            // the lock. The successful path collects after publishing the tree.
            let mut local = None;
            let mut parent = None;
            if !self.published {
                local = state.auto_sweep(&self.scope);
                if let Some((name, pool)) = &self.parent_scope
                    && state
                        .scopes
                        .get(name)
                        .is_some_and(|s| pool.ptr_eq(&Arc::downgrade(&s.task_pool)))
                {
                    parent = state.auto_sweep(name);
                }
            }
            (removed, local, parent, state.capacity_recoveries())
        };
        drop(removed);
        for sweep in local.into_iter().chain(parent) {
            sweep.start();
        }
        for recovery in ready {
            recovery.run();
        }
    }
}

#[derive(Clone)]
struct Retirement {
    cleanup: Arc<reaper::CleanupSlot>,
    generation: Arc<Generation>,
    owners: BTreeSet<InstanceId>,
}

impl Retirement {
    fn new(
        generation: Arc<Generation>,
        replacement: Option<&Generation>,
        wakes: &mut WakeBatch,
    ) -> Self {
        generation.gate.close();
        #[cfg(feature = "scheduling")]
        generation.recheck_waiters(wakes);
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        if let Some(resources) = generation
            .resources
            .lock()
            .expect("assembly resources")
            .as_ref()
        {
            for branch in resources.fibers.task_branches() {
                branch.retire(generation.revision, wakes)
            }
        }
        let removed: Vec<_> = generation
            .owners
            .iter()
            .filter(|&(id, owner)| {
                replacement
                    .and_then(|generation| generation.owners.get(id))
                    .is_none_or(|new| !Arc::ptr_eq(owner, new))
            })
            .map(|(_, owner)| owner.as_ref())
            .collect();
        generation.task_pool.cancel(removed.iter().copied(), wakes);
        let owners = removed.into_iter().map(|owner| owner.id).collect();
        Self {
            generation,
            owners,
            cleanup: Arc::default(),
        }
    }

    fn work_is_idle(&self) -> bool {
        self.generation.gate.is_idle() && self.generation.task_pool.is_idle(&self.owners)
    }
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

    #[cfg(feature = "scheduling")]
    pub(crate) fn routing_grant(&self, key: ServiceKey) -> Option<Weak<()>> {
        self.plan
            .inherited(key)
            .map(|item| Arc::downgrade(&item.grant))
    }

    /// An inherited provider can remain healthy even when its caller loses
    /// the route. Wake the caller to validate its own handle before dispatch.
    #[cfg(feature = "scheduling")]
    fn recheck_waiters(&self, wakes: &mut WakeBatch) {
        for binding in self.bindings.services.values().filter_map(Weak::upgrade) {
            if let Some(pool) = binding.pool() {
                pool.recheck(wakes);
            }
        }
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn has_blocking_pool(&self) -> bool {
        self.task_pool.blocking.is_some()
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn has_async_queue(&self) -> bool {
        self.task_pool.has_async_queue()
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn spawn_blocking(
        &self,
        component: &'static str,
        name: &str,
        request: crate::scheduling::Request<'_>,
        task: crate::task::Task,
        tracking: crate::scheduling::Tracking,
    ) -> Result<Option<crate::TaskReceipt>, CallError> {
        self.enqueue_finite(
            component,
            name,
            request,
            crate::scheduling::FiniteTask::Blocking(task),
            tracking,
        )
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn enqueue_finite(
        &self,
        component: &'static str,
        name: &str,
        request: crate::scheduling::Request<'_>,
        task: crate::scheduling::FiniteTask,
        tracking: crate::scheduling::Tracking,
    ) -> Result<Option<crate::TaskReceipt>, CallError> {
        if matches!(task, crate::scheduling::FiniteTask::Async(_)) {
            self.task_pool.require_async_executor()?;
        }
        if request.signal.is_some_and(|signal| signal.cancelled()) {
            return Err(crate::ScheduleError::Cancelled.into());
        }
        let pool = self
            .task_pool
            .blocking
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or(crate::ScheduleError::Unsupported)?;
        let (mut ticket, pinned) = {
            let activity = self.gate.state.lock().expect("call gate");
            activity.check_open(component)?;
            let ticket = self
                .task_pool
                .record(&self.owners[component], name, false, true)?;
            let mut pins = self.job_pins.lock().expect("job pins");
            let cached = pins.entry(component).or_default();
            let pinned = cached.upgrade().unwrap_or_else(|| {
                let resources = self.resources.lock().expect("assembly resources");
                let pin = Arc::new(
                    resources
                        .as_ref()
                        .expect("open resources")
                        .pin(&self.plan, component),
                );
                *cached = Arc::downgrade(&pin);
                pin
            });
            (ticket, pinned)
        };
        // Inherited calls share the provider's resources and cancellation
        // boundary. Only fairness follows the calling scope across the handoff.
        ticket.flow_scope = request.scope.filter(|s| *s != self.scope).map(Arc::from);
        let options = request.options;
        let flow = crate::scheduling::Flow {
            scope: ticket
                .flow_scope
                .as_ref()
                .unwrap_or(&self.owners[component].scope)
                .clone(),
            source: component,
            group: options.group,
        };
        Ok(pool.submit(flow, options, ticket, pinned, task, tracking)?)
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

    fn withdraw_missing_imports(&self, wakes: &mut WakeBatch) {
        let mut blocked = BTreeSet::new();
        for binding in self.plan.bindings() {
            let Some(origin) = self.plan.inherited_from(binding.key()) else {
                continue;
            };
            let mut source = self;
            while source.scope != origin.scope() {
                source = &source
                    .bindings
                    .parent
                    .as_ref()
                    .expect("imported owner")
                    .generation;
            }
            if source.provider_available(origin.component()).is_err() {
                blocked.extend(
                    binding
                        .consumers
                        .iter()
                        .filter(|c| c.required)
                        .map(|c| c.component),
                );
            }
        }
        if !blocked.is_empty() {
            let mut activity = self.gate.state.lock().expect("call gate");
            let withdrawn = self.new_withdrawals(|id| !blocked.contains(id), &activity);
            self.withdraw(&mut activity, &withdrawn, wakes);
        }
    }

    fn new_withdrawals(
        &self,
        available: impl Fn(&str) -> bool,
        activity: &Activity,
    ) -> Vec<&'static str> {
        self.plan
            .suspensions(available)
            .into_iter()
            .map(|item| item.component)
            .filter(|component| !activity.withdrawn.contains(component))
            .collect()
    }

    fn withdraw(
        &self,
        activity: &mut Activity,
        components: &[&'static str],
        wakes: &mut WakeBatch,
    ) {
        // This set only grows within a generation. Publish the conservative
        // slow path *before* inserting under the gate lock. Readers observing
        // the flag must take that lock before inspecting the provider.
        if !components.is_empty() {
            self.gate
                .withdrawals
                .store(true, std::sync::atomic::Ordering::Release);
            activity.withdrawn.extend(components.iter().copied());
        }
        #[cfg(feature = "scheduling")]
        self.recheck_waiters(wakes);
        self.task_pool
            .cancel(components.iter().map(|id| self.owners[id].as_ref()), wakes);
    }

    fn withdraw_failed_instance(
        &self,
        owner: &Arc<TaskOwner>,
        wakes: &mut WakeBatch,
    ) -> Vec<&'static str> {
        let component = owner.id.component;
        if !self
            .owners
            .get(component)
            .is_some_and(|active| Arc::ptr_eq(active, owner))
        {
            return Vec::new();
        }
        let mut activity = self.gate.state.lock().expect("call gate");
        let withdrawn = self.new_withdrawals(|id| id != component, &activity);
        if !withdrawn.is_empty() {
            self.withdraw(&mut activity, &withdrawn, wakes);
        }
        withdrawn
    }

    pub(crate) fn admit(
        self: &Arc<Self>,
        component: &'static str,
        scope_quota: Option<&Arc<Quota>>,
        kernel_quota: Option<&Arc<Quota>>,
    ) -> Result<Admission, CallError> {
        if !self.parents_current() {
            return Err(CallError::Retired);
        }
        let mut activity = self.gate.state.lock().expect("call gate");
        activity.check_open(component)?;
        let scope_permit = scope_quota
            .map(|quota| quota.acquire(CallError::ScopeCallLimit))
            .transpose()?;
        let kernel_permit = kernel_quota
            .map(|quota| quota.acquire(CallError::KernelCallLimit))
            .transpose()?;
        let revoked = activity.withdrawn.contains(component);
        if !crate::rules::take_call(&mut activity.count, revoked) {
            // check_open already excluded a revoked/retired call under this lock.
            return Err(CallError::ScopeCallLimit(usize::MAX));
        }
        Ok(Admission {
            generation: Some(self.clone()),
            scope_permit,
            kernel_permit,
        })
    }

    pub(crate) fn provider_available(&self, component: &'static str) -> Result<(), CallError> {
        // Only for a pinned, already-admitted view. Retirement alone allows
        // it to finish. New top-level calls always check the gate under lock.
        if crate::rules::pinned_fast_path(
            self.gate
                .withdrawals
                .load(std::sync::atomic::Ordering::Acquire),
        ) {
            return Ok(());
        }
        self.gate
            .state
            .lock()
            .expect("call gate")
            .provider_available(component)
    }

    pub(crate) fn spawn_task(
        &self,
        component: &'static str,
        name: &str,
        critical: bool,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        let (ticket, pinned) = self.reserve_task(component, name, critical)?;
        ticket.spawn(pinned, task)
    }

    pub(crate) fn spawn_async_task(
        &self,
        component: &'static str,
        name: &str,
        critical: bool,
        task: AsyncTask,
    ) -> Result<(), CallError> {
        self.task_pool.require_async_executor()?;
        let (ticket, pinned) = self.reserve_task(component, name, critical)?;
        ticket.dispatch_async(pinned, task);
        Ok(())
    }

    fn reserve_task(
        &self,
        component: &'static str,
        name: &str,
        critical: bool,
    ) -> Result<(TaskTicket, Resources), CallError> {
        let activity = self.gate.state.lock().expect("call gate");
        activity.check_open(component)?;
        let ticket = self
            .task_pool
            .add(&self.owners[component], name, critical)?;
        let resources = self.resources.lock().expect("assembly resources");
        let pinned = resources
            .as_ref()
            .expect("open resources")
            .pin(&self.plan, component);
        Ok((ticket, pinned))
    }

    fn retained(&self, owners: &BTreeSet<InstanceId>) -> Vec<&'static str> {
        let resources = self.resources.lock().expect("assembly resources");
        resources
            .as_ref()
            .map_or_else(Vec::new, |resources| resources.retained(owners))
    }

    fn take_ready(&self, owners: &BTreeSet<InstanceId>) -> Option<Resources> {
        let (closed, calls) = {
            let gate = self.gate.state.lock().expect("call gate");
            (gate.count.closed, gate.count.calls)
        };
        let idle = self.task_pool.is_idle(owners);
        {
            let mut slot = self.resources.lock().expect("assembly resources");
            // Retired instances cannot gain new owners. A private candidate
            // or an older view can still hold its original ownership pins.
            let held = !slot.as_ref()?.retained(owners).is_empty();
            #[cfg(all(feature = "ctx", feature = "scheduling"))]
            let held = held
                || slot
                    .as_ref()?
                    .fibers
                    .task_branches()
                    .any(|branch| branch.busy());
            if !crate::rules::may_reclaim(
                closed,
                calls,
                idle,
                Arc::strong_count(&self.child_leases),
                held,
            ) {
                return None;
            }
            slot.take()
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

impl Activity {
    fn check_open(&self, component: &'static str) -> Result<(), CallError> {
        if !crate::rules::may_enter(false, self.count.closed, self.withdrawn.contains(component)) {
            return Err(if self.count.closed {
                CallError::Retired
            } else {
                CallError::Withdrawn(component)
            });
        }
        Ok(())
    }

    fn provider_available(&self, component: &'static str) -> Result<(), CallError> {
        if !crate::rules::may_enter(true, self.count.closed, self.withdrawn.contains(component)) {
            return Err(CallError::Withdrawn(component));
        }
        Ok(())
    }
}

impl Gate {
    fn close(&self) {
        crate::rules::retire(&mut self.state.lock().expect("call gate").count);
        self.idle.notify_all();
    }

    fn wait_for_idle(&self, budget: Duration) -> bool {
        let state = self.state.lock().expect("call gate");
        let (state, _) = self
            .idle
            .wait_timeout_while(state, budget, |state| state.count.calls != 0)
            .expect("call gate");
        state.count.calls == 0
    }

    fn is_idle(&self) -> bool {
        self.state.lock().expect("call gate").count.calls == 0
    }
}

pub(crate) struct Admission {
    generation: Option<Arc<Generation>>,
    scope_permit: Option<Permit>,
    kernel_permit: Option<Permit>,
}

impl Admission {
    #[cfg(all(feature = "scheduling", feature = "contract-metadata"))]
    pub(crate) fn shared_quota(&self) -> bool {
        self.scope_permit.is_some() || self.kernel_permit.is_some()
    }

    pub(crate) fn generation(&self) -> &Arc<Generation> {
        self.generation.as_ref().expect("admission")
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let generation = self.generation.take().expect("admission");
        let gate = &generation.gate;
        #[cfg(feature = "scheduling")]
        let mut wakes = WakeBatch::default();
        let mut state = gate.state.lock().expect("call gate");
        #[cfg(feature = "scheduling")]
        {
            if let Some(p) = self.scope_permit.take() {
                p.release_call(&mut wakes);
            }
            if let Some(p) = self.kernel_permit.take() {
                p.release_call(&mut wakes);
            }
        }
        #[cfg(not(feature = "scheduling"))]
        {
            drop(self.scope_permit.take());
            drop(self.kernel_permit.take());
        }
        let (idle, retired) =
            crate::rules::release_call(&mut state.count).expect("owned admission");
        drop(state);
        if crate::rules::wake_after_return(idle, retired) {
            // Only retired generations enter wait_for_idle. If close races
            // this drop, it takes the same lock and also notifies waiters.
            gate.idle.notify_all();
            let state = generation.state.clone();
            let scope = generation.scope.clone();
            let pool = generation.task_pool.clone();
            drop(generation);
            wake_retirement_waiters(&state, &scope, &pool);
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
