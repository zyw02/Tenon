//! Observations only. No preparation, cleanup, service lookup or invocation.
use super::*;

/// Registry, readiness and resource use captured at one scope revision.
/// Queue counters refer to that revision's pools, sampled after releasing
/// the registry lock. They may change independently of the revision.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ScopeSnapshot {
    pub registry: RegistrySnapshot,
    pub target: Option<TargetReport>,
    pub usage: ScopeUsage,
    /// Resource holding up automatic refresh. This is a scope-wide wait,
    /// not evidence that every component is blocked.
    pub capacity_blocker: Option<CapacityBlocker>,
    /// Inactive alternative -> active member of the same preference group.
    /// Empty when no alternative in the group is currently serving.
    pub standby_for: BTreeMap<String, &'static str>,
    /// Authorizations that are already revoked, even before reassembly.
    pub revoked: BTreeSet<&'static str>,
    /// Critical task failures can also withdraw a provider before refresh.
    pub critical_failures: BTreeSet<&'static str>,
    /// The direct parent when the inherited path is stale.
    pub stale_parent_scope: Option<String>,
    /// Present services can be discoverable but ineligible for injection.
    /// This is the committed check result and never runs a readiness callback.
    #[cfg(feature = "ctx")]
    pub unready_services: BTreeSet<ServiceKey>,
    /// Empty for `Kernel::scope_readiness`, which never samples provider pools.
    #[cfg(feature = "scheduling")]
    pub providers: BTreeMap<&'static str, ProviderSnapshot>,
}

/// One provider pool including all of its aliases. No authority to call it.
#[cfg(feature = "scheduling")]
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ProviderSnapshot {
    pub schedule: crate::ServiceSchedule,
    pub load: crate::Load,
    /// Declared payload of senders in the service line outside the buffer.
    /// All byte gauges saturate at usize::MAX only on readout.
    pub backpressured_bytes: usize,
    pub peak_backpressured_bytes: usize,
    /// Payload of calls subscribed to a shared quota with no service credit.
    pub waiting_for_quota_bytes: usize,
    pub peak_waiting_for_quota_bytes: usize,
    /// Subset of load.rejected refused by the shared sender budget.
    pub rejected_senders: u64,
}

impl Scope {
    pub(super) fn status(&self) -> ScopeStatus {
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

    pub(super) fn usage(&self) -> ScopeUsage {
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

    pub(super) fn registry(&self, name: &str) -> Option<RegistrySnapshot> {
        let revision = self.revision();
        if revision == 0 && !self.explicitly_opened {
            return None;
        }
        let (components, services) = self.active.as_ref().map_or_else(
            || (Vec::new(), Vec::new()),
            |generation| {
                let parents_current = generation.parents_current();
                let activity = generation.gate.state.lock().expect("call gate");
                let components = generation
                    .plan
                    .startup_order()
                    .iter()
                    .map(|&component| {
                        let state = if !parents_current || activity.withdrawn.contains(component) {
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
                        available: parents_current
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

    fn capacity_blocker(&self) -> Option<CapacityBlocker> {
        use composition::CapacityWait;
        Some(match self.capacity_wait.as_ref()? {
            CapacityWait::LocalPreparation => CapacityBlocker::ScopePreparations,
            CapacityWait::GlobalPreparation(_) => CapacityBlocker::KernelPreparations,
            CapacityWait::Instances(quota, _) if Arc::ptr_eq(quota, &self.instance_quota) => {
                CapacityBlocker::ScopeInstances
            }
            CapacityWait::Instances(..) => CapacityBlocker::KernelInstances,
            CapacityWait::Retirement => CapacityBlocker::ScopeRetirements,
        })
    }

    fn standby_for(&self, registry: &RegistrySnapshot) -> BTreeMap<String, &'static str> {
        let mut winners = BTreeMap::new();
        let Some(managed) = self.active.as_ref().and_then(|g| g.managed.as_ref()) else {
            return winners;
        };
        if managed.report.standby.is_empty() {
            return winners;
        }
        let active: BTreeSet<_> = registry
            .components
            .iter()
            .filter(|c| c.state == ComponentState::Active)
            .map(|c| c.component)
            .collect();
        for group in &managed.target.priorities {
            if let Some(&winner) = group.iter().find_map(|id| active.get(id.as_str())) {
                for id in group.iter().filter(|id| id.as_str() != winner) {
                    winners.insert(id.clone(), winner);
                }
            }
        }
        winners
    }

    fn target_report(&self) -> Option<TargetReport> {
        let active = self.active.as_ref()?;
        let mut report = active.managed.as_ref()?.report.clone();
        report.stale_parent = !active.parents_current();
        report.revision = self.revision();
        report.last_error = self.managed_failure.clone();
        report.waiting_for_capacity = self.capacity_wait.is_some();
        report.last_reclamation_failure = self.last_reclamation_failure.clone();
        Some(report)
    }
}

impl Kernel {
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

    /// Status includes pending registrations and missing required services.
    pub fn target_report(&self, name: &str) -> Option<TargetReport> {
        let state = self.core.state.lock().expect("kernel state");
        let scope = state.scopes.get(name)?;
        scope.target_report()
    }

    /// Capture the current assembly and the reasons for inactive selections
    /// under one registry lock. No instance, call or service grant is retained.
    pub fn scope_snapshot(&self, name: &str) -> Option<ScopeSnapshot> {
        self.observe_scope(name, true)
    }

    /// The same committed state as `scope_snapshot`, without taking any
    /// provider queue lock. The returned `providers` map is always empty.
    pub fn scope_readiness(&self, name: &str) -> Option<ScopeSnapshot> {
        self.observe_scope(name, false)
    }

    fn observe_scope(&self, name: &str, _sample_loads: bool) -> Option<ScopeSnapshot> {
        let state = self.core.state.lock().expect("kernel state");
        let scope = state.scopes.get(name)?;
        let registry = scope.registry(name)?;
        let target = scope.target_report();
        let usage = scope.usage();
        let capacity_blocker = scope.capacity_blocker();
        let standby_for = scope.standby_for(&registry);
        // The withdrawal itself is a commit. Until the next refresh the
        // stored resolution still describes the previous runnable subset.
        let (revoked, critical_failures) = target
            .iter()
            .flat_map(|t| t.failed.iter().copied())
            .chain(
                registry
                    .components
                    .iter()
                    .filter(|entry| entry.state == ComponentState::Withdrawn)
                    .map(|entry| entry.component),
            )
            .filter(|id| scope.availability.faulted(id))
            .partition(|id| scope.availability.revoked(id));
        let stale_parent_scope = target
            .as_ref()
            .filter(|t| t.stale_parent)
            .and_then(|_| scope.active.as_ref()?.bindings.parent.as_ref())
            .map(|p| p.generation.scope.clone());
        #[cfg(feature = "ctx")]
        let unready_services = scope
            .active
            .as_ref()
            .and_then(|g| g.bindings.unready.as_deref())
            .cloned()
            .unwrap_or_default();
        // A pool is accounting state, not its TaskOwner, Generation or a
        // service handle. Capture its identity before publication can change.
        #[cfg(feature = "scheduling")]
        let pools: Vec<_> = scope
            .active
            .iter()
            .filter(|_| _sample_loads)
            .flat_map(|generation| generation.owners.iter())
            .filter_map(|(&id, owner)| owner.services.as_ref().map(|pool| (id, Arc::clone(pool))))
            .collect();
        drop(state);
        #[cfg(feature = "scheduling")]
        let providers = pools
            .into_iter()
            .map(|(id, pool)| (id, pool.snapshot()))
            .collect();
        Some(ScopeSnapshot {
            registry,
            target,
            usage,
            capacity_blocker,
            standby_for,
            revoked,
            critical_failures,
            stale_parent_scope,
            #[cfg(feature = "ctx")]
            unready_services,
            #[cfg(feature = "scheduling")]
            providers,
        })
    }
}
