//! Opt-in admission. No async runtime or application semantics in the kernel.
use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod blocking;
#[cfg(feature = "joint-scheduling")]
mod joint;
mod levels;
#[cfg(all(feature = "ctx", feature = "contract-metadata"))]
pub(crate) mod loan;
mod receipt;
mod routing;
pub(crate) mod scope;
mod service;
mod timer;
mod waits;
pub(crate) use waits::WaitGraph;

pub(crate) use blocking::{BlockingPool, FiniteTask, Tracking};
#[cfg(feature = "joint-scheduling")]
pub use joint::ExecutionLanes;
pub(crate) use receipt::Signal;
pub use receipt::{TaskCancelHandle, TaskReceipt};
pub use routing::RouteGrant;
pub(crate) use service::{ChannelScope, Permit, ServicePool, WaitCharge};
pub(crate) use timer::Clock;
#[cfg(feature = "ctx")]
pub(crate) use timer::WaitTimer;

// A fixed local credit must be returned to its original stripe. Only
// adaptive credits need the timer evidence collected by the service poll.
#[derive(Default)]
enum Credit {
    #[default]
    Fixed,
    Local(u8),
    Adaptive,
}

// Borrowed from the stack of the admitting future. This is local scheduling
// state, never a field supplied on a wire or a transferable execution right.
#[derive(Default)]
pub(crate) struct DispatchSlot {
    borrowed: std::sync::atomic::AtomicBool,
    // Local evidence for the automatic controller, never an admission right.
    clock_waits: std::sync::atomic::AtomicUsize,
    // Only the first unambiguous finite wait may seed a cold probe.
    clock_micros: std::sync::atomic::AtomicU32,
    waitable: bool,
    credit: Credit,
    // Only resident adapters handing work to another executor use this.
    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
    pub(crate) external: service::External,
    // A nested continuation has its own re-entry guard, but consumes the
    // original permit. Sibling awaits must not inflate the blocked count.
    original: Option<std::num::NonZeroUsize>,
}

impl DispatchSlot {
    // A single finite wait reached its deadline. Subsequent waits
    // invalidate the observation.
    const CLOCK_FINISHED: u32 = u32::MAX - 1;

    fn new(policy: &ServiceSchedule) -> Self {
        Self {
            waitable: policy.waitable(),
            credit: if policy.automatic() {
                Credit::Adaptive
            } else {
                Credit::Fixed
            },
            ..Self::default()
        }
    }

    fn identity(&self) -> std::num::NonZeroUsize {
        self.original.unwrap_or_else(|| {
            std::num::NonZeroUsize::new(std::ptr::from_ref(self).addr()).unwrap()
        })
    }

    #[cfg(feature = "ctx")]
    pub(crate) fn continuation(parent: Option<&Self>) -> Self {
        Self {
            original: parent.map(Self::identity),
            #[cfg(feature = "contract-metadata")]
            external: parent.map(|p| p.external.loan()).unwrap_or_default(),
            waitable: parent.is_some_and(|p| p.waitable),
            ..Self::default()
        }
    }
}

impl std::ops::Deref for DispatchSlot {
    type Target = std::sync::atomic::AtomicBool;
    fn deref(&self) -> &Self::Target {
        &self.borrowed
    }
}

pub(crate) struct Caller<'a> {
    current: &'a crate::Context,
    token: Option<std::num::NonZeroUsize>,
    previous: Option<&'a Caller<'a>>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Request<'a> {
    // Borrowed host correlation. Never copied to background tasks or used
    // to grant admission. In-process-only builds need no extra storage.
    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
    pub(crate) envelope: Option<&'a (dyn std::any::Any + Send + Sync)>,
    pub(crate) scope: Option<&'a str>,
    pub(crate) options: CallOptions,
    pub(crate) slot: usize,
    // Borrowed only for the duration of a call. All derived contexts see
    // the same loan, including ones created by with_timeout/with_flow.
    pub(crate) inline: Option<&'a DispatchSlot>,
    pub(crate) callers: Option<&'a Caller<'a>>,
    // Local cancellation is borrowed from the calling task. It is never
    // serialized or accepted as a grant from another plugin or host.
    pub(crate) signal: Option<&'a Signal>,
}

impl<'a> Request<'a> {
    // Only the originating dispatch may continue a synchronous wrapper.
    // A derived request with a different route, group or deadline is a new call.
    pub(crate) fn same_dispatch(self, other: Self) -> bool {
        #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
        match (self.envelope, other.envelope) {
            (None, None) => {}
            (Some(a), Some(b)) if std::ptr::eq(a, b) => {}
            _ => return false,
        }
        #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
        if self.options.sent_at != other.options.sent_at {
            return false;
        }
        self.scope == other.scope
            && self.options.group == other.options.group
            && self.options.route == other.options.route
            && self.options.deadline == other.options.deadline
            && self.inline.map(std::ptr::from_ref) == other.inline.map(std::ptr::from_ref)
            && self.signal.map(std::ptr::from_ref) == other.signal.map(std::ptr::from_ref)
            && self.callers.map(std::ptr::from_ref) == other.callers.map(std::ptr::from_ref)
    }

    pub(crate) fn caller(self, current: &'a crate::Context) -> Option<Caller<'a>> {
        self.inline.map(|slot| Caller {
            current,
            token: slot.waitable.then(|| slot.identity()),
            previous: self.callers,
        })
    }
    pub(crate) fn through<'b>(self, frame: &'b Option<Caller<'b>>) -> Request<'b>
    where
        'a: 'b,
    {
        Request {
            callers: frame.as_ref().or(self.callers),
            ..self
        }
    }
    pub(crate) fn holds(self, owner: &crate::Context) -> bool {
        let mut caller = self.callers;
        while let Some(c) = caller {
            if c.current.same_instance(owner) {
                return true;
            }
            caller = c.previous;
        }
        false
    }

    #[inline]
    pub(crate) fn enter<'b>(mut self, permit: Option<&'b Permit<'_>>) -> Request<'b>
    where
        'a: 'b,
    {
        // A payload belongs to one hop. A new call may keep the original
        // deadline and routing grants, but must meter its own arguments.
        self.options.bytes = 0;
        #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
        {
            self.options.sent_at = None;
        }
        self.options.inside_route |= permit.is_some_and(|p| p.key.is_some());
        #[cfg(feature = "joint-scheduling")]
        if permit.is_some_and(|p| p.joint()) {
            self.options.inside_joint = true;
        }
        Request {
            slot: permit.map_or(0, |p| p.slot),
            inline: permit.map(|p| &p.inline),
            ..self
        }
    }
}

/// Waiting limits are separate from execution limits. Bytes are the size of
/// the declared payload, not an estimate of arbitrary captured heap objects.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct QueueLimits {
    capacity: usize,
    bytes: usize,
}

impl QueueLimits {
    pub const NONE: Self = Self {
        capacity: 0,
        bytes: 0,
    };

    pub fn new(capacity: usize, bytes: usize) -> Result<Self, ScheduleError> {
        if (capacity == 0) != (bytes == 0) {
            return Err(ScheduleError::InvalidConfiguration);
        }
        Ok(Self { capacity, bytes })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct SenderLimits {
    capacity: Option<usize>,
    bytes: Option<usize>,
}

impl SenderLimits {
    // A native declaration may itself carry an already resolved schedule.
    fn tighten(self, host: Self) -> Self {
        let bound = |a, b| match (a, b) {
            (Some(a), Some(b)) => Some(crate::rules::channel_bound(a, b)),
            (a, b) => a.or(b),
        };
        Self {
            capacity: bound(self.capacity, host.capacity),
            bytes: bound(self.bytes, host.bytes),
        }
    }
}

/// Host budget for a provider's request channel. A channel has no worker thread.
/// Typed async entries can share available slots without a plugin override.
#[derive(Clone, Copy, Debug)]
pub struct ChannelLimits {
    max_in_flight: NonZeroUsize,
    queue: QueueLimits,
    senders: SenderLimits,
    replicas: Option<(NonZeroUsize, NonZeroUsize)>,
    timeout: Option<Duration>,
    adaptive: bool,
}

impl ChannelLimits {
    pub fn new(max_in_flight: NonZeroUsize, queue: QueueLimits) -> Self {
        Self {
            max_in_flight,
            queue,
            replicas: None,
            senders: SenderLimits::default(),
            timeout: None,
            adaptive: false,
        }
    }

    /// Limit simultaneous callers suspended outside the receiver buffer
    /// for this provider, including callers parked on a scope or kernel
    /// quota. Each bound is optional. A zero count disables these waits.
    /// Bytes charge the declared payload only. Excess calls get QueueFull.
    pub fn with_sender_limits(mut self, capacity: Option<usize>, bytes: Option<usize>) -> Self {
        self.senders = SenderLimits { capacity, bytes };
        self
    }

    /// Let a reentrant async singleton grow from CPU width up to the
    /// explicit max_in_flight. This may renew a cold trial beyond 256 CPU
    /// groups. Use the real downstream capacity, including any shared limit.
    /// Other channel budgets are unchanged. This does not create replicas.
    pub fn with_adaptive_admission(mut self) -> Result<Self, ScheduleError> {
        if self.replicas.is_some_and(|(_, max)| max.get() != 1) {
            return Err(ScheduleError::InvalidConfiguration);
        }
        self.adaptive = true;
        Ok(self)
    }

    /// The minimum is the initial number of handlers. The host may resize
    /// a factory-backed provider within these bounds.
    pub fn with_replicas(
        mut self,
        min: NonZeroUsize,
        max: NonZeroUsize,
    ) -> Result<Self, ScheduleError> {
        if min > max || (self.adaptive && max.get() != 1) {
            return Err(ScheduleError::InvalidConfiguration);
        }
        self.replicas = Some((min, max));
        Ok(self)
    }

    /// Limit total time in this channel, including time spent waiting.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    fn resolve(self, explicit: Option<ServiceSchedule>) -> ServiceSchedule {
        use crate::rules::channel_bound;
        let Some(mut policy) = explicit else {
            return ServiceSchedule {
                queue: self.queue,
                timeout: self.timeout,
                senders: self.senders,
                ..ServiceSchedule::default()
            };
        };
        policy.window = WindowPolicy::Fixed;
        policy.max_in_flight = channel_bound(policy.max_in_flight, self.max_in_flight.get());
        policy.queue.capacity = channel_bound(policy.queue.capacity, self.queue.capacity);
        policy.queue.bytes = channel_bound(policy.queue.bytes, self.queue.bytes);
        policy.senders = policy.senders.tighten(self.senders);
        if let Some(limit) = self.timeout {
            policy.timeout = Some(policy.timeout.map_or(limit, |t| t.min(limit)));
        }
        policy
    }
}

/// Resolve at activation, not just when the builder first registers a plugin.
/// The same policy therefore covers later batches and replacement activations.
#[derive(Default)]
pub(crate) struct Channels {
    pub(crate) require_channel: bool,
    pub(crate) backpressure: Option<bool>,
    #[cfg(feature = "joint-scheduling")]
    placements: BTreeMap<&'static str, joint::Placement>,
    pub(crate) default: Option<ChannelLimits>,
    pub(crate) providers: BTreeMap<&'static str, ChannelLimits>,
}

impl Channels {
    pub(crate) fn bind(
        &self,
        mut manifest: crate::Manifest,
    ) -> Result<crate::Manifest, ScheduleError> {
        let limits = self.providers.get(manifest.id).copied().or(self.default);
        #[cfg(feature = "ctx")]
        let sdk = manifest.dynamic_lookups;
        #[cfg(not(feature = "ctx"))]
        let sdk = false;
        let capabilities = if self.require_channel {
            manifest.scheduling_declaration()
        } else {
            manifest.scheduling
        };
        if let Some(capabilities) = capabilities {
            if manifest.schedule.is_some() {
                return Err(ScheduleError::InvalidConfiguration);
            }
            manifest.schedule = Some(capabilities.resolve(limits)?);
        } else if sdk || !manifest.exports.is_empty() || !manifest.observes.is_empty() {
            if let Some(limits) = limits {
                if limits
                    .replicas
                    .is_some_and(|(min, max)| min.get() != 1 || max.get() != 1)
                {
                    return Err(ScheduleError::InvalidConfiguration);
                }
                manifest.schedule = Some(limits.resolve(manifest.schedule));
            } else if self.require_channel {
                manifest.schedule.get_or_insert_default();
            }
        }
        if let Some(policy) = &mut manifest.schedule {
            // Preserve explicit low-level try-admission for unmanaged hosts.
            // SDK registrations, including live installs, always use the host policy.
            policy.backpressure = self.backpressure.unwrap_or(self.require_channel);
            if !policy.backpressure {
                policy.window = WindowPolicy::Fixed;
            }
        }
        Ok(manifest)
    }
}

/// Shared waiting budget for finite jobs. Blocking workers are lazy.
#[derive(Clone, Copy, Debug)]
pub struct BlockingLimits {
    workers: NonZeroUsize,
    workers_per_provider: Option<NonZeroUsize>,
    async_limit: Option<NonZeroUsize>,
    queue: QueueLimits,
    timeout: Option<Duration>,
}

impl BlockingLimits {
    pub fn new(workers: NonZeroUsize, queue: QueueLimits) -> Self {
        Self {
            workers,
            workers_per_provider: None,
            async_limit: None,
            queue,
            timeout: None,
        }
    }

    /// Limit blocking jobs per (provider scope, component), across caller
    /// scopes, flow groups and overlapping revisions. By default one provider
    /// may use the whole pool. This cap never reserves or lends idle slots.
    pub fn with_workers_per_provider(mut self, limit: NonZeroUsize) -> Result<Self, ScheduleError> {
        if limit > self.workers {
            return Err(ScheduleError::InvalidConfiguration);
        }
        self.workers_per_provider = Some(limit);
        Ok(self)
    }

    /// Allow finite futures on the host executor. This limits active jobs,
    /// never creates threads and shares queue count, bytes, time and quotas
    /// with blocking jobs. Requires KernelBuilder::async_task_executor.
    pub fn with_async_concurrency(mut self, limit: NonZeroUsize) -> Self {
        self.async_limit = Some(limit);
        self
    }

    /// Include time waiting in the queue. Running code stops cooperatively.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// Safe concurrent borrows of one handler, declared by the provider.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Concurrency {
    #[default]
    Single,
    Limited(NonZeroUsize),
    Unlimited,
}

/// The provider declares whether replicas are interchangeable or own state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Replication {
    #[default]
    Singleton,
    Stateless,
    /// One handler per live routing key, one active call per key. Different
    /// keys may share a handler subject to its independent concurrency limit.
    Keyed,
}

/// A capability declaration. It never grants execution capacity on its own.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Scheduling {
    pub concurrency: Concurrency,
    pub replication: Replication,
    pub execution: Execution,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Execution {
    #[default]
    Local,
    Async,
    Cpu,
    Blocking,
}
impl Scheduling {
    /// Explicitly serialize an asynchronous service without changing its
    /// executor, moving it to another thread, or replacing it with a queue.
    pub const SINGLE: Self = Self {
        concurrency: Concurrency::Single,
        execution: Execution::Async,
        replication: Replication::Singleton,
    };

    pub fn validate(self) -> Result<(), ScheduleError> {
        if (self.execution == Execution::Local && self.concurrency != Concurrency::Single)
            || matches!(self.concurrency,Concurrency::Limited(n) if u32::try_from(n.get()).is_err())
        {
            return Err(ScheduleError::InvalidConfiguration);
        }
        Ok(())
    }

    /// Merge only at the receiving boundary. The budget is never exported
    /// to plugin.json and cannot grant additional per-object parallelism.
    pub fn resolve(self, limits: Option<ChannelLimits>) -> Result<ServiceSchedule, ScheduleError> {
        self.validate()?;
        if matches!(self.execution, Execution::Cpu | Execution::Blocking) {
            return Err(ScheduleError::Unsupported);
        }
        // Read CPU affinity only at activation, and only for dynamic
        // windows. A fixed product limit never needs this probe.
        let cpu = || match self.concurrency {
            Concurrency::Single => NonZeroUsize::MIN,
            _ => std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
        };
        let unbudgeted = limits.is_none();
        let limits = limits.unwrap_or_else(|| ChannelLimits::new(cpu(), QueueLimits::NONE));
        if limits.adaptive && self.replication != Replication::Singleton {
            return Err(ScheduleError::InvalidConfiguration);
        }
        let (min, max) = limits
            .replicas
            .unwrap_or((NonZeroUsize::MIN, NonZeroUsize::MIN));
        let mut policy = ServiceSchedule::new(
            self.concurrency,
            self.replication,
            min,
            limits.max_in_flight,
            limits.queue,
        )?;
        policy.timeout = limits.timeout;
        policy.senders = limits.senders;
        if self.replication == Replication::Singleton && self.execution == Execution::Async {
            if limits.adaptive {
                policy.per_replica =
                    crate::rules::channel_bound(policy.per_replica, limits.max_in_flight.get());
                policy.max_in_flight = cpu().get().min(policy.per_replica);
                if policy.per_replica > policy.max_in_flight {
                    policy.window = WindowPolicy::Bounded;
                }
            } else if unbudgeted {
                if self.concurrency == Concurrency::Unlimited {
                    policy.per_replica = usize::MAX;
                }
                if policy.per_replica > policy.max_in_flight {
                    policy.window = WindowPolicy::Automatic;
                }
            }
        }
        if min != max {
            policy = policy.with_replica_range(min, max)?;
        }
        Ok(policy)
    }
}

// Only a host-approved adaptive limit may renew a saturated cold trial.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WindowPolicy {
    Fixed,
    Automatic,
    Bounded,
}

/// The provider's declaration combined with a host-approved execution budget.
/// One budget covers all exports and inherited routes to this activation.
#[derive(Clone, Copy, Debug)]
pub struct ServiceSchedule {
    per_replica: usize,
    replicas: usize,
    pub(crate) replication: Replication,
    min: usize,
    max: usize,
    max_in_flight: usize,
    queue: QueueLimits,
    senders: SenderLimits,
    pub(crate) timeout: Option<Duration>,
    backpressure: bool,
    window: WindowPolicy,
}

impl ServiceSchedule {
    fn automatic(&self) -> bool {
        self.window != WindowPolicy::Fixed
    }

    fn waitable(&self) -> bool {
        self.backpressure || self.queue.capacity != 0
    }

    pub fn new(
        concurrency: Concurrency,
        replication: Replication,
        replicas: NonZeroUsize,
        max_in_flight: NonZeroUsize,
        queue: QueueLimits,
    ) -> Result<Self, ScheduleError> {
        if replication == Replication::Singleton && replicas.get() != 1 {
            return Err(ScheduleError::InvalidConfiguration);
        }
        let per_replica = match concurrency {
            Concurrency::Single => 1,
            Concurrency::Limited(n) => n.get(),
            Concurrency::Unlimited => max_in_flight.get(),
        };
        Ok(Self {
            per_replica,
            replicas: replicas.get(),
            replication,
            min: replicas.get(),
            max: replicas.get(),
            max_in_flight: max_in_flight.get(),
            queue,
            senders: SenderLimits::default(),
            timeout: None,
            backpressure: false,
            window: WindowPolicy::Fixed,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn replicas(&self) -> usize {
        self.replicas
    }

    /// Whether sender backpressure is enabled. Each suspension still needs
    /// room under `sender_limits`. A zero count allows no such suspension.
    pub fn waits_on_full(&self) -> bool {
        self.backpressure
    }

    /// Queue capacity and charged bytes after the product budget is applied.
    pub fn queue_limits(&self) -> (usize, usize) {
        (self.queue.capacity, self.queue.bytes)
    }

    /// Optional count and payload limits shared by backpressured senders
    /// and callers waiting for a shared quota. Never enables backpressure.
    pub fn sender_limits(&self) -> (Option<usize>, Option<usize>) {
        (self.senders.capacity, self.senders.bytes)
    }

    /// Maximum duration including time spent waiting for a permit.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Whether the admission window may grow and contract within its ceiling.
    pub fn adaptive_admission(&self) -> bool {
        self.automatic()
    }

    /// Policy ceiling after both host and provider constraints, including
    /// authorized replica growth. Returns `usize::MAX` for an unbounded policy.
    /// Memory pressure and probe limits can keep the live window below this.
    pub fn concurrency_ceiling(&self) -> usize {
        // Dynamic windows are async singletons. resolve() folds the approved
        // limit into per_replica and seeds max_in_flight with the CPU width.
        if self.automatic() {
            self.per_replica
        } else {
            self.per_replica
                .saturating_mul(self.max)
                .min(self.max_in_flight)
        }
    }

    /// An automatic singleton without either a host or provider cap. An
    /// explicitly approved limit of `usize::MAX` is still a configured limit.
    pub fn unbounded_admission(&self) -> bool {
        self.window == WindowPolicy::Automatic && self.per_replica == usize::MAX
    }

    /// Maximum number of simultaneous handlers at initial activation.
    /// The current count can change when a host adjusts a replica pool.
    pub fn initial_concurrency(&self) -> NonZeroUsize {
        NonZeroUsize::new(
            self.per_replica
                .saturating_mul(self.replicas)
                .min(self.max_in_flight),
        )
        .expect("handler counts and host limit are non-zero")
    }

    /// Opt in to host-directed resizing. Fixed schedules cannot be changed.
    pub fn with_replica_range(
        mut self,
        min: NonZeroUsize,
        max: NonZeroUsize,
    ) -> Result<Self, ScheduleError> {
        if self.replication == Replication::Singleton
            || !(min.get()..=max.get()).contains(&self.replicas)
        {
            return Err(ScheduleError::InvalidConfiguration);
        }
        self.min = min.get();
        self.max = max.get();
        Ok(self)
    }

    pub(crate) fn elastic(self) -> bool {
        self.min != self.max
    }
}

impl Default for ServiceSchedule {
    fn default() -> Self {
        Self {
            per_replica: 1,
            replicas: 1,
            min: 1,
            max: 1,
            replication: Replication::Singleton,
            max_in_flight: 1,
            queue: QueueLimits::NONE,
            senders: SenderLimits::default(),
            timeout: None,
            backpressure: false,
            window: WindowPolicy::Fixed,
        }
    }
}

impl crate::Manifest {
    /// Describe one handler. Host budgets are supplied separately.
    pub fn scheduling(mut self, capabilities: Scheduling) -> Self {
        self.scheduling = Some(capabilities);
        self
    }
    /// Effective portable capability. Resolve from the complete declaration
    /// so export order, names and later-added listeners cannot change a
    /// previously cached decision. A native schedule always takes precedence.
    pub fn scheduling_declaration(&self) -> Option<Scheduling> {
        self.scheduling.or_else(|| {
            // Inspect receiving contracts once at assembly. Publishing and
            // lifecycle history subscriptions do not introduce handlers.
            let mut classified = true;
            let mut has_async = false;
            for kind in self
                .exports
                .iter()
                .map(crate::Export::async_methods)
                .chain(self.observes.iter().map(|topic| topic.async_listener))
            {
                match kind {
                    Some(v) => has_async |= v,
                    None => classified = false,
                }
            }
            crate::rules::infer_async_policy(self.schedule.is_some(), classified, has_async)
                .then_some(Scheduling {
                    concurrency: Concurrency::Unlimited,
                    ..Scheduling::SINGLE
                })
        })
    }
    /// Declare a provider's handler policy. Host channel limits may tighten it.
    /// A host built with KernelBuilder::with_service_channels also bounds
    /// providers that make no explicit declaration.
    pub fn scheduled(mut self, policy: ServiceSchedule) -> Self {
        self.schedule = Some(policy);
        self
    }

    pub fn service_schedule(&self) -> Option<ServiceSchedule> {
        self.schedule
    }
}

/// Only the host can select a group at the entry point. Children inherit it.
#[derive(Clone, Copy, Debug, Default)]
pub struct CallOptions {
    pub(crate) group: u64,
    pub(crate) bytes: usize,
    pub(crate) deadline: Option<Instant>,
    pub(crate) route: Option<NonZeroU64>,
    // Only a trusted, same-process transport may carry a monotonic instant.
    // Consumed on the next hop, never serialized or used to extend a deadline.
    #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
    pub(crate) sent_at: Option<Instant>,
    inside_route: bool,
    #[cfg(feature = "joint-scheduling")]
    inside_joint: bool,
}

impl CallOptions {
    /// Carry a host-owned affinity key separately from the fairness group.
    /// Keep the grant alive while new requests may be submitted. Copying
    /// these options does not keep the key or the provider alive.
    pub fn with_route(mut self, route: &RouteGrant) -> Self {
        self.route = Some(route.id());
        self
    }

    pub fn with_flow(mut self, group: u64) -> Self {
        self.group = group;
        self
    }

    /// Preserve a stricter inbound charge when a local contract knows only a lower bound.
    pub fn at_least_bytes(mut self, bytes: usize) -> Self {
        self.bytes = self.bytes.max(bytes);
        self
    }

    pub fn with_payload_bytes(mut self, bytes: usize) -> Self {
        self.bytes = bytes;
        self
    }

    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(
            self.deadline
                .map_or(deadline, |upstream| upstream.min(deadline)),
        );
        self
    }

    #[inline]
    pub(crate) fn bounded(self, timeout: Option<Duration>) -> Self {
        let Some(duration) = timeout else { return self };
        let now = Instant::now();
        #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
        let now = self.sent_at.map_or(now, |sent| sent.min(now));
        now.checked_add(duration)
            .map_or(self, |deadline| self.with_deadline(deadline))
    }

    #[inline]
    pub(crate) fn expired(self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScheduleError {
    PermissionDenied,
    RouteRequired,
    WouldDeadlock,
    FactoryFailed,
    InvalidConfiguration,
    Unsupported,
    Busy,
    QueueFull,
    DeadlineExceeded,
    Cancelled,
    ExecutorUnavailable,
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PermissionDenied => "permission_denied",
            Self::RouteRequired => "route_required",
            Self::WouldDeadlock => "would_deadlock",
            Self::FactoryFailed => "replica_factory_failed",
            Self::InvalidConfiguration => "invalid_configuration",
            Self::Unsupported => "unsupported",
            Self::Busy => "busy",
            Self::QueueFull => "queue_full",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::Cancelled => "cancelled",
            Self::ExecutorUnavailable => "executor_unavailable",
        })
    }
}

impl std::error::Error for ScheduleError {}

/// Snapshot of the one finite job queue and its two execution paths. Active
/// futures may be waiting for I/O. Their number is not a thread count.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExecutionLoad {
    pub total: Load,
    pub active_async: usize,
    pub queued_async: usize,
    pub queued_blocking: usize,
    pub active_blocking: usize,
    pub peak_async: usize,
    pub peak_blocking: usize,
    pub blocking_threads: usize,
}

/// Host-side view taken under one finite-job queue lock. Byte counts
/// measure the charged waiting payload, not heap allocations or I/O buffers.
/// Both classes share the same count and byte limits. A zero async limit
/// means the host has not enabled managed finite futures.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct ExecutionResources {
    pub load: ExecutionLoad,
    pub queued_async_bytes: usize,
    pub queued_blocking_bytes: usize,
    pub async_limit: usize,
    pub blocking_limit: usize,
    /// Optional tighter bound within the shared blocking pool.
    pub blocking_workers_per_provider: Option<NonZeroUsize>,
    pub queue_capacity: usize,
    pub queue_bytes: usize,
}

/// Service-queue waits completed by handing a reservation to a waiter.
/// Counts buffered and backpressured senders. Excludes time waiting on a
/// separate host/scope quota, immediate calls and withdrawals before grant.
/// A handoff is counted even if the caller later drops the reservation.
#[cfg(feature = "queue-metrics")]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct QueueWait {
    pub handoffs: u64,
    pub total: Duration,
    pub longest: Duration,
}

#[cfg(feature = "queue-metrics")]
impl QueueWait {
    fn observe(&mut self, elapsed: Duration) {
        self.handoffs = self.handoffs.saturating_add(1);
        self.total = self.total.saturating_add(elapsed);
        self.longest = self.longest.max(elapsed);
    }
}

/// Simultaneous reservations and monotonic counters for one pool. A
/// reservation handed to a woken future counts against the execution limit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Load {
    pub ready_replicas: usize,
    pub draining_replicas: usize,
    pub running: usize,
    pub queued: usize,
    pub queued_bytes: usize,
    /// Senders awaiting handoff outside the provider's buffer. The
    /// request stays in the calling future until its reservation is ready.
    pub backpressured: usize,
    pub peak_backpressured: usize,
    /// Top-level calls parked on a scope or host quota, without a service permit.
    pub waiting_for_quota: usize,
    /// Current admission window. A decrease never interrupts active calls.
    pub concurrency_limit: usize,
    pub peak_running: usize,
    pub peak_queued: usize,
    pub peak_queued_bytes: usize,
    pub admitted: u64,
    pub rejected: u64,
    pub cancelled: u64,
    pub expired: u64,
}

impl Load {
    /// All pending reservations in the same fair order. Excludes shared
    /// quota subscriptions. Only queued messages consume the buffer budget.
    pub fn pending(&self) -> usize {
        self.queued + self.backpressured
    }

    fn acquire(&mut self) {
        self.running += 1;
        self.admitted = self.admitted.saturating_add(1);
        self.peak_running = self.peak_running.max(self.running);
    }

    fn enqueue(&mut self, limits: QueueLimits, bytes: usize) -> Result<(), ScheduleError> {
        self.enqueue_with(limits, bytes, false, |_| Ok(()))
            .map(|_| ())
    }

    // Check capacity before registering a nested wait. An error updates
    // rejection statistics only, never the count, bytes or high water mark.
    fn enqueue_with<T>(
        &mut self,
        limits: QueueLimits,
        bytes: usize,
        backpressure: bool,
        register: impl FnOnce(bool) -> Result<T, ScheduleError>,
    ) -> Result<(T, bool), ScheduleError> {
        let reservation = crate::rules::enqueue(
            self.queued,
            limits.capacity,
            self.queued_bytes,
            bytes,
            limits.bytes,
        );
        if reservation.is_none() && !backpressure {
            self.rejected = self.rejected.saturating_add(1);
            return Err(if limits.capacity == 0 {
                ScheduleError::Busy
            } else {
                ScheduleError::QueueFull
            });
        };
        let ticket = register(reservation.is_none()).inspect_err(|_| {
            self.rejected = self.rejected.saturating_add(1);
        })?;
        let Some((count, charged)) = reservation else {
            self.backpressured += 1;
            self.peak_backpressured = self.peak_backpressured.max(self.backpressured);
            return Ok((ticket, true));
        };
        self.queued = count;
        self.queued_bytes = charged;
        self.peak_queued = self.peak_queued.max(self.queued);
        self.peak_queued_bytes = self.peak_queued_bytes.max(self.queued_bytes);
        Ok((ticket, false))
    }

    fn dequeue(&mut self, bytes: usize) {
        self.queued -= 1;
        self.queued_bytes -= bytes;
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Flow {
    pub(crate) scope: Arc<str>,
    pub(crate) source: &'static str,
    pub(crate) group: u64,
}
