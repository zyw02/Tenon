//! One committed registry explains readiness, including components that
//! publish no services. A failed profile read never hides live state.
use super::{Host, Profile};
use plugin_sdk::{
    Result,
    discovery::IncrementalServiceService,
    host::{
        CapacityBlocker, ComponentInstance, ComponentState, ProviderSnapshot, RegisteredService,
        ScopeSnapshot, Service, SuspensionReason,
    },
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn provider(info: &ProviderSnapshot) -> Value {
    let load = info.load;
    let schedule = info.schedule;
    let (capacity, bytes) = schedule.queue_limits();
    let (sender_capacity, sender_bytes) = schedule.sender_limits();
    json!({
        "initial_concurrency":schedule.initial_concurrency(),
        "concurrency_limit":load.concurrency_limit,
        "concurrency_ceiling":(!schedule.unbounded_admission()).then(|| schedule.concurrency_ceiling()),
        "adaptive_admission":schedule.adaptive_admission(),
        "timeout_ms":schedule.timeout().map(|d| d.as_millis()),
        "queue_capacity":capacity,"queue_bytes":bytes,"backpressure":schedule.waits_on_full(),
        "sender_capacity":sender_capacity,"sender_bytes":sender_bytes,
        "ready_replicas":load.ready_replicas,"draining_replicas":load.draining_replicas,
        "running":load.running,"queued":load.queued,"queued_bytes":load.queued_bytes,
        "backpressured":load.backpressured,"waiting_for_quota":load.waiting_for_quota,
        "backpressured_bytes":info.backpressured_bytes,
        "waiting_for_quota_bytes":info.waiting_for_quota_bytes,
        "peak_backpressured_bytes":info.peak_backpressured_bytes,
        "peak_waiting_for_quota_bytes":info.peak_waiting_for_quota_bytes,
        "rejected_senders":info.rejected_senders,
        "peak_running":load.peak_running,"peak_queued":load.peak_queued,
        "peak_queued_bytes":load.peak_queued_bytes,"peak_backpressured":load.peak_backpressured,
        "admitted":load.admitted,"rejected":load.rejected,"cancelled":load.cancelled,
        "expired":load.expired
    })
}

fn capacity(blocker: CapacityBlocker) -> &'static str {
    match blocker {
        CapacityBlocker::ScopePreparations => "scope_preparations",
        CapacityBlocker::KernelPreparations => "kernel_preparations",
        CapacityBlocker::ScopeInstances => "scope_instances",
        CapacityBlocker::KernelInstances => "kernel_instances",
        CapacityBlocker::ScopeRetirements => "scope_retirements",
        _ => "unknown",
    }
}

// A string supplied by a failed plugin can contain the entire private input.
// Keep only stable categories and IDs, even on the trusted operator channel.
pub(super) fn quarantine(mapping: &dylib_loader::Mapping) -> Option<&'static str> {
    mapping
        .quarantine
        .as_ref()
        .map(|_| "restart_required: plugin quarantined")
}

#[derive(Clone, Copy)]
enum State<'a> {
    NotSelected,
    MissingOwner(&'static str),
    OwnerInactive(&'static str),
    NotMounted(&'static str),
    Active,
    StaleParent(Option<&'a str>),
    StartupFailed,
    CriticalTaskFailed,
    Revoked,
    Unregistered,
    Suspended(&'a SuspensionReason),
    WaitingFor(&'static str),
    Standby(Option<&'static str>),
    Capacity(CapacityBlocker),
    Withdrawn,
    Inactive,
}

impl State<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::NotSelected => "not_selected",
            Self::MissingOwner(_) | Self::OwnerInactive(_) => "waiting_for_owner",
            Self::NotMounted(_) => "not_mounted",
            Self::Active => "active",
            Self::StaleParent(_) => "stale_parent",
            Self::StartupFailed => "startup_failed",
            Self::CriticalTaskFailed => "failed",
            Self::Revoked => "revoked",
            Self::Unregistered => "unregistered",
            Self::Suspended(_) | Self::WaitingFor(_) => "suspended",
            Self::Standby(_) => "standby",
            Self::Capacity(_) => "waiting_for_capacity",
            Self::Withdrawn => "withdrawn",
            Self::Inactive => "inactive",
        }
    }

    fn reason(self, id: &str, view: &View<'_>) -> Value {
        let reason =
            |kind, blocker: Option<&str>, action| json!({"kind":kind,"id":blocker,"action":action});
        match self {
            Self::Active | Self::NotSelected => Value::Null,
            Self::MissingOwner(owner) => reason("missing_owner", Some(owner), "select_owner"),
            Self::OwnerInactive(owner) => reason("owner_inactive", Some(owner), "inspect_owner"),
            Self::NotMounted(owner) => json!({"kind":"not_requested","owner":owner,"id":owner,
                "action":"check_owner_mount"}),
            Self::StaleParent(scope) => json!({"kind":"stale_parent","scope":scope,"id":null,
                "action":"refresh_parent"}),
            Self::StartupFailed => reason("startup_failed", Some(id), "check_startup"),
            Self::CriticalTaskFailed => reason("critical_task_failed", Some(id), "check_task"),
            Self::Revoked => reason("authorization_revoked", Some(id), "check_authorization"),
            Self::Unregistered => reason("unregistered", Some(id), "register_plugin"),
            Self::Suspended(SuspensionReason::Unavailable) => {
                reason("unavailable", Some(id), "check_availability")
            }
            Self::WaitingFor(upstream)
            | Self::Suspended(&SuspensionReason::WaitingFor(upstream)) => {
                reason("waiting_for_component", Some(upstream), "inspect_upstream")
            }
            Self::Suspended(SuspensionReason::MissingService(key)) => {
                let incremental = key.service == IncrementalServiceService::ID;
                let service = if incremental {
                    key.name.unwrap_or(key.service.name)
                } else {
                    key.service.name
                };
                // Only identify an actual binding or an unambiguous declared
                // provider. A service name is not necessarily a plugin ID.
                let provider = view
                    .snapshot
                    .and_then(|s| {
                        s.registry
                            .services
                            .iter()
                            .find(|s| s.binding.key() == *key)
                            .map(|s| s.binding.provider)
                    })
                    .or_else(|| {
                        if !incremental {
                            return None;
                        }
                        let mut known = view.host.registered.iter().filter(|(_, registration)| {
                            registration
                                .description
                                .provide
                                .iter()
                                .any(|p| p.key == service)
                        });
                        let (&first, _) = known.next()?;
                        known.next().is_none().then_some(first)
                    });
                json!({"kind":"missing_service","service":service,"address":key.to_string(),
                    "id":provider,"action":if provider.is_some() {"inspect_provider"} else {"select_provider"}})
            }
            Self::Standby(winner) => reason("standby", winner, "check_preference"),
            Self::Capacity(resource) => json!({"kind":"waiting_for_capacity","id":null,
                "resource":capacity(resource),"action":"check_capacity"}),
            Self::Withdrawn => reason("withdrawn", None, "check_availability"),
            Self::Inactive => reason("unknown", None, "inspect_scope"),
        }
    }
}

struct View<'a> {
    host: &'a Host,
    snapshot: Option<&'a ScopeSnapshot>,
    entries: BTreeMap<&'static str, &'a ComponentInstance>,
    blocked: BTreeMap<&'a str, State<'a>>,
}

impl<'a> View<'a> {
    fn new(host: &'a Host, snapshot: Option<&'a ScopeSnapshot>) -> Self {
        let entries = snapshot
            .into_iter()
            .flat_map(|s| &s.registry.components)
            .map(|c| (c.component, c))
            .collect();
        let mut blocked = BTreeMap::new();
        if let Some(s) = snapshot
            && let Some(t) = &s.target
        {
            // A failed preferred alternative also appears in standby. The
            // failure is more useful than the name of its replacement.
            for id in &t.standby {
                let winner = s.standby_for.get(id).copied();
                blocked.insert(id.as_str(), State::Standby(winner));
            }
            // Revocation precedes reconciliation. While the old bindings are
            // still visible, only a required edge can explain a withdrawal.
            for service in s
                .registry
                .services
                .iter()
                .filter(|service| !service.available)
            {
                for consumer in service.binding.consumers.iter().filter(|c| c.required) {
                    blocked
                        .entry(consumer.component)
                        .or_insert(State::WaitingFor(service.binding.provider));
                }
            }
            for item in &t.suspended {
                blocked.insert(item.component, State::Suspended(&item.reason));
            }
            for id in &t.unregistered {
                blocked.insert(id.as_str(), State::Unregistered);
            }
            for &id in t.startup_failures.keys() {
                blocked.insert(id, State::StartupFailed);
            }
            for &id in &s.critical_failures {
                blocked.insert(id, State::CriticalTaskFailed);
            }
            for &id in &s.revoked {
                blocked.insert(id, State::Revoked);
            }
        }
        Self {
            host,
            snapshot,
            entries,
            blocked,
        }
    }

    fn active(&self, id: &str) -> bool {
        self.entries
            .get(id)
            .is_some_and(|c| c.state == ComponentState::Active)
    }

    fn state(&self, id: &str) -> State<'a> {
        let Some(selected) = self.host.active.get(id) else {
            return State::NotSelected;
        };
        self.selected_state(id, selected.owner)
    }

    fn selected_state(&self, id: &str, owner: Option<&'static str>) -> State<'a> {
        if self.active(id) {
            return State::Active;
        }
        // selection_target rejects owner cycles before committing a selection.
        let mut ancestor = owner;
        while let Some(owner) = ancestor {
            let Some(parent) = self.host.active.get(owner) else {
                return State::MissingOwner(owner);
            };
            ancestor = parent.owner;
        }
        if let Some(s) = self.snapshot
            && let Some(target) = &s.target
        {
            if target.stale_parent {
                return State::StaleParent(s.stale_parent_scope.as_deref());
            }
            if let Some(&state) = self.blocked.get(id) {
                if let State::Standby(None) = state
                    && let Some(blocker) = s.capacity_blocker
                {
                    return State::Capacity(blocker);
                }
                return state;
            }
            if let Some(owner) = owner
                && !target.requested_children.contains_key(id)
            {
                return if self.active(owner) {
                    State::NotMounted(owner)
                } else {
                    State::OwnerInactive(owner)
                };
            }
            if !self.entries.contains_key(id)
                && let Some(blocker) = s.capacity_blocker
            {
                return State::Capacity(blocker);
            }
        }
        if self.entries.contains_key(id) {
            State::Withdrawn
        } else {
            State::Inactive
        }
    }

    fn summary(&self) -> Value {
        let mut active = Vec::new();
        let mut inactive = BTreeMap::new();
        for &id in self.host.active.keys() {
            match self.state(id) {
                State::Active => active.push(id),
                state => {
                    inactive.insert(id, state.name());
                }
            }
        }
        let target = self.snapshot.and_then(|s| s.target.as_ref());
        let resources = self.snapshot.map(|s| {
            let u = s.usage;
            json!({"preparations":u.preparations,"retirements":u.retirements,
                "in_flight_calls":u.in_flight_calls,"managed_tasks":u.managed_tasks,
                "queued_tasks":u.queued_tasks,"component_instances":u.component_instances})
        });
        json!({"revision":self.snapshot.map_or(0, |s|s.registry.revision()),
            "active":active,"inactive":inactive,"resources":resources,
            "stale_parent":target.is_some_and(|t| t.stale_parent),
            "waiting_for_capacity":target.is_some_and(|t| t.waiting_for_capacity),
            "capacity_blocker":self.snapshot.and_then(|s|s.capacity_blocker).map(capacity),
            "last_error":target.and_then(|t|t.last_error.as_ref()).map(|_|"reconciliation_error"),
            "last_reclamation_revision":target.and_then(|t|t.last_reclamation_failure.as_ref()).map(|r|r.revision)})
    }

    fn policy(&self, id: &str, profile: Option<&Profile>, error: Option<&str>) -> Value {
        if let Some(profile) = profile
            && let Ok(info) = self.host.policy_status(id, profile)
        {
            return json!(info);
        }
        // Never infer an empty requested policy from an unreadable file.
        let default = super::profile::Budget::default();
        json!({"id":id, "active":self.host.budgets.get(id).unwrap_or(&default),
            "active_execution":self.host.execution,"requested":null,"restart_required":null,
            "error":error.unwrap_or("invalid_scheduling_policy")})
    }

    fn plugin(
        &self,
        id: &str,
        policy: Value,
        bindings: &[&RegisteredService],
        mappings: &[&dylib_loader::Mapping],
    ) -> Value {
        let selection = self.host.active.get(id);
        let state = self.state(id);
        let services: Vec<_> = bindings.iter().map(|s| {
            let key = s.binding.key();
            let ready = s.available && self.snapshot.is_some_and(|v| !v.unready_services.contains(&key));
            json!({"address":key.to_string(),"available":s.available, "ready_for_injection":ready})
        }).collect();
        let images: Vec<_> = mappings
            .iter()
            .map(|m| {
                json!({"serial":m.serial,"mapped":m.inode.is_some(),"retiring":m.retiring,
                "quarantine":quarantine(m),"outstanding":m.outstanding})
            })
            .collect();
        // A reservation need not be mapped yet. Retiring and quarantined
        // images can outlive removal or coexist with a healthy replacement.
        let loaded = mappings
            .iter()
            .any(|m| m.inode.is_some() && !m.retiring && m.quarantine.is_none());
        let quarantined = mappings.iter().any(|m| m.quarantine.is_some());
        json!({"selected":selection.is_some(), "registered":self.host.registered.contains_key(id),
            "current":selection.map(|s| &s.version),"owner":selection.and_then(|s|s.owner),
            "loaded":loaded, "active":self.active(id), "available":bindings.iter().any(|s|s.available),
            "state":state.name(),"reason":state.reason(id, self),
            "activation_revision":self.entries.get(id).map(|c| c.activation_revision),
            "images":images,"services":services,"policy":policy,
            "quarantined":quarantined, "recovery":quarantined.then_some("restart_host"),
            "load":self.snapshot.and_then(|s| s.providers.get(id)).map(provider)})
    }

    fn reclamation(&self) -> Option<Value> {
        // Keep the reply bounded even if many tasks on the same instance
        // failed. Task names and error strings are arbitrary guest input.
        const LIMIT: usize = 32;
        let r = self
            .snapshot?
            .target
            .as_ref()?
            .last_reclamation_failure
            .as_ref()?;
        let failures: Vec<_> = r
            .failures
            .iter()
            .take(LIMIT)
            .map(|f| json!({"component":f.component,"reason":"cleanup_failed"}))
            .collect();
        let tasks: Vec<_> = r.task_failures.iter().take(LIMIT).map(|f| {
            json!({"component":f.task.component,"task_id":f.task.id,"reason":"task_failed"})
        }).collect();
        Some(
            json!({"revision":r.revision,"failures":failures,"task_failures":tasks,
            "omitted_failures":r.failures.len()-failures.len(),
            "omitted_task_failures":r.omitted_task_failures.saturating_add(r.task_failures.len()-tasks.len()),
            "action":"check_retired_revision"}),
        )
    }
}

impl Host {
    pub(super) fn readiness(&self, snapshot: Option<&ScopeSnapshot>) -> Value {
        View::new(self, snapshot).summary()
    }

    // The shared installation lock is non-blocking. Its lifetime covers
    // just the file read, never the registry, loader or provider locks.
    fn diagnostic_profile(&self) -> (Option<Profile>, Option<&'static str>) {
        let Some(source) = &self.source else {
            return (None, None);
        };
        let Ok(_read) = self.read_installation() else {
            return (None, Some("installation_unavailable"));
        };
        match Profile::read(&source.directory, &source.profile) {
            Ok(profile) => (Some(profile), None),
            Err(_) => (None, Some("profile_unreadable")),
        }
    }

    /// Explain committed readiness without invoking plugins, issuing a plan
    /// or changing admission. Reads the local profile and samples pool and
    /// loader counters separately. Do not cache solely by assembly revision.
    pub fn explain(&self, id: Option<&str>) -> Result<Value> {
        let (profile, profile_error) = self.diagnostic_profile();
        let snapshot = self.kernel.scope_snapshot(self.scope());
        let view = View::new(self, snapshot.as_ref());
        let stats = self.loader.report();
        let mut services = BTreeMap::new();
        for service in snapshot.iter().flat_map(|s| &s.registry.services) {
            services
                .entry(service.binding.provider)
                .or_insert_with(Vec::new)
                .push(service);
        }
        let mut images = BTreeMap::new();
        for m in &stats.live {
            images.entry(m.name).or_insert_with(Vec::new).push(m);
        }
        let ids: BTreeSet<&str> = self
            .active
            .keys()
            .chain(self.registered.keys())
            .chain(self.budgets.keys())
            .chain(images.keys())
            .copied()
            .chain(
                profile
                    .iter()
                    .flat_map(|p| p.rows.keys().map(String::as_str)),
            )
            .collect();
        if id.is_some_and(|id| !ids.contains(id)) {
            return Err("unknown plugin id".into());
        }
        let mut plugins = serde_json::Map::new();
        for key in ids.into_iter().filter(|key| id.is_none_or(|id| id == *key)) {
            let policy = view.policy(key, profile.as_ref(), profile_error);
            plugins.insert(
                key.to_owned(),
                view.plugin(
                    key,
                    policy,
                    services.get(key).map_or(&[], Vec::as_slice),
                    images.get(key).map_or(&[], Vec::as_slice),
                ),
            );
        }
        let mut row = view.summary();
        row["scope"] = self.scope().into();
        row["plugins"] = Value::Object(plugins);
        row["last_reclamation_failure"] = view.reclamation().unwrap_or(Value::Null);
        row["profile_unavailable"] = profile_error.is_some().into();
        row["profile_error"] = profile_error.into();
        row["sampling"] = json!({"revision":["registry","target","usage"],
            "load":"per_pool_after_unlock","images":"loader_snapshot","profile":"separate_read"});
        Ok(row)
    }
}

#[cfg(test)]
mod tests;
