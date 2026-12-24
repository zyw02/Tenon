//! Shared observer for the two external load generators.
use aios_ptc::contracts::*;
use plugin_sdk::{
    host::{Kernel, Load, Service},
    prelude::*,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub fn micros(t: Instant) -> u64 {
    t.elapsed().as_micros() as u64
}

// Sample before producing the JSON trace. HWM includes session creation.
pub fn process() -> Value {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let read = |key: &str| -> Option<u64> {
        status
            .lines()
            .find_map(|s| s.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    json!({"rss_kib": read("VmRSS:"), "hwm_kib": read("VmHWM:"), "threads": read("Threads:")})
}

fn channel<S: Service>(k: &Kernel) -> Result<Value> {
    let handle = k.service::<S>("demo").ok_or("service missing")?;
    let Load {
        admitted,
        rejected,
        cancelled,
        expired,
        peak_queued_bytes,
        peak_running,
        peak_queued,
        running,
        queued,
        queued_bytes,
        ready_replicas,
        ..
    } = handle.load()?.ok_or("unmanaged service")?;
    if (running, queued, queued_bytes) != (0, 0, 0) {
        return Err("residual load".into());
    }
    Ok(
        json!({ "admitted": admitted, "rejected": rejected, "cancelled": cancelled,
        "expired": expired, "peak_queue_bytes": peak_queued_bytes, "peak_running": peak_running,
        "peak_queued": peak_queued, "running": running, "queued": queued,
        "queued_bytes": queued_bytes, "replicas": ready_replicas }),
    )
}

pub fn loads(k: &Kernel) -> Result<Value> {
    let load = json!({
        "agentLoop":channel::<AgentLoopService>(k)?, "agents":channel::<AgentsService>(k)?, "llm":channel::<LlmService>(k)?,
        "tools":channel::<ToolsService>(k)?, "ptcRuntime":channel::<PtcRuntimeService>(k)?,
        "read":channel::<StockService>(k)?, "price":channel::<PricesService>(k)?,
    });
    Ok(load)
}

pub fn retire(k: &Kernel) -> Result<usize> {
    let _ = k.close_scope("demo");
    let report = k
        .collect_scope_retired("demo", Duration::from_secs(2))
        .ok_or("demo scope not found")?;
    if report.pending != 0
        || report
            .cleaned
            .iter()
            .any(|r| !r.failures.is_empty() || !r.task_failures.is_empty())
    {
        return Err("failed to retire demo plugins".into());
    }
    Ok(report.cleaned.len())
}

pub use aios_ptc::product::runtime;
