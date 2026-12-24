//! Control-plane messages for the trusted host. Never accept this grant from
//! a plugin or forward it as part of a business request. The authenticated
//! channel and the current activation, not the receipt ID, establish authority.
use super::{AdmissionService, Body, Endpoint, Identity};
use crate::{Result, ScheduleError, envelope::Value, host::Load};
use serde::Deserialize;
use serde_json::json;
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// One exclusive channel. The owner must observe revocation, stop the worker
/// route and return the drain receipt. A disconnected worker cannot be
/// replaced on the same channel until its exit has been positively confirmed.
#[must_use]
pub struct LocalGrant<'a> {
    channel: kernel::LocalChannel,
    endpoint: &'a mut Endpoint<AdmissionService>,
    grant: Value,
}

fn identity(id: &Identity) -> Value {
    json!({"source":id.source,"scopeId":id.scope,"revision":id.revision})
}

// Mirrors the host's property grant filter. Never publish a grant which
// cannot be installed, especially one shadowing Cordis's receiver or then.
fn public_name(s: &str) -> bool {
    !s.trim().is_empty()
        && !matches!(
            s,
            "then"
                | "prototype"
                | "constructor"
                | "__proto__"
                | "toString"
                | "toLocaleString"
                | "valueOf"
                | "hasOwnProperty"
                | "isPrototypeOf"
                | "propertyIsEnumerable"
                | "__defineGetter__"
                | "__defineSetter__"
                | "__lookupGetter__"
                | "__lookupSetter__"
        )
}

impl Endpoint<AdmissionService> {
    /// Grant a trusted, co-located provider the *existing* channel budget.
    /// On failure no grant was published and the per-call path remains usable.
    pub fn delegate_local(
        &mut self,
        key: &str,
        version: &str,
        methods: &[&str],
    ) -> Result<LocalGrant<'_>> {
        crate::envelope::version(version)?;
        if !public_name(key)
            || methods.is_empty()
            || methods
                .iter()
                .enumerate()
                .any(|(i, m)| *m == "ctx" || !public_name(m) || methods[..i].contains(m))
        {
            return Err(ScheduleError::InvalidConfiguration.into());
        }
        let pending = self.pending.get_mut().expect("channel requests");
        if pending.closed || !pending.requests.is_empty() || !self.methods.contains(&"run") {
            return Err(ScheduleError::Busy.into());
        }
        // The old same-host path meters a UUID ticket, not the JS object graph.
        // Charge the exact size of the equivalent request, including escaped IDs.
        let ticket = "00000000-0000-0000-0000-000000000000";
        let entry = self.peer.message(
            "1.0".into(),
            Body::Request {
                request_id: ticket.into(),
                parent_request_id: None,
                key: "aios.admission".into(),
                method: "run".into(),
                name: None,
                deadline: None,
                payload: ticket.into(),
            },
        );
        let charge = entry.encode()?.len();
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        let id = SERIAL
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |i| i.checked_add(1))
            .map_err(|_| "local grant IDs exhausted")?;
        let channel = self.handle.delegate_local()?;
        if self.local.scope != channel.scope() || self.peer.scope != channel.scope() {
            channel.worker_exited();
            return Err(ScheduleError::PermissionDenied.into());
        }
        let policy = channel.schedule();
        let (capacity, bytes) = policy.queue_limits();
        let limit = policy.initial_concurrency().get();
        let timeout = policy.timeout().map(|d| d.as_millis());
        // The host represents bounds as safe JSON integers. Never round an
        // unsupported or sub-millisecond timeout up, or silently ignore it.
        if [limit, capacity, bytes]
            .into_iter()
            .any(|n| n as u64 > 9_007_199_254_740_991)
            || channel.revision() > 9_007_199_254_740_991
            || policy.timeout().is_some_and(|d| {
                d < Duration::from_millis(1)
                    || d.as_millis() > u32::MAX as u128
                    || !d.subsec_nanos().is_multiple_of(1_000_000)
            })
        {
            channel.worker_exited(); // No grant has left the kernel.
            return Err(ScheduleError::Unsupported.into());
        }
        let mut grant = json!({
            "kind":"local-grant", "leaseId":format!("{}-{id}",std::process::id()),
            "issuer":identity(&self.local), "holder":identity(&self.peer),
            "component":channel.component(), "scopeId":channel.scope(), "revision":channel.revision(),
            "service":{"key":key,"version":version,"methods":methods},
            "maxInFlight":limit, "queueCapacity":capacity, "queueBytes":bytes,
            "entryBytes":charge, "timeoutMs":timeout,
        });
        if policy.waits_on_full() {
            grant["backpressure"] = Value::Bool(true);
        }
        Ok(LocalGrant {
            channel,
            endpoint: self,
            grant,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Receipt {
    kind: String,
    lease_id: String,
    holder: Value,
    revision: u64,
    load: Counters,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Counters {
    running: usize,
    queued: usize,
    queued_bytes: usize,
    backpressured: Option<usize>,
    peak_backpressured: Option<usize>,
    peak_running: usize,
    peak_queued: usize,
    peak_queued_bytes: usize,
    admitted: u64,
    settled: u64,
    rejected: u64,
    cancelled: u64,
    expired: u64,
}

impl LocalGrant<'_> {
    /// Forward once on the authenticated connection before mounting consumers.
    pub fn grant(&self) -> &Value {
        &self.grant
    }

    /// On withdrawal or replacement, request cooperative cancellation in the
    /// owning host. Keep polling the transport until it confirms quiescence.
    pub async fn revoked(&mut self) -> crate::CallError {
        self.channel.revoked().await
    }

    /// Check a receipt without returning capacity. A malformed, stale or
    /// nonempty receipt must not re-enable the native dispatch path.
    pub fn check_receipt(&self, bytes: &[u8]) -> Result<Load> {
        let r: Receipt = serde_json::from_slice(bytes)?;
        if r.kind != "local-drained"
            || self.grant["leaseId"] != r.lease_id
            || r.holder != identity(&self.endpoint.peer)
            || r.revision != self.channel.revision()
            || r.load.settled != r.load.admitted
        {
            return Err("unmatched or incomplete local receipt".into());
        }
        let s = r.load;
        let wait = self.channel.schedule().waits_on_full();
        if wait != s.backpressured.is_some() || wait != s.peak_backpressured.is_some() {
            return Err("missing or unexpected local sender accounting".into());
        }
        let entry = self.grant["entryBytes"].as_u64().expect("local charge");
        if s.peak_queued_bytes as u64
            != (s.peak_queued as u64)
                .checked_mul(entry)
                .ok_or("invalid peak bytes")?
            || [
                s.admitted,
                s.expired,
                s.cancelled,
                s.rejected,
                s.peak_backpressured.unwrap_or_default() as u64,
            ]
            .into_iter()
            .any(|v| v > 9_007_199_254_740_991)
        {
            return Err("invalid local counters".into());
        }
        let stats = Load {
            running: s.running,
            queued: s.queued,
            queued_bytes: s.queued_bytes,
            backpressured: s.backpressured.unwrap_or_default(),
            peak_backpressured: s.peak_backpressured.unwrap_or_default(),
            peak_running: s.peak_running,
            peak_queued: s.peak_queued,
            peak_queued_bytes: s.peak_queued_bytes,
            admitted: s.admitted,
            rejected: s.rejected,
            cancelled: s.cancelled,
            expired: s.expired,
            ..Load::default()
        };
        self.channel.check_drain(&stats)?;
        Ok(stats)
    }

    pub fn drained(self, bytes: &[u8]) -> Result<Load> {
        let stats = self.check_receipt(bytes)?;
        self.channel.drained(stats)?;
        Ok(stats)
    }

    pub fn worker_exited(self) {
        self.channel.worker_exited();
    }
}
