//! S3 scheduling JSON. The plugin and product documents remain independent.
//! Runtime allocation always goes through the kernel's existing service pool.
use crate::{Concurrency, Execution, Replication, ScheduleError, Scheduling};
use kernel::{ChannelLimits, QueueLimits};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    num::{NonZeroU32, NonZeroUsize},
    time::Duration,
};

fn positive(n: NonZeroU32) -> NonZeroUsize {
    NonZeroUsize::new(n.get() as usize).expect("u32 fits a supported target")
}
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Access {
    #[default]
    Single,
    Limited(NonZeroU32),
    Unlimited,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Copies {
    #[default]
    Singleton,
    Stateless,
    Keyed,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Local,
    Async,
    Cpu,
    Blocking,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Plugin {
    concurrency: Access,
    replication: Copies,
    execution: Mode,
}

pub(crate) fn write_plugin(p: Scheduling) -> Result<Value, ScheduleError> {
    p.validate()?;
    let concurrency = match p.concurrency {
        Concurrency::Single => json!("single"),
        Concurrency::Limited(n) => json!({"limited":n.get()}),
        Concurrency::Unlimited => json!("unlimited"),
    };
    let replication = match p.replication {
        Replication::Singleton => "singleton",
        Replication::Stateless => "stateless",
        Replication::Keyed => "keyed",
    };
    let execution = match p.execution {
        Execution::Local => "local",
        Execution::Async => "async",
        Execution::Cpu => "cpu",
        Execution::Blocking => "blocking",
    };
    Ok(json!({"concurrency":concurrency,"replication":replication,"execution":execution}))
}

/// Parse a portable scheduling object without the Rust method types.
/// Typed SDK providers with async work export their inferred policy. For untyped
/// external metadata with no policy, keep the conservative serial fallback.
pub fn plugin(value: Option<&Value>) -> Result<Scheduling, ScheduleError> {
    let Some(v) = value else {
        return Ok(Scheduling::default());
    };
    let bad = ScheduleError::InvalidConfiguration;
    if !v.is_object() {
        return Err(bad);
    }
    if let Some(c) = v.get("concurrency")
        && !(c.is_string() || c.get("limited").is_some())
    {
        return Err(bad);
    }
    for field in ["replication", "execution"] {
        if v.get(field).is_some_and(|k| !k.is_string()) {
            return Err(bad);
        }
    }
    let p: Plugin = serde_json::from_value(v.clone()).map_err(|_| bad)?;
    let policy = Scheduling {
        concurrency: match p.concurrency {
            Access::Single => Concurrency::Single,
            Access::Limited(n) => Concurrency::Limited(positive(n)),
            Access::Unlimited => Concurrency::Unlimited,
        },
        replication: match p.replication {
            Copies::Singleton => Replication::Singleton,
            Copies::Stateless => Replication::Stateless,
            Copies::Keyed => Replication::Keyed,
        },
        execution: match p.execution {
            Mode::Local => Execution::Local,
            Mode::Async => Execution::Async,
            Mode::Cpu => Execution::Cpu,
            Mode::Blocking => Execution::Blocking,
        },
    };
    policy.validate()?;
    Ok(policy)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    min: NonZeroU32,
    max: NonZeroU32,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Product {
    max_in_flight: NonZeroU32,
    queue_capacity: u32,
    queue_bytes: u32,
    sender_capacity: Option<u32>,
    sender_bytes: Option<u32>,
    timeout_ms: NonZeroU32,
    replicas: Range,
    scaling: String,
    policy: Option<String>,
}
/// Parse just the trusted product's scheduling section. Adaptive grants an
/// allowed range; the product controller still decides when to resize.
pub fn product(v: &Value) -> Result<ChannelLimits, ScheduleError> {
    let bad = ScheduleError::InvalidConfiguration;
    if !v.is_object()
        || !v.get("replicas").is_some_and(Value::is_object)
        || v.get("policy").is_some_and(|p| !p.is_string())
        || v.get("senderCapacity").is_some_and(Value::is_null)
        || v.get("senderBytes").is_some_and(Value::is_null)
    {
        return Err(bad);
    }
    let p: Product = serde_json::from_value(v.clone()).map_err(|_| bad)?;
    if p.replicas.min > p.replicas.max || ((p.scaling == "custom") != p.policy.is_some()) {
        return Err(bad);
    }
    match p.scaling.as_str() {
        "fixed" if p.replicas.min != p.replicas.max => return Err(bad),
        "fixed" | "adaptive" => {}
        "custom" => return Err(ScheduleError::Unsupported),
        _ => return Err(bad),
    }
    let q = QueueLimits::new(p.queue_capacity as usize, p.queue_bytes as usize)?;
    ChannelLimits::new(positive(p.max_in_flight), q)
        .with_sender_limits(
            p.sender_capacity.map(|n| n as usize),
            p.sender_bytes.map(|n| n as usize),
        )
        .with_timeout(Duration::from_millis(u64::from(p.timeout_ms.get())))
        .with_replicas(positive(p.replicas.min), positive(p.replicas.max))
}
