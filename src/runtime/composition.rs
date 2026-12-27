//! Declarative assembly. A target and its runnable subset are published in the
//! same generation. All service access still goes through the ordinary kernel.
use std::any::TypeId;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::Setting;
use crate::assembly::{InheritedService, InheritedServices};
use crate::configuration::{Configuration, ImportRoutes};
mod children;
use children::{ChildEdit, ChildOrder, ChildSelections};

#[derive(Clone, Debug)]
struct Choice {
    id: String,
    owner: Option<&'static str>,
    configuration: Option<Configuration>,
    routes: ImportRoutes,
}

impl Choice {
    // Configuration values have already been normalized outside the state lock.
    fn same_slot(&self, other: &Self) -> bool {
        self.id == other.id
            && self.owner == other.owner
            && self.routes == other.routes
            && Configuration::matches(
                self.configuration.as_ref().map(|c| &c.identity),
                other.configuration.as_ref(),
            )
    }
}

#[derive(Clone, Debug)]
struct Ancestor {
    name: String,
    incarnation: Weak<()>,
}

/// A durable, per-scope selection. Only explicitly selected components can run.
/// A missing registration or service keeps its consumers waiting.
#[derive(Clone, Debug, Default)]
pub struct Target {
    choices: Vec<Choice>,
    child_order: Option<Arc<ChildOrder>>,
    pub(crate) policies: crate::interception::PolicyRules,
    reviewed: bool,
    retain_on_refresh: BTreeSet<&'static str>,
    parent: Option<Ancestor>,
    isolated: BTreeSet<ServiceKey>,
    isolated_settings: BTreeSet<TypeId>,
    priorities: Vec<Vec<String>>,
}

impl Target {
    pub fn new(components: &[ComponentSelection<'_>]) -> Self {
        let mut choices: Vec<_> = components
            .iter()
            .map(|item| Choice {
                id: item.id.to_owned(),
                owner: None,
                configuration: item.configuration.clone(),
                routes: item.routes.clone(),
            })
            .collect();
        choices.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            choices,
            ..Self::default()
        }
    }

    pub fn from_ids(components: &[&str]) -> Self {
        Self::new(&unconfigured(components))
    }

    /// Add host-selected roots to a copy of a product target. Existing
    /// routes, child grants, isolation and policy layers are retained.
    /// Duplicate selections are rejected by the usual target validation.
    pub fn with_components(mut self, components: &[ComponentSelection<'_>]) -> Self {
        self.choices.extend(Self::new(components).choices);
        self.choices.sort_by(|a, b| a.id.cmp(&b.id));
        self
    }

    /// Includes child grants even when the child has not been activated.
    pub fn contains_component(&self, name: &str) -> bool {
        self.choices.iter().any(|c| c.id == name)
    }

    /// Hosts extending a target must not bridge a private service address.
    pub fn is_service_isolated(&self, key: ServiceKey) -> bool {
        self.isolated.contains(&key)
    }

    /// Follow this scope's published generations, never a new scope with the same name.
    pub fn inherit(mut self, parent: &RegistrySnapshot) -> Self {
        self.parent = Some(Ancestor {
            name: parent.scope.clone(),
            incarnation: parent.incarnation.clone(),
        });
        self
    }

    /// Prevent a named or unnamed service from resolving outside this scope.
    pub fn isolate<S: Service>(mut self, name: Option<&'static str>) -> Self {
        self.isolated.insert(ServiceKey {
            service: S::ID,
            name,
        });
        self
    }

    /// Equivalent to isolate for a key resolved from the local catalog.
    #[cfg(feature = "contract-metadata")]
    pub fn isolate_key(mut self, key: ServiceKey) -> Self {
        self.isolated.insert(key);
        self
    }

    /// Start a fresh configuration layer for this key instead of merging parent values.
    pub fn isolate_setting<K: Setting>(mut self) -> Self {
        self.isolated_settings.insert(TypeId::of::<K>());
        self
    }

    /// Ordered alternatives among selected components. Select the first known,
    /// healthy choice whose required dependencies can run. Remaining choices stay idle.
    pub fn prefer(mut self, choices: &[&str]) -> Self {
        self.priorities
            .push(choices.iter().map(|s| (*s).to_owned()).collect());
        self.priorities.sort();
        self
    }

    fn validate(&mut self) -> Result<(), PrepareError> {
        self.choices.sort_by(|a, b| a.id.cmp(&b.id));
        let names: BTreeSet<_> = self.choices.iter().map(|c| c.id.as_str()).collect();
        if names.len() != self.choices.len() || names.contains("") {
            return Err(PrepareError::InvalidTarget(
                "empty or duplicate component id".into(),
            ));
        }
        let mut used = BTreeSet::new();
        self.child_order = self.compile_children()?;
        self.policies.validate_names(&names)?;
        for group in &self.priorities {
            if group.len() < 2 {
                return Err(PrepareError::InvalidTarget(
                    "a priority group needs two or more components".into(),
                ));
            }
            for name in group {
                if !names.contains(name.as_str())
                    || !used.insert(name)
                    || self
                        .choices
                        .iter()
                        .any(|c| c.id == *name && c.owner.is_some())
                {
                    return Err(PrepareError::InvalidTarget(format!(
                        "unknown or repeated alternative {name}"
                    )));
                }
            }
        }
        Ok(())
    }

    // Equality is plugin code and must never run under a runtime lock.
    fn normalize(&mut self, old: &Self) -> Result<(), PrepareError> {
        self.policies.normalize(&old.policies)?;
        for choice in &mut self.choices {
            let Ok(index) = old.choices.binary_search_by(|v| v.id.cmp(&choice.id)) else {
                continue;
            };
            if let (Some(value), Some(prior)) =
                (&mut choice.configuration, &old.choices[index].configuration)
                && let Some(compare) = value.equals
                && prior.equals.is_some()
                && !Arc::ptr_eq(&value.identity, &prior.identity)
                && run_component(|| Ok(compare(value, prior)))
                    .map_err(PrepareError::InvalidTarget)?
            {
                *value = prior.clone();
            }
        }
        Ok(())
    }

    fn same_as(&self, other: &Self) -> bool {
        self.reviewed == other.reviewed
            && self.policies == other.policies
            && self.retain_on_refresh == other.retain_on_refresh
            && self.isolated == other.isolated
            && self.isolated_settings == other.isolated_settings
            && self.priorities == other.priorities
            && match (&self.parent, &other.parent) {
                (Some(left), Some(right)) => left.incarnation.ptr_eq(&right.incarnation),
                (None, None) => true,
                _ => false,
            }
            && self.choices.len() == other.choices.len()
            && self
                .choices
                .iter()
                .zip(&other.choices)
                .all(|(a, b)| a.same_slot(b))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TargetReport {
    pub revision: u64,
    /// Child requests including those still waiting for a factory or service.
    pub requested_children: BTreeMap<String, &'static str>,
    /// A parent published a newer view. This child is not yet admitting work.
    pub stale_parent: bool,
    /// An automatic refresh is pending a preparation, instance or retirement slot.
    pub waiting_for_capacity: bool,
    /// Factories that failed before a standby or an independent branch came up.
    pub startup_failures: BTreeMap<&'static str, String>,
    /// Components excluded after a critical task failed, until a new observation.
    pub failed: Vec<&'static str>,
    /// Selected names with no factory in the catalog yet.
    pub unregistered: Vec<String>,
    pub suspended: Vec<Suspension>,
    /// Inactive alternatives, in preference order within each group.
    pub standby: Vec<String>,
    /// A background refresh failed. The published target is retained for retry.
    pub last_error: Option<String>,
    /// The last retirement with errors, also for cleanup after the final call returned.
    pub last_reclamation_failure: Option<Arc<RetiredAssembly>>,
}

pub(super) struct Managed {
    pub(super) target: Arc<Target>,
    children: ChildSelections,
    pub(super) parent: Option<Arc<ParentView>>,
    pub(super) report: TargetReport,
}

impl Managed {
    // Inactive grants are permissions, not dependencies. A late registration
    // must wake a requested feature, never restart unrelated private work.
    fn watched(&self) -> impl Iterator<Item = &Choice> {
        self.target.choices.iter().filter(|choice| {
            choice.owner.is_none() || self.report.requested_children.contains_key(&choice.id)
        })
    }

    pub(super) fn catalog_keys(&self) -> BTreeSet<String> {
        self.watched().map(|choice| choice.id.clone()).collect()
    }
}

/// A lease pins the parent even after the ancestor stops accepting new calls.
/// Epochs are weak so no reader can inadvertently keep a revoked epoch valid.
pub(crate) struct ParentView {
    pub(crate) generation: Arc<Generation>,
    pub(super) epoch: Weak<()>,
    pub(super) isolated_settings: BTreeSet<TypeId>,
    _lease: Arc<()>,
}

impl ParentView {
    pub(super) fn current(&self) -> bool {
        let mut cursor = Some(self);
        while let Some(view) = cursor {
            if view.epoch.strong_count() == 0 {
                return false;
            }
            cursor = view.generation.bindings.parent.as_deref();
        }
        true
    }

    fn capture(
        state: &State,
        name: &str,
        target: &Target,
    ) -> Result<Option<Arc<Self>>, PrepareError> {
        let Some(ancestor) = &target.parent else {
            return Ok(None);
        };
        let scope = state
            .scopes
            .get(&ancestor.name)
            .filter(|s| s.phase == ScopePhase::Open && s.matches_incarnation(&ancestor.incarnation))
            .ok_or(PrepareError::ParentChanged)?;
        let generation = scope
            .active
            .as_ref()
            .filter(|g| g.parents_current() && g.managed.is_some())
            .ok_or(PrepareError::ParentChanged)?;
        let mut cursor = Some(generation);
        while let Some(node) = cursor {
            if node.scope == name {
                return Err(PrepareError::InvalidTarget(
                    "cyclic scope inheritance".into(),
                ));
            }
            cursor = node.bindings.parent.as_ref().map(|p| &p.generation);
        }
        Ok(Some(Arc::new(Self {
            generation: generation.clone(),
            epoch: Arc::downgrade(&scope.epoch),
            isolated_settings: target.isolated_settings.clone(),
            _lease: generation.child_leases.clone(),
        })))
    }

    // Build the child's visible registry before indexing names for discovery.
    // A scope grant cannot recover a parent key filtered out here.
    fn exports(&self, target: &Target, prior: Option<&Generation>) -> InheritedServices {
        let generation = &self.generation;
        let activity = generation.gate.state.lock().expect("parent call gate");
        generation
            .plan
            .bindings()
            .filter_map(|binding| {
                let key = binding.key();
                #[cfg(feature = "ctx")]
                if !generation.bindings.ready(key) {
                    return None;
                }
                let permitted = crate::rules::inherit(
                    target.isolated.contains(&key),
                    generation.bindings.services.contains_key(&key),
                    activity.withdrawn.contains(binding.provider),
                );
                permitted.then(|| {
                    let origin = generation
                        .plan
                        .inherited_from(key)
                        .unwrap_or_else(|| &generation.owners[binding.provider].context);
                    // Reuse only an uninterrupted path to the same provider.
                    // A changed grant in an intermediate scope propagates to
                    // every descendant even when the root instance survives.
                    let previous = prior.and_then(|child| {
                        let old = child.plan.inherited(key)?;
                        let before = child.bindings.parent.as_ref()?;
                        crate::rules::retain_grant(
                            old.provider.same_instance(origin),
                            before.generation.plan.inherited(key) == generation.plan.inherited(key),
                        )
                        .then_some(old)
                    });
                    let service = previous.cloned().unwrap_or_else(|| InheritedService {
                        provider: origin.clone(),
                        grant: Arc::new(()),
                    });
                    (key, (binding.clone(), service))
                })
            })
            .collect()
    }
}

impl Target {
    fn resolve(
        self: &Arc<Self>,
        state: &State,
        scope: &str,
        components: &ComponentBatch,
        startup_failures: &BTreeMap<&'static str, String>,
        children: &ChildSelections,
    ) -> Result<ResolvedSelection, PrepareError> {
        let parent = ParentView::capture(state, scope, self)?;
        self.policies.validate_types(&components.catalog)?;
        let prior = state.scopes.get(scope).and_then(|s| s.active.as_deref());
        let inherited = parent
            .as_ref()
            .map(|p| p.exports(self, prior))
            .unwrap_or_default();
        let health = state.scopes.get(scope).map(|s| &s.availability);
        let available = health.and_then(Availability::usable);
        let mut report = TargetReport {
            startup_failures: startup_failures.clone(),
            ..TargetReport::default()
        };
        let mut known = BTreeSet::new();
        for choice in &self.choices {
            if let Some(manifest) = components.catalog.manifest(&choice.id) {
                known.insert(manifest.id);
                if health.is_some_and(|a| a.faulted(manifest.id)) {
                    report.failed.push(manifest.id);
                }
            } else if choice.owner.is_none() {
                report.unregistered.push(choice.id.clone());
            }
        }
        let mut usable = available.unwrap_or(&known).clone();
        for id in report.failed.iter().chain(startup_failures.keys()) {
            usable.remove(id);
        }
        let mut blocked = BTreeSet::new();
        // Every unsuccessful pass permanently removes at least one candidate
        // from this resolution. A fresh report always restarts at first preference.
        loop {
            let mut idle = BTreeSet::new();
            let mut chosen = Vec::new();
            report.standby.clear();
            for group in &self.priorities {
                let eligible: Vec<_> = group
                    .iter()
                    .map(|id| {
                        known.contains(id.as_str())
                            && usable.contains(id.as_str())
                            && !blocked.contains(id.as_str())
                    })
                    .collect();
                let first = crate::rules::first_eligible(&eligible);
                for (index, id) in group.iter().enumerate() {
                    if first == index {
                        chosen.push(id.as_str());
                    } else {
                        report.standby.push(id.clone());
                        idle.insert(id.as_str());
                    }
                }
            }
            let mut current = report.clone();
            let (included, owners) =
                self.expand_children(&components.catalog, &idle, children, &mut current)?;
            let selected: Vec<_> = included
                .iter()
                .map(|c| ComponentSelection {
                    id: &c.id,
                    configuration: c.configuration.clone(),
                    routes: c.routes.clone(),
                })
                .collect();
            let mut selection = Kernel::resolve_in(components, &selected, Some(&inherited))?;
            selection.plan.attach(owners).map_err(PrepareError::Plan)?;
            let (plan, suspended) = selection.plan.resolve_available(&usable);
            // Resolve the earliest blocked provider in dependency order.
            // A downstream preferred choice may become usable as soon as
            // its own upstream switches. Do not demote both together.
            if let Some(id) = suspended
                .iter()
                .map(|s| s.component)
                .find(|id| chosen.contains(id))
            {
                blocked.insert(id);
                continue;
            }
            current.failed.retain(|id| {
                self.child_owner(id).is_none() || current.requested_children.contains_key(*id)
            });
            current.suspended = suspended;
            selection.plan = plan;
            self.policies.apply(
                &mut selection.plan,
                &components.catalog,
                parent
                    .as_ref()
                    .and_then(|p| p.generation.plan.policies.as_deref()),
            );
            selection.managed = Some(Managed {
                target: self.clone(),
                children: children.clone(),
                parent,
                report: current,
            });
            return Ok(selection);
        }
    }
}

// A host may withdraw an in-flight edit while factories prepare it. Never
// retain the callback in the durable target or invoke it under a kernel lock.
type PublicationCheck = Box<dyn Fn(&TargetReport) -> bool + Send + Sync>;

struct Request {
    check: Option<PublicationCheck>,
    scope: String,
    edit: Option<ChildEdit>,
    #[cfg(feature = "ctx")]
    fiber: Option<crate::service::scoped::Change>,
    #[cfg(feature = "ctx")]
    service: Option<crate::service::scoped::ServiceEdit>,
    target: Arc<Target>,
    base: Option<RegistrySnapshot>,
    approval: Option<AssemblyPreview>,
    retain: Vec<&'static str>,
}

impl Request {
    fn admit(&self, report: &TargetReport) -> Result<(), ReconcileError> {
        if self.check.as_ref().is_some_and(|check| !check(report)) {
            return Err(ReconcileError::Prepare(PrepareError::InvalidTarget(
                "host withdrew the candidate before publication".into(),
            )));
        }
        Ok(())
    }

    fn edits_registration(&self) -> bool {
        #[cfg(feature = "ctx")]
        {
            self.fiber.is_some() || self.service.is_some()
        }
        #[cfg(not(feature = "ctx"))]
        {
            false
        }
    }
}
#[cfg(feature = "ctx")]
impl crate::service::scoped::Change {
    pub(crate) async fn submit(self, owner: &TaskOwner, allow_async: bool) -> StartResult {
        let (kernel, request) = {
            let state = owner.state.upgrade().ok_or(PrepareError::StaleRegistry)?;
            let state = state.lock().expect("kernel state");
            let generation = state
                .current_owner(owner)
                .ok_or(PrepareError::StaleRegistry)?;
            if !generation.parents_current()
                || generation.provider_available(owner.manifest.id).is_err()
                || match self.install_revision() {
                    Some(base) => generation.revision != base,
                    None => !state
                        .fiber_frame(owner, &self.handle)
                        .is_some_and(|f| f.live()),
                }
            {
                return Err(PrepareError::StaleRegistry.into());
            }
            if !allow_async
                && generation
                    .resources
                    .lock()
                    .expect("assembly resources")
                    .as_ref()
                    .is_some_and(|r| r.needs_async_disposal(&self.handle))
            {
                return Err("asynchronous cleanup requires dispose_async()".into());
            }
            let mut request = state.scopes[owner.scope.as_ref()]
                .request(&owner.scope)
                .ok_or("local plugin changes require a managed target")?;
            if request.target.reviewed {
                return Err("changes to a reviewed target require a fresh preview".into());
            }
            request.fiber = Some(self);
            request.target = Arc::new((*request.target).clone());
            let core = state.runtime.upgrade().ok_or(PrepareError::StaleRegistry)?;
            (Kernel { core }, request)
        };
        kernel.drive_tree(request, allow_async).await?;
        Ok(())
    }
}

#[cfg(feature = "ctx")]
impl crate::service::scoped::ServiceEdit {
    pub(crate) async fn submit(self, owner: &TaskOwner) -> StartResult {
        let (kernel, request) = {
            let state = owner.state.upgrade().ok_or(PrepareError::StaleRegistry)?;
            let state = state.lock().expect("kernel state");
            let generation = state
                .current_owner(owner)
                .ok_or(PrepareError::StaleRegistry)?;
            if !generation.parents_current()
                || generation.revision != self.base
                || generation.provider_available(owner.manifest.id).is_err()
                || !state
                    .current_offer(owner, &self.offer.token)
                    .is_some_and(|(slot, _)| !slot.disposed)
            {
                return Err(PrepareError::StaleRegistry.into());
            }
            let mut request = state.scopes[owner.scope.as_ref()]
                .request(&owner.scope)
                .ok_or("dynamic services require a managed target")?;
            if request.target.reviewed {
                return Err("changes to a reviewed target require a fresh preview".into());
            }
            request.service = Some(self);
            request.target = Arc::new((*request.target).clone());
            let core = state.runtime.upgrade().ok_or(PrepareError::StaleRegistry)?;
            (Kernel { core }, request)
        };
        kernel.drive_tree(request, true).await?;
        Ok(())
    }
}

#[cfg(feature = "ctx")]
impl ResolvedSelection {
    fn apply_provisions(
        mut self,
        scope: Option<&Scope>,
        request: &Request,
    ) -> Result<Self, PrepareError> {
        let Some(scope) = scope else { return Ok(self) };
        let Some(current) = scope.active.as_ref() else {
            return Ok(self);
        };
        if !current.has_provisions {
            return Ok(self);
        }
        let retained: BTreeSet<_> = scope
            .changes(&self)
            .into_iter()
            .filter_map(|change| {
                if let ComponentChange::Retain(id) = change {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        let guard = current.resources.lock().expect("assembly resources");
        let slots = guard
            .as_ref()
            .and_then(|r| r.offers.as_ref())
            .expect("published service slots");
        let change = request.service.as_ref().map(|edit| &edit.offer);
        if change.is_some_and(|s| !retained.contains(s.owner())) {
            return Err(PrepareError::StaleRegistry);
        }
        let selected = slots
            .values()
            .filter(|s| retained.contains(s.owner()))
            .map(|slot| {
                change
                    .filter(|e| Arc::ptr_eq(&e.token, &slot.token))
                    .unwrap_or(slot)
            });
        if let Some((plan, suspended)) = self.plan.restrict_services(selected) {
            self.plan = plan;
            self.managed
                .as_mut()
                .expect("managed target")
                .report
                .suspended
                .extend(suspended);
        }
        Ok(self)
    }
}

type TreeJob = ServiceFuture<'static, Result<TargetReport, ReconcileError>>;

/// A caller may cancel a private proposal. Once the root has published, the
/// remaining child updates belong to the kernel. Move the same future once,
/// with its original freshness checks and without restarting the factory.
struct TreeWaiter {
    executor: Arc<AsyncTaskExecutor>,
    committed: Arc<AtomicBool>,
    job: Option<TreeJob>,
}

impl Drop for TreeWaiter {
    fn drop(&mut self) {
        if let Some(job) = self.job.take()
            && self.committed.load(Ordering::Acquire)
        {
            let _ = run_component(|| {
                (self.executor)(Box::pin(async move {
                    let _ = job.await;
                }));
                Ok(())
            });
        }
    }
}

// At most one pending refresh per active target. Re-read the current report
// when capacity returns. Never retain or replay a rejected host command.
pub(super) enum CapacityWait {
    LocalPreparation,
    GlobalPreparation(usize),
    Instances(Arc<Quota>, usize),
    Retirement,
}

impl CapacityWait {
    fn for_error(error: &ReconcileError, runtime: &Runtime, scope: &Scope) -> Option<Self> {
        match error {
            ReconcileError::Prepare(PrepareError::ScopePreparationLimit { .. }) => {
                Some(Self::LocalPreparation)
            }
            ReconcileError::Prepare(PrepareError::PreparationLimit(limit)) => {
                Some(Self::GlobalPreparation(*limit))
            }
            ReconcileError::Prepare(PrepareError::ScopeInstanceLimit {
                requested, limit, ..
            }) if requested <= limit => {
                Some(Self::Instances(scope.instance_quota.clone(), *requested))
            }
            ReconcileError::Prepare(PrepareError::KernelInstanceLimit { requested, limit })
                if requested <= limit =>
            {
                Some(Self::Instances(runtime.instance_quota.clone()?, *requested))
            }
            ReconcileError::Commit(CommitError::RetirementBacklog { .. }) => Some(Self::Retirement),
            _ => None,
        }
    }

    fn ready(&self, scope: &Scope, preparing: usize) -> bool {
        match self {
            Self::LocalPreparation => scope.preparing < scope.limits.preparations.get(),
            Self::GlobalPreparation(limit) => preparing < *limit,
            Self::Instances(quota, demand) => {
                crate::rules::reserve(quota.in_use(), *demand, quota.limit()).is_some()
            }
            Self::Retirement => scope.retired.len() < scope.limits.retired_assemblies.get(),
        }
    }
}

/// Failure is recorded immediately. Recovery starts only after the failing
/// task has returned all slots and dependency pins. It never owns the host.
pub(crate) struct Recovery {
    runtime: Weak<Runtime>,
    executor: Option<Arc<AsyncTaskExecutor>>,
    request: Request,
}

impl Recovery {
    pub(crate) fn run(self) {
        let Self {
            runtime,
            executor,
            request,
        } = self;
        let Some(core) = runtime.upgrade() else {
            return;
        };
        let kernel = Kernel { core };
        let requires_executor = executor.is_some() && {
            let state = kernel.core.state.lock().expect("kernel state");
            let catalog = kernel.registered_components();
            state.tree(&request.scope).iter().any(|name| {
                state.scopes[name]
                    .active
                    .as_ref()
                    .and_then(|g| g.managed.as_ref())
                    .is_some_and(|m| {
                        m.target.choices.iter().any(|choice| {
                            catalog
                                .factories
                                .get(choice.id.as_str())
                                .is_some_and(|factory| {
                                    matches!(factory.start, FactoryStart::Async(_))
                                })
                        })
                    })
            })
        };
        if requires_executor && let Some(dispatch) = executor {
            let _ = run_component(|| {
                dispatch(Box::pin(async move {
                    if let Some(core) = runtime.upgrade() {
                        let _ = Kernel { core }.drive_tree_inner(request, true, None).await;
                    }
                }));
                Ok(())
            });
        } else {
            let _ = poll_synchronous(kernel.drive_tree(request, false));
        }
    }
}

impl Scope {
    pub(super) fn manages_retirement(&self) -> bool {
        self.phase == ScopePhase::Open
            && self
                .active
                .as_ref()
                .and_then(|g| g.managed.as_ref())
                .is_some_and(|m| !m.target.reviewed)
    }

    pub(super) fn recover_after_failure(
        &mut self,
        name: &str,
        fault: &'static str,
        runtime: &Weak<Runtime>,
        executor: &Option<Arc<AsyncTaskExecutor>>,
    ) -> Option<Recovery> {
        let request = self.request(name)?;
        // Never turn an observation sent before this failure into a restart.
        self.observations_applied = self.observations_issued;
        // For a host-reviewed layout, no new selection is approved by the
        // failure itself. Keep it withdrawn until the host submits its decision.
        if request.target.reviewed {
            return None;
        }
        self.availability.fail(fault);
        self.managed_failure = Some(format!("{fault} failed, waiting for reassembly"));
        Some(Recovery {
            runtime: runtime.clone(),
            executor: executor.clone(),
            request,
        })
    }

    fn request(&self, name: &str) -> Option<Request> {
        if self.phase != ScopePhase::Open {
            return None;
        }
        let managed = self.active.as_ref()?.managed.as_ref()?;
        Some(Request {
            check: None,
            scope: name.to_owned(),
            edit: None,
            #[cfg(feature = "ctx")]
            fiber: None,
            #[cfg(feature = "ctx")]
            service: None,
            target: managed.target.clone(),
            base: self.registry(name),
            approval: None,
            retain: Vec::new(),
        })
    }

    fn follows(&self, parent: &Scope) -> bool {
        self.active
            .as_ref()
            .and_then(|g| g.managed.as_ref())
            .and_then(|m| m.target.parent.as_ref())
            .is_some_and(|link| parent.matches_incarnation(&link.incarnation))
    }
}

impl State {
    pub(super) fn capacity_recoveries(&mut self) -> Vec<Recovery> {
        let mut ready = Vec::new();
        for (name, scope) in &mut self.scopes {
            if scope
                .capacity_wait
                .as_ref()
                .is_some_and(|wait| wait.ready(scope, self.preparing))
            {
                scope.capacity_wait = None;
                if let Some(request) = scope.request(name) {
                    ready.push(Recovery {
                        runtime: self.runtime.clone(),
                        executor: self.async_task_executor.clone(),
                        request,
                    });
                }
            }
        }
        ready
    }

    pub(super) fn invalidate_catalog(&mut self, changed: &BTreeSet<&str>, wakes: &mut WakeBatch) {
        for scope in self.scopes.values_mut() {
            // Serial numbers never repeat within a scope. Removing a reservation
            // catches remove/re-add even if the final names have not changed.
            scope.catalog_watches.retain(|serial, keys| {
                let valid = !changed.iter().any(|id| keys.contains(*id));
                if !valid
                    && let Some(i) = scope
                        .startup_waiters
                        .iter()
                        .position(|w| w.serial == *serial)
                {
                    wakes.push(scope.startup_waiters.swap_remove(i).waker);
                }
                valid
            });
        }
    }

    fn tree(&self, name: &str) -> Vec<String> {
        let mut names = vec![name.to_owned()];
        let mut index = 0;
        while index < names.len() {
            let Some(parent) = self.scopes.get(&names[index]) else {
                return Vec::new();
            };
            let children: Vec<_> = self
                .scopes
                .iter()
                .filter(|(_, s)| s.follows(parent))
                .map(|(name, _)| name.clone())
                .collect();
            names.extend(children);
            index += 1;
        }
        names
    }

    pub(super) fn close_tree(&mut self, name: &str, wakes: &mut WakeBatch) -> ScopeClosure {
        let mut report = ScopeClosure::Closed;
        for name in self.tree(name).into_iter().rev() {
            let scope = self.scopes.get_mut(&name).expect("scope tree");
            report = scope.close(wakes);
            scope.event_waits.wake_all(wakes);
        }
        self.wake_stale_children(wakes);
        report
    }

    pub(super) fn wake_stale_children(&mut self, wakes: &mut WakeBatch) {
        for scope in self.scopes.values_mut() {
            for waiter in scope.startup_waiters.extract_if(.., |waiter| {
                waiter
                    .ancestors
                    .iter()
                    .any(|epoch| epoch.strong_count() == 0)
            }) {
                wakes.push(waiter.waker);
            }
        }
    }
}

type Reservation = (ResolvedSelection, Preparation);

impl Kernel {
    /// Review an exact host layout plus a finite set of delegated child slots
    /// and service policies. Mandatory roots must all be runnable. The closure
    /// cannot replace a root, redirect a required slot, or add an ancestor.
    /// Commit with commit_target_preview or commit_target_preview_preserving.
    pub fn preview_extended_at(
        &self,
        snapshot: &RegistrySnapshot,
        roots: &[ComponentSelection<'_>],
        configure: impl FnOnce(Target) -> Target,
    ) -> Result<AssemblyPreview, PrepareError> {
        let expected = Target::new(roots);
        let mut target = configure(expected.clone());
        target.validate()?;
        let actual = target
            .choices
            .iter()
            .filter(|choice| choice.owner.is_none());
        if target.parent.is_some()
            || !target.priorities.is_empty()
            || actual.clone().count() != expected.choices.len()
            || !actual.zip(&expected.choices).all(|(a, b)| a.same_slot(b))
        {
            return Err(PrepareError::InvalidTarget(
                "extensions cannot replace the host layout".into(),
            ));
        }
        let prior = {
            let state = self.core.state.lock().expect("kernel state");
            state
                .scopes
                .get(&snapshot.scope)
                .filter(|s| s.matches_registry(snapshot))
                .ok_or(PrepareError::StaleRegistry)?
                .active
                .as_ref()
                .and_then(|g| g.managed.as_ref())
                .map(|m| m.target.clone())
        };
        if let Some(old) = prior {
            target.normalize(&old)?;
        }
        let target = Arc::new(target);
        let selection = {
            let state = self.core.state.lock().expect("kernel state");
            target.resolve_children(
                &state,
                &snapshot.scope,
                &self.registered_components(),
                &BTreeMap::new(),
                None,
            )?
        };
        for root in roots {
            if selection.plan.dependencies(root.id).is_none() {
                return Err(PrepareError::InvalidTarget(format!(
                    "required root {} is not ready",
                    root.id
                )));
            }
        }
        self.preview_selection_at(snapshot, selection)
    }

    /// Make a strictly validated root preview the continuing target of its scope.
    /// A host using previews owns its retirement reporting, just like commit().
    /// Revalidate the exact factory identities and plan approved by the host.
    pub fn commit_target_preview(&self, preview: AssemblyPreview) -> Result<u64, ReconcileError> {
        self.commit_target_preview_preserving(preview, &[])
    }

    /// Protect stateful instances approved by the host. An automatic update
    /// may withdraw a failed owner, but cannot replace or forget it. An explicit
    /// new target or preview is the host's next decision about migration.
    pub fn commit_target_preview_preserving(
        &self,
        preview: AssemblyPreview,
        retain: &[&'static str],
    ) -> Result<u64, ReconcileError> {
        if let Some(id) = retain
            .iter()
            .find(|id| preview.plan.dependencies(id).is_none())
        {
            return Err(ReconcileError::Prepare(PrepareError::InvalidTarget(
                format!("protected component {id} is absent from the approved plan"),
            )));
        }
        let mut target = if let Some(target) = &preview.target {
            // Delegation is explicit in an extended preview. Keep these grants
            // and the intercept rules instead of flattening the active subset.
            (**target).clone()
        } else {
            let selected: Vec<_> = preview
                .plan
                .startup_order()
                .iter()
                .map(|&id| ComponentSelection {
                    id,
                    configuration: preview.configurations.get(id).cloned(),
                    routes: preview.plan.routes.get(id).cloned().unwrap_or_default(),
                })
                .collect();
            let mut target = Target::new(&selected);
            target.reviewed = true;
            target
        };
        target.retain_on_refresh.extend(retain);
        let base = self
            .registry(&preview.scope)
            .ok_or(ReconcileError::Prepare(PrepareError::StaleRegistry))?;
        let request = Request {
            check: None,
            scope: preview.scope.clone(),
            edit: None,
            #[cfg(feature = "ctx")]
            fiber: None,
            #[cfg(feature = "ctx")]
            service: None,
            base: Some(base),
            target: Arc::new(target),
            approval: Some(preview),
            retain: Vec::new(),
        };
        Ok(poll_synchronous(self.drive_tree(request, false))?.revision)
    }

    /// Submit the whole desired assembly once. Availability reports and future
    /// registrations then drive this scope and the descendants that inherit it.
    pub fn set_target(&self, scope: &str, target: Target) -> Result<TargetReport, ReconcileError> {
        poll_synchronous(self.submit_target(scope, target, false, None, None))
    }

    /// Asynchronous equivalent for targets that use asynchronous startup factories.
    /// With a host executor, dropping the waiter after publication transfers
    /// outstanding child refreshes to that executor. Before publication the
    /// private candidate is discarded.
    pub async fn set_target_async(
        &self,
        scope: &str,
        target: Target,
    ) -> Result<TargetReport, ReconcileError> {
        self.submit_target(scope, target, true, None, None).await
    }

    /// Apply a host edit only while its original permission is valid. The
    /// check runs outside kernel locks on each proposed result, including an
    /// unchanged selection. It must be fast, side-effect free and thread safe.
    /// A negative check discards the private candidate; its factories may
    /// already have run. Once admitted, a later revocation needs withdrawal
    /// by the host. Descendant refreshes and future edits use their own rules.
    pub async fn set_target_checked_async(
        &self,
        scope: &str,
        target: Target,
        check: impl Fn(&TargetReport) -> bool + Send + Sync + 'static,
    ) -> Result<TargetReport, ReconcileError> {
        self.submit_target(scope, target, true, None, Some(Box::new(check)))
            .await
    }

    /// Apply an operator's target against this registry view only if the exact
    /// listed components would be retained. Later recovery is independent of
    /// this edit's constraint. Indirect dependency restarts count as changes.
    pub async fn set_target_retaining_at(
        &self,
        snapshot: &RegistrySnapshot,
        target: Target,
        retain: &[&'static str],
    ) -> Result<TargetReport, ReconcileError> {
        self.submit_target(
            snapshot.scope(),
            target,
            true,
            Some((snapshot, retain)),
            None,
        )
        .await
    }

    /// Immediately revoke selected entries and their required dependents,
    /// even when an earlier generation still occupies the last retirement
    /// slot. The host must subsequently publish a target omitting those
    /// entries before it can grant them again. Health reports do not renew
    /// permissions. Only a snapshot of the current managed scope is accepted.
    pub fn revoke_components_at(
        &self,
        snapshot: &RegistrySnapshot,
        ids: &[&'static str],
    ) -> Result<ScopeStatus, AvailabilityError> {
        let mut wakes = WakeBatch::default();
        let mut state = self.core.state.lock().expect("kernel state");
        let name = snapshot.scope();
        let scope = state
            .scopes
            .get_mut(name)
            .filter(|s| s.matches_registry(snapshot))
            .ok_or(AvailabilityError::StaleScope)?;
        let active = scope.active.as_ref().ok_or(AvailabilityError::StaleScope)?;
        let target = &active
            .managed
            .as_ref()
            .ok_or(AvailabilityError::StaleScope)?
            .target;
        let held: BTreeSet<_> = ids
            .iter()
            .copied()
            .filter(|id| target.contains_component(id) && !scope.availability.revoked(id))
            .collect();
        if held.is_empty() {
            return Ok(scope.status());
        }
        let revision = crate::rules::successor(scope.revision())
            .ok_or(AvailabilityError::RevisionExhausted)?;
        let withdraw = |generation: &Generation, wakes: &mut WakeBatch| {
            let mut activity = generation.gate.state.lock().expect("call gate");
            let removed = generation.new_withdrawals(|id| !held.contains(id), &activity);
            generation.withdraw(&mut activity, &removed, wakes);
            removed
        };
        let removed = withdraw(active, &mut wakes);
        for old in &scope.retired {
            withdraw(&old.generation, &mut wakes);
        }
        for id in held {
            scope.availability.revoke(id);
        }
        scope.record(
            CommitEvent {
                scope: name.into(),
                revision,
                components: scope.status().components,
                change: ScopeChange::Withdrawal(removed),
            },
            &mut wakes,
        );
        scope.event_waits.wake_revision(&mut wakes);
        let status = scope.status();
        state.propagate_withdrawals(&mut wakes);
        state.wake_stale_children(&mut wakes);
        state.events_changed.notify_all();
        Ok(status)
    }

    /// Status includes pending registrations and missing required services.
    pub fn target_report(&self, name: &str) -> Option<TargetReport> {
        let state = self.core.state.lock().expect("kernel state");
        let scope = state.scopes.get(name)?;
        let active = scope.active.as_ref()?;
        let mut report = active.managed.as_ref()?.report.clone();
        report.stale_parent = !active.parents_current();
        report.revision = scope.revision();
        report.last_error = scope.managed_failure.clone();
        report.waiting_for_capacity = scope.capacity_wait.is_some();
        report.last_reclamation_failure = scope.last_reclamation_failure.clone();
        Some(report)
    }

    async fn submit_target(
        &self,
        name: &str,
        mut target: Target,
        allow_async: bool,
        constraint: Option<(&RegistrySnapshot, &[&'static str])>,
        check: Option<PublicationCheck>,
    ) -> Result<TargetReport, ReconcileError> {
        target.validate().map_err(ReconcileError::Prepare)?;
        let (base, old) = {
            let state = self.core.state.lock().expect("kernel state");
            let scope = state.scopes.get(name);
            if let Some((snapshot, _)) = constraint
                && !scope.is_some_and(|s| s.matches_registry(snapshot))
            {
                return Err(ReconcileError::Prepare(PrepareError::StaleRegistry));
            }
            let base = scope.and_then(|scope| scope.registry(name));
            let old = scope
                .and_then(|scope| scope.active.as_ref())
                .and_then(|g| g.managed.as_ref())
                .map(|m| m.target.clone());
            (base, old)
        };
        if let Some(previous) = old {
            target
                .normalize(&previous)
                .map_err(ReconcileError::Prepare)?;
        }
        let request = Request {
            check,
            scope: name.to_owned(),
            edit: None,
            #[cfg(feature = "ctx")]
            fiber: None,
            #[cfg(feature = "ctx")]
            service: None,
            base,
            target: Arc::new(target),
            approval: None,
            retain: constraint.map_or_else(Vec::new, |(_, ids)| ids.to_vec()),
        };
        self.drive_tree(request, allow_async).await
    }

    fn reserve_target(
        &self,
        request: &Request,
        startup_failures: &BTreeMap<&'static str, String>,
        refresh_stale: bool,
    ) -> Result<(TargetReport, Option<Reservation>), PrepareError> {
        let name = request.scope.as_str();
        let mut state = self.core.state.lock().expect("kernel state");
        let scope = state.scopes.get(name);
        if let Some(scope) = scope {
            scope.check_open(name)?;
        }
        if match &request.base {
            Some(base) => !scope.is_some_and(|s| s.matches_registry(base)),
            None => scope.is_some_and(|scope| scope.registry(name).is_some()),
        } {
            return Err(PrepareError::StaleRegistry);
        }

        let registered = self.registered_components();
        if let Some(approval) = &request.approval {
            Self::check_preview(&state, approval, &registered)?;
            if scope
                .and_then(|s| s.active.as_ref())
                .is_some_and(|g| g.bindings.parent.is_some())
            {
                return Err(PrepareError::InvalidTarget(
                    "a flat preview cannot replace a child scope".to_owned(),
                ));
            }
        }
        let selection = request.target.resolve_children(
            &state,
            name,
            &registered,
            startup_failures,
            request.edit.as_ref(),
        )?;
        #[cfg(feature = "ctx")]
        let selection = selection.apply_provisions(scope, request)?;
        // An explicit change without a viable replacement must keep the
        // previous working assembly. A stale child has no such current view.
        if !refresh_stale {
            for (&id, reason) in startup_failures {
                if !request.target.priorities.iter().any(|group| {
                    group.iter().any(|item| item == id)
                        && group
                            .iter()
                            .any(|item| selection.plan.dependencies(item).is_some())
                }) {
                    return Err(PrepareError::Component {
                        id,
                        reason: reason.clone(),
                        cleanup: Vec::new(),
                    });
                }
            }
        }
        let mut retain = request
            .retain
            .iter()
            .chain(
                request
                    .target
                    .retain_on_refresh
                    .iter()
                    .filter(|_| request.approval.is_none()),
            )
            .peekable();
        if retain.peek().is_some() {
            let changes = scope
                .ok_or(PrepareError::StaleRegistry)?
                .changes(&selection);
            for &id in retain {
                if !changes.contains(&ComponentChange::Retain(id)) {
                    return Err(PrepareError::RetentionRequired(id));
                }
            }
        }
        if let Some(approval) = &request.approval
            && (selection.plan != approval.plan
                || scope
                    .expect("validated preview")
                    .changes(&selection)
                    .as_slice()
                    != approval.changes())
        {
            return Err(PrepareError::StaleRegistry);
        }
        let desired = selection.managed.as_ref().expect("managed selection");
        let mut report = desired.report.clone();
        if let Some(scope) = scope
            && let Some(active) = &scope.active
            && active.parents_current()
            && let Some(current) = &active.managed
            && desired.target.same_as(&current.target)
            && desired.children == current.children
            && desired.report == current.report
            && !request.edits_registration()
            && scope.matches_selection(&selection)
        {
            report.revision = scope.revision();
            let current = state.scopes.get_mut(name).expect("known scope");
            current.managed_failure = None;
            current.capacity_wait = None;
            return Ok((report, None));
        }
        // Include suspended providers and unselected alternatives in the
        // freshness check. Recovery during preparation must invalidate the plan.
        let basis = scope.map(|s| {
            let all: Vec<_> = desired
                .watched()
                .filter_map(|c| registered.catalog.manifest(&c.id).map(|m| m.id))
                .collect();
            s.availability.capture(&all)
        });
        let mut work = self.reserve_preparation(&mut state, name, &selection, basis)?;
        work.retain.clone_from(&request.retain);
        #[cfg(feature = "ctx")]
        let work = {
            let mut work = work;
            if let Some(edit) = &request.fiber {
                work.resources.edit_fiber(edit.clone());
            }
            if let Some(edit) = &request.service
                && !work.resources.replace_offer(&edit.offer)
            {
                // Release the candidate and its permits outside the state lock.
                drop(state);
                return Err(PrepareError::StaleRegistry);
            }
            work
        };
        Ok((report, Some((selection, work))))
    }

    async fn drive_one(
        &self,
        request: &Request,
        allow_async: bool,
    ) -> Result<TargetReport, ReconcileError> {
        let refresh_stale = request.target.parent.is_some() && {
            let state = self.core.state.lock().expect("kernel state");
            state
                .scopes
                .get(&request.scope)
                .and_then(|s| s.active.as_ref())
                .is_some_and(|g| {
                    !g.parents_current()
                        && g.managed
                            .as_ref()
                            .is_some_and(|m| Arc::ptr_eq(&m.target, &request.target))
                })
        };
        let mut failed = BTreeMap::new();
        loop {
            match self
                .attempt_target(request, allow_async, &failed, refresh_stale)
                .await
            {
                Err(ReconcileError::Prepare(PrepareError::TargetChanged))
                    if request.approval.is_none() =>
                {
                    failed.clear();
                }
                Err(ReconcileError::Commit(CommitError::TargetChanged { cleanup }))
                    if request.approval.is_none() && cleanup.is_empty() =>
                {
                    failed.clear();
                }
                Err(ReconcileError::Prepare(PrepareError::Component {
                    id,
                    reason,
                    cleanup,
                })) if !request.edits_registration()
                    && crate::rules::can_retry(
                        cleanup.is_empty(),
                        request.target.reviewed,
                        failed.contains_key(id),
                        refresh_stale,
                        request
                            .target
                            .priorities
                            .iter()
                            .flatten()
                            .any(|name| name == id),
                    ) =>
                {
                    // Rollback finished. Exclude exactly one failed choice.
                    // Re-resolving suspends its required consumers as a unit.
                    failed.insert(id, reason);
                }
                result => return result,
            }
        }
    }

    async fn attempt_target(
        &self,
        request: &Request,
        allow_async: bool,
        startup_failures: &BTreeMap<&'static str, String>,
        refresh_stale: bool,
    ) -> Result<TargetReport, ReconcileError> {
        let (mut report, reservation) = self
            .reserve_target(request, startup_failures, refresh_stale)
            .map_err(ReconcileError::Prepare)?;
        if let Some((selection, preparation)) = reservation {
            let prepared = self
                .prepare_plan_async(&request.scope, selection, preparation, None, allow_async)
                .await
                .map_err(ReconcileError::Prepare)?;
            #[cfg(feature = "ctx")]
            if let Some(managed) = &prepared.generation.managed {
                report.suspended.clone_from(&managed.report.suspended);
            }
            request.admit(&report)?;
            report.revision = self.commit(prepared).map_err(ReconcileError::Commit)?;
        } else {
            request.admit(&report)?;
        }
        Ok(report)
    }

    async fn reap_targets(
        &self,
        identities: &BTreeMap<String, Weak<()>>,
        allow_async: bool,
    ) -> Vec<RetiredAssembly> {
        if identities.is_empty() {
            return Vec::new();
        }
        let op = self.collect_retirements(Duration::ZERO, |name, scope| {
            identities
                .get(name)
                .is_some_and(|id| scope.matches_incarnation(id))
        });
        let report = if allow_async {
            op.await
        } else {
            crate::context::wait_cleanup(op)
        };
        let issues: Vec<_> = report
            .cleaned
            .into_iter()
            .filter(|retired| {
                !retired.failures.is_empty()
                    || !retired.task_failures.is_empty()
                    || retired.omitted_task_failures > 0
            })
            .collect();
        if !issues.is_empty() {
            let mut state = self.core.state.lock().expect("kernel state");
            for retired in &issues {
                if let Some(scope) = state.scopes.get_mut(&retired.scope)
                    && scope.matches_incarnation(&identities[&retired.scope])
                {
                    scope.managed_failure = Some(format!(
                        "retired revision {}: {} cleanup and {} task failures",
                        retired.revision,
                        retired.failures.len(),
                        retired.task_failures.len() + retired.omitted_task_failures
                    ));
                }
            }
        }
        issues
    }

    // No plugin code runs under the state lock. Even if one child fails, refresh
    // its independent siblings. Stale children cannot admit calls on old bindings.
    async fn drive_tree(
        &self,
        root: Request,
        allow_async: bool,
    ) -> Result<TargetReport, ReconcileError> {
        if allow_async && !root.target.reviewed {
            let transfer = {
                let state = self.core.state.lock().expect("kernel state");
                state.async_task_executor.clone().map(|executor| {
                    let refreshing = state
                        .scopes
                        .get(&root.scope)
                        .and_then(|s| s.active.as_ref())
                        .and_then(|g| g.managed.as_ref())
                        .is_some_and(|m| Arc::ptr_eq(&m.target, &root.target));
                    (executor, refreshing)
                })
            };
            if let Some((executor, refreshing)) = transfer {
                let kernel = Kernel {
                    core: self.core.clone(),
                };
                let committed = Arc::new(AtomicBool::new(refreshing));
                let flag = committed.clone();
                let mut waiter = TreeWaiter {
                    executor,
                    committed,
                    job: Some(Box::pin(async move {
                        kernel.drive_tree_inner(root, true, Some(&flag)).await
                    })),
                };
                let result = waiter.job.as_mut().expect("owned tree update").await;
                waiter.job = None;
                return result;
            }
        }
        self.drive_tree_inner(root, allow_async, None).await
    }

    async fn drive_tree_inner(
        &self,
        root: Request,
        allow_async: bool,
        continuation: Option<&AtomicBool>,
    ) -> Result<TargetReport, ReconcileError> {
        // Work that was busy at a previous switch may now be idle. Release
        // capacity before attempting to reserve the next generation.
        // A synchronous local withdrawal must never block an executor thread
        // on a different registration's suspended cleanup. A pending sweep
        // parks its own lease and the async collector can resume it.
        #[cfg(feature = "ctx")]
        let poll_cleanup = allow_async || root.fiber.is_some();
        #[cfg(not(feature = "ctx"))]
        let poll_cleanup = allow_async;
        let collect = !root.target.reviewed;
        let mut reclaim = BTreeMap::new();
        if collect && let Some(base) = &root.base {
            let state = self.core.state.lock().expect("kernel state");
            if state
                .scopes
                .get(&root.scope)
                .is_some_and(|s| s.matches_registry(base))
            {
                for name in state.tree(&root.scope) {
                    let scope = &state.scopes[&name];
                    if !scope.retired.is_empty() {
                        reclaim.insert(name, Arc::downgrade(&scope.identity));
                    }
                }
            }
        }
        let mut issues = self.reap_targets(&reclaim, poll_cleanup).await;
        reclaim.clear();
        let mut pending = VecDeque::from([root]);
        let mut result = None;
        let mut failure = None;
        let mut visited = BTreeSet::new();
        while let Some(request) = pending.pop_front() {
            if !visited.insert(request.scope.clone()) {
                continue;
            }
            let report = self.drive_one(&request, allow_async).await;
            let mut state = self.core.state.lock().expect("kernel state");
            match report {
                Err(error) => {
                    let preparing = state.preparing;
                    if let Some(scope) = state.scopes.get_mut(&request.scope)
                        && request
                            .base
                            .as_ref()
                            .is_some_and(|s| scope.matches_registry(s))
                    {
                        scope.managed_failure = Some(error.to_string());
                        if !request.target.reviewed
                            && scope
                                .active
                                .as_ref()
                                .and_then(|g| g.managed.as_ref())
                                .is_some_and(|m| Arc::ptr_eq(&m.target, &request.target))
                        {
                            let wait = CapacityWait::for_error(&error, &self.core, scope);
                            // Recheck and enqueue under the state lock. A slot
                            // released between rejection and this point is not lost.
                            if wait.as_ref().is_some_and(|w| w.ready(scope, preparing)) {
                                scope.capacity_wait = None;
                                visited.remove(&request.scope);
                                pending.push_front(request);
                                continue;
                            }
                            scope.capacity_wait = wait;
                        }
                    }
                    if result.is_none() {
                        if !issues.is_empty() {
                            return Err(ReconcileError::Reclamation {
                                published: false,
                                issues,
                                cause: Some(Box::new(error)),
                            });
                        }
                        return Err(error);
                    }
                    failure.get_or_insert_with(|| ReconcileError::Descendant {
                        scope: request.scope.clone(),
                        cause: Box::new(error),
                    });
                }
                Ok(report) => {
                    if result.is_some()
                        && let Some((&id, reason)) = report.startup_failures.first_key_value()
                    {
                        failure.get_or_insert_with(|| ReconcileError::Descendant {
                            scope: request.scope.clone(),
                            cause: Box::new(ReconcileError::Prepare(PrepareError::Component {
                                id,
                                reason: reason.clone(),
                                cleanup: Vec::new(),
                            })),
                        });
                    }
                    if let Some(scope) = state.scopes.get(&request.scope)
                        && scope.revision() == report.revision
                    {
                        if collect && !scope.retired.is_empty() {
                            reclaim.insert(request.scope.clone(), Arc::downgrade(&scope.identity));
                        }
                        pending.extend(
                            state
                                .scopes
                                .iter()
                                .filter(|(_, s)| s.follows(scope))
                                .filter_map(|(name, s)| s.request(name)),
                        );
                    }
                    if result.is_none() {
                        if let Some(started) = continuation {
                            started.store(true, Ordering::Release);
                        }
                        result = Some(report)
                    }
                }
            }
        }
        // At this point ReapBatch can take over directly on cancellation.
        if let Some(started) = continuation {
            started.store(false, Ordering::Release);
        }
        issues.extend(self.reap_targets(&reclaim, poll_cleanup).await);
        if !issues.is_empty() {
            return Err(ReconcileError::Reclamation {
                published: true,
                issues,
                cause: failure.map(Box::new),
            });
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(result.expect("root processed")),
        }
    }

    pub(super) async fn registered_targets(&self, changed: &BTreeSet<&str>, allow_async: bool) {
        let requests: Vec<_> = {
            let state = self.core.state.lock().expect("kernel state");
            state
                .scopes
                .iter()
                .filter_map(|(name, scope)| {
                    let managed = scope.active.as_ref()?.managed.as_ref()?;
                    if managed
                        .watched()
                        .any(|choice| changed.contains(choice.id.as_str()))
                    {
                        scope.request(name)
                    } else {
                        None
                    }
                })
                .collect()
        };
        for request in requests {
            // Errors stay visible through target_report without undoing the catalog update.
            let _ = self.drive_tree(request, allow_async).await;
        }
    }

    pub(super) async fn refresh_report(
        &self,
        name: &str,
        incarnation: &Weak<()>,
        allow_async: bool,
    ) -> Result<ScopeStatus, AvailabilityError> {
        let request = {
            let state = self.core.state.lock().expect("kernel state");
            let scope = state
                .scopes
                .get(name)
                .filter(|s| s.matches_incarnation(incarnation))
                .ok_or(AvailabilityError::StaleScope)?;
            let Some(request) = scope.request(name) else {
                return Ok(scope.status());
            };
            request
        };
        self.drive_tree(request, allow_async)
            .await
            .map_err(|e| AvailabilityError::Reconcile(Box::new(e)))?;
        let state = self.core.state.lock().expect("kernel state");
        state
            .scopes
            .get(name)
            .filter(|s| s.matches_incarnation(incarnation))
            .map(Scope::status)
            .ok_or(AvailabilityError::StaleScope)
    }
}
