// Compiled once by the dylib build driver. Do not expose the raw loader,
// process-local ABI entrypoints, or legacy text-plugin model in the prelude.
#[doc(hidden)]
pub use plugin_abi::export_services;
pub use plugin_abi::{
    Call, Concurrency, Ctx, Dependencies, EffectDisposer, Event, EventOptions, Execution, Fiber,
    FiberState, ListenerDisposer, ListenerOptions, MessageSubscription, Replication, Result,
    Scheduling, ScopeLabel, ServiceFuture, Setup, StartResult, event, events, serde, service,
};
pub use plugin_abi::{EffectGroup, EffectInfo, Registry};
pub use plugin_abi::{InstanceId, Mixin, ServicePolicy, Setting};
pub use plugin_abi::{PluginConfig, Update};
pub use plugin_abi::{Provision, ProvisionState};
pub use plugin_abi::{
    alarm::{Scheduled, Timer},
    view::Ticks,
};
// Generated code uses this path. Keep the loader ABI out of the author API.
#[doc(hidden)]
pub use plugin_abi::services;
pub use plugin_abi::services::Contract;
pub use plugin_abi::{
    Accessor, AccessorClient, Cleanup, LogLevel, LogRecord, Logger, Logging, Property, Writable,
    accessor,
};
pub use plugin_abi::{ChildReport, ChildSlot};
pub use plugin_abi::{Load, TaskContext, TaskScope, TaskScopeStatus, TaskSignal};
pub use services::Value;

pub mod routing {
    pub use super::infrastructure::{NodeSource, NodeSourceClient, NodeSourceExt, NodeSourceService};

    pub use plugin_abi::routing::{
        Candidate, Classified, ExecutionCertainty, Failure, FailureKind, InstanceId, NodeRecord,
        NodeSnapshot, RouteError, Snapshot, SnapshotCoverage, SnapshotObservation, TerminationReason,
    };
}
pub mod affinity {
    pub use plugin_abi::routing::affinity::*;
    pub use super::infrastructure::{BindingStore, BindingStoreClient, BindingStoreExt, BindingStoreService};
    pub use super::infrastructure::{BindingHandoff, BindingHandoffClient, BindingHandoffExt, BindingHandoffService};
    pub use super::infrastructure::{BindingRecovery, BindingRecoveryClient, BindingRecoveryExt, BindingRecoveryService};
}
