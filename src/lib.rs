#![forbid(unsafe_code)]
//! Type-checked service contracts and dependency plans for native components.

mod assembly;
mod availability;
#[cfg(feature = "transport")]
mod channel;
mod component_batch;
mod configuration;
mod context;
mod effect;
mod event;
mod exclusive;
mod inline_event;
mod interception;
mod message;
mod preparation_cancellation;
mod quota;
mod registry;
mod resource;
mod rules;
mod runtime;
#[cfg(feature = "scheduling")]
mod scheduling;
mod service;
mod task;
#[cfg(feature = "transport")]
pub mod transport;

pub use assembly::{
    AssemblyError, Catalog, Export, Import, Manifest, Plan, Service, ServiceBinding,
    ServiceConsumer, ServiceId, ServiceKey, ServiceReference, Suspension, SuspensionReason,
};
pub use availability::{AvailabilityError, AvailabilityObservation};
pub use component_batch::{ComponentBatch, UnregisterError};
pub use configuration::ComponentSelection;
pub use context::{Context, PluginControl, Setting, SettingError};
pub use effect::EffectDisposer;
#[cfg(all(feature = "ctx", feature = "scheduling"))]
#[doc(hidden)]
pub use effect::TaskEffect;
#[cfg(feature = "ctx")]
pub use effect::{EffectGroup, EffectInfo, PreparedEffects};
pub use event::{CommitEvent, EventBatch, EventCursor, EventError, EventWaitError, ScopeChange};
pub use exclusive::{ExclusiveResourceConflict, ExclusiveResourceFailure};
pub use inline_event::{EmitError, ListenerDisposer, ListenerOptions};
pub use interception::ServicePolicy;
pub use message::{
    ComponentEvents, LifecycleSubscription, Message, MessageBatch, MessageError,
    MessageSubscription, Topic, TopicContract, TopicId,
};
pub use preparation_cancellation::PreparationCancellation;
pub use quota::ScopeLimits;
pub use registry::{
    ComponentInstance, ComponentState, RegisteredService, RegistrySnapshot, ScopePhase,
    StaleRegistry,
};
#[cfg(feature = "scheduling")]
pub use runtime::ProviderSnapshot;
pub use runtime::{
    AssemblyCapacity, AssemblyPreview, CapacityBlocker, CapacityUsage, CleanupFailure, ClosedScope,
    CommitError, ComponentChange, Kernel, KernelBuilder, OpenScopeError, PendingRetirement,
    PrepareError, Prepared, ReapReport, ReconcileError, ReconcileReport, RestartReason,
    RetiredAssembly, RetirementWaitError, ScopeClosure, ScopeSnapshot, ScopeStatus, ScopeUsage,
    Target, TargetReport, TaskFailure, TaskInfo,
};
#[cfg(feature = "joint-scheduling")]
pub use scheduling::ExecutionLanes;
#[cfg(feature = "queue-metrics")]
pub use scheduling::QueueWait;
#[cfg(all(feature = "ctx", feature = "contract-metadata", feature = "scheduling"))]
#[doc(hidden)]
pub use scheduling::loan::InvocationScope;
#[cfg(feature = "scheduling")]
pub use scheduling::scope::{TaskScope, TaskScopeStatus, TaskSignal};
#[cfg(feature = "scheduling")]
pub use scheduling::{
    BlockingLimits, CallOptions, ChannelLimits, Concurrency, Execution, ExecutionLoad,
    ExecutionResources, Load, QueueLimits, Replication, RouteGrant, ScheduleError, Scheduling,
    ServiceSchedule, TaskCancelHandle, TaskReceipt,
};
#[cfg(feature = "scheduling")]
pub use service::FlowGrant;
#[cfg(all(feature = "ctx", feature = "scheduling"))]
pub use service::InvocationGrant;
#[doc(hidden)]
pub use service::ServiceContinuation;
#[cfg(all(feature = "ctx", feature = "scheduling"))]
#[doc(hidden)]
pub use service::dispatch::{Delivery, HookFrame};
#[cfg(all(feature = "scheduling", feature = "contract-metadata"))]
pub use service::local::LocalChannel;
#[cfg(feature = "ctx")]
pub use service::scoped::{
    Fiber, FiberState, PluginConfig, Provision, ProvisionState, ScopeLabel, Update,
};
#[cfg(all(feature = "ctx", feature = "scheduling", feature = "contract-metadata"))]
#[doc(hidden)]
pub use service::scoped::{InvocationEdits, InvocationLease};
#[cfg(feature = "ctx")]
#[doc(hidden)]
pub use service::scoped::{ReplacementBase, ReplacementView};
#[cfg(feature = "scheduling")]
#[doc(hidden)]
pub use service::{AsyncServiceContinuation, WrappedServiceOperation};
pub use service::{
    CallContext, CallError, ClientService, ComponentError, DependencyMember, ServiceFuture,
    ServiceHandle, ServiceOperation, ServiceProxy, StartContext, StartResult,
};
pub use task::{TaskCancellation, TaskContext};

/// A descriptor provided by a linked SDK. Only hosts that enable
/// contract metadata pay for its pointer in the local catalog.
#[cfg(feature = "contract-metadata")]
pub type CodecFactory = fn() -> &'static (dyn std::any::Any + Send + Sync);
