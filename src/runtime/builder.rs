//! Initial registration, immutable host limits and runtime construction.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Condvar, Mutex, RwLock};
#[cfg(all(feature = "scheduling", feature = "ctx"))]
use std::time::Instant;

use super::{Kernel, KernelBuilder, Runtime, State};

#[cfg(feature = "scheduling")]
use crate::ComponentBatch;
#[cfg(feature = "ctx")]
use crate::Service;
use crate::exclusive::ExclusiveResources;
use crate::quota::Quota;
use crate::{AssemblyError, Manifest, ServiceFuture, StartContext, StartResult};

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

    /// Run automatic cleanup polls outside the thread which notified them.
    /// The host must run or drop each job, including during shutdown. Dropping a
    /// queued job runs it inline. Explicit collection stays on the caller.
    #[doc(hidden)]
    pub fn reaper_executor(
        &mut self,
        dispatch: impl Fn(Box<dyn FnOnce() + Send>) + Send + Sync + 'static,
    ) -> &mut Self {
        self.reaper_executor = Some(Arc::new(dispatch));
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
                    reaper_executor: self.reaper_executor,
                    call_quota: self.kernel_call_limit.map(Quota::new),
                    scopes: BTreeMap::new(),
                    preparing: 0,
                    events_changed: Arc::new(Condvar::new()),
                })),
            }),
        }
    }
}
