//! Resolve the two S3 scheduling sections at the host, once per activation.
//! A replica-capable host uses a distinct resolver. A single-handler endpoint
//! cannot silently advertise copies of the same object as separate replicas.
use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use aios_kernel::{
    ChannelLimits, Concurrency, QueueLimits, Replication, ScheduleError, Scheduling,
    ServiceSchedule,
};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Access {
    #[default]
    Single,
    Limited(NonZeroU32),
    Unlimited,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Copies {
    #[default]
    Singleton,
    Stateless,
    Keyed,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Execution {
    #[default]
    Local,
    Async,
    Cpu,
    Blocking,
}

/// Optional scheduling section of a plugin manifest, never a grant.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginScheduling {
    concurrency: Access,
    replication: Copies,
    execution: Execution,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    min: NonZeroU32,
    max: NonZeroU32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scaling {
    Fixed,
    Adaptive,
    Custom,
}

/// Product policy for one provider. Read separately from plugin metadata.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProductScheduling {
    max_in_flight: NonZeroU32,
    queue_capacity: u32,
    queue_bytes: u32,
    timeout_ms: NonZeroU32,
    replicas: Range,
    scaling: Scaling,
    policy: Option<String>,
}

fn positive(value: NonZeroU32) -> NonZeroUsize {
    NonZeroUsize::new(value.get() as usize).expect("u32 fits supported hosts")
}

// Adapters select the mount type. Rust and DSH use the same kernel resolver
// for the declaration, replica count, deadline, capacity and queue limits.
impl From<PluginScheduling> for Scheduling {
    fn from(plugin: PluginScheduling) -> Self {
        Self {
            concurrency: match plugin.concurrency {
                Access::Single => Concurrency::Single,
                Access::Limited(count) => Concurrency::Limited(positive(count)),
                Access::Unlimited => Concurrency::Unlimited,
            },
            replication: match plugin.replication {
                Copies::Singleton => Replication::Singleton,
                Copies::Stateless => Replication::Stateless,
                Copies::Keyed => Replication::Keyed,
            },
            execution: match plugin.execution {
                Execution::Local => aios_kernel::Execution::Local,
                Execution::Async => aios_kernel::Execution::Async,
                Execution::Cpu => aios_kernel::Execution::Cpu,
                Execution::Blocking => aios_kernel::Execution::Blocking,
            },
        }
    }
}

impl ProductScheduling {
    fn fixed_limits(&self) -> Result<ChannelLimits, ScheduleError> {
        if matches!(self.scaling, Scaling::Custom) != self.policy.is_some() {
            return Err(ScheduleError::InvalidConfiguration);
        }
        if !matches!(self.scaling, Scaling::Fixed) {
            return Err(ScheduleError::Unsupported);
        }
        if self.replicas.min != self.replicas.max {
            return Err(ScheduleError::InvalidConfiguration);
        }
        ChannelLimits::new(
            positive(self.max_in_flight),
            QueueLimits::new(self.queue_capacity as usize, self.queue_bytes as usize)?,
        )
        .with_timeout(Duration::from_millis(u64::from(self.timeout_ms.get())))
        .with_replicas(positive(self.replicas.min), positive(self.replicas.max))
    }
}

/// Host-approved settings for a single local or async handler.
/// An undeclared instance is serial. Reentrant instances start at the available
/// parallelism unless a product budget overrides it. Managed senders may wait
/// without an allocated message buffer.
#[derive(Clone, Copy, Debug)]
pub struct SingleInstanceChannel {
    schedule: ServiceSchedule,
    limit: NonZeroUsize,
}

impl SingleInstanceChannel {
    pub fn resolve(
        plugin: PluginScheduling,
        product: Option<&ProductScheduling>,
    ) -> Result<Self, ScheduleError> {
        use ScheduleError::{InvalidConfiguration, Unsupported};

        let declaration = Scheduling::from(plugin);
        declaration.validate()?;
        if declaration.replication != Replication::Singleton {
            return Err(Unsupported);
        }
        if product.is_some_and(|p| p.replicas.min.get() != 1 || p.replicas.max.get() != 1) {
            return Err(InvalidConfiguration);
        }
        let schedule =
            declaration.resolve(product.map(ProductScheduling::fixed_limits).transpose()?)?;
        Ok(Self {
            limit: schedule.initial_concurrency(),
            schedule,
        })
    }

    pub fn schedule(self) -> ServiceSchedule {
        self.schedule
    }

    /// Also the ceiling for this target on a shared worker connection.
    pub fn limit(self) -> NonZeroUsize {
        self.limit
    }
}

/// For hosts that can construct and address a real handler for each slot.
/// Fixed counts only. The controller for changing an external pool must also
/// coordinate mount, drain and release and is not implied by the policy.
#[derive(Clone, Copy, Debug)]
pub struct ReplicaChannel(ServiceSchedule);

impl ReplicaChannel {
    pub fn resolve(
        plugin: PluginScheduling,
        product: &ProductScheduling,
    ) -> Result<Self, ScheduleError> {
        use ScheduleError::Unsupported;
        let declaration = Scheduling::from(plugin);
        if declaration.replication == Replication::Singleton {
            return Err(Unsupported);
        }
        Ok(Self(declaration.resolve(Some(product.fixed_limits()?))?))
    }

    pub fn schedule(self) -> ServiceSchedule {
        self.0
    }
}
