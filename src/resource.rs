use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use crate::TopicId;
use crate::configuration::{Configuration, Configurations};
use crate::exclusive::ExclusiveLease;
use crate::inline_event::{Listener, ListenerEntry, Listeners};
use crate::quota::InstancePermits;
use crate::runtime::run_component;
use crate::service::{Binding, Bindings, Cleanup, ServiceAccess, Started};
use crate::task::{InstanceId, TaskOwner};
use crate::{
    CallContext, CleanupFailure, ComponentChange, Manifest, Plan, RestartReason, ServiceKey,
};

pub(crate) type Owners = BTreeMap<&'static str, Arc<TaskOwner>>;

// Every owner of an instance also owns its dependencies. Releasing ownership
// in reverse order keeps dependencies available to the last owner's cleanup.
pub(crate) struct Resources {
    #[cfg(feature = "ctx")]
    pub(crate) offers: Option<Box<crate::service::scoped::Offers>>,
    #[cfg(feature = "ctx")]
    pub(crate) fibers: crate::service::scoped::Activations,
    order: Vec<&'static str>,
    instances: BTreeMap<&'static str, Arc<Instance>>,
    pub(crate) bindings: Bindings,
}

// A private candidate has no public retirement to resume later. If the host
// abandons a rollback, finish the exact pending operation before its borrowed
// dependencies or exclusive lease can disappear.
struct Rollback<'a>(Option<crate::ServiceFuture<'a, Vec<CleanupFailure>>>);

impl Drop for Rollback<'_> {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            crate::context::wait_cleanup(job);
        }
    }
}

struct Instance {
    #[cfg(feature = "ctx")]
    local: crate::service::scoped::Local,
    contributions: Vec<std::sync::Weak<crate::context::Contribution>>,
    manifest: Arc<Manifest>,
    bindings: BTreeMap<ServiceKey, Arc<Binding>>,
    cleanup: Mutex<Vec<Cleanup>>,
    listeners: Vec<Arc<Listener>>,
    task_owner: Arc<TaskOwner>,
    configuration: Option<Arc<()>>,
    exclusive: Option<ExclusiveLease>,
    _capacity: InstancePermits,
}

impl Resources {
    #[cfg(feature = "ctx")]
    pub(crate) fn fiber_frame(
        &self,
        fiber: &crate::Fiber,
    ) -> Option<crate::service::scoped::Frame> {
        self.fibers.frame(fiber)
    }
    #[cfg(feature = "ctx")]
    pub(crate) fn needs_async_disposal(&self, fiber: &crate::Fiber) -> bool {
        self.fibers.needs_async_disposal(fiber)
    }
    #[cfg(feature = "ctx")]
    pub(crate) fn edit_fiber(&mut self, edit: crate::service::scoped::Change) {
        self.fibers.edit(edit);
    }
    pub(crate) fn new(order: Vec<&'static str>, plan: &Plan) -> Self {
        Self {
            #[cfg(feature = "ctx")]
            fibers: Default::default(),
            #[cfg(feature = "ctx")]
            offers: None,
            order,
            instances: BTreeMap::new(),
            bindings: Bindings::new(plan),
        }
    }

    fn insert(&mut self, instance: Arc<Instance>) {
        #[cfg(feature = "ctx")]
        self.bindings.spaces.extend(&instance.local);
        self.bindings.services.extend(
            instance
                .bindings
                .iter()
                .map(|(&id, binding)| (id, Arc::downgrade(binding))),
        );
        self.instances.insert(instance.manifest.id, instance);
    }

    pub(crate) fn inherit(&mut self, parent: &Arc<crate::runtime::ParentView>, plan: &Plan) {
        self.bindings.parent = Some(parent.clone());
        for binding in plan.bindings() {
            let key = binding.key();
            if plan.inherited_from(key).is_some() {
                self.bindings
                    .services
                    .insert(key, parent.generation.bindings.services[&key].clone());
            }
        }
    }

    pub(crate) fn start(
        &mut self,
        started: Started,
        task_owner: Arc<TaskOwner>,
        configuration: Option<&Configuration>,
        exclusive: Option<ExclusiveLease>,
        capacity: InstancePermits,
    ) {
        #[cfg(feature = "ctx")]
        let started = {
            let mut started = started;
            started
                .local
                .extract(&mut started.bindings, &mut self.offers, &mut self.bindings);
            started
        };
        self.insert(Arc::new(Instance {
            #[cfg(feature = "ctx")]
            local: started.local,
            contributions: started.contributions,
            manifest: started.manifest,
            bindings: started.bindings,
            cleanup: Mutex::new(started.cleanup),
            listeners: started.listeners,
            task_owner,
            configuration: configuration.map(|configuration| configuration.identity.clone()),
            exclusive,
            _capacity: capacity,
        }));
    }

    pub(crate) fn contains(&self, component: &str) -> bool {
        self.instances.contains_key(component)
    }

    #[cfg(feature = "ctx")]
    pub(crate) fn edit_owner_stack(
        &self,
        id: &'static str,
        branch: Option<&crate::Fiber>,
        edit: impl FnOnce(&mut Vec<Cleanup>),
    ) {
        if let Some(fiber) = branch {
            self.fibers.edit_stack(id, fiber, edit)
        } else {
            self.edit_effects(id, edit)
        }
    }
    pub(crate) fn edit_effects(&self, id: &str, edit: impl FnOnce(&mut Vec<Cleanup>)) {
        let mut entries = self.instances[id]
            .cleanup
            .lock()
            .expect("component cleanups");
        edit(&mut entries);
    }

    pub(crate) fn len(&self) -> usize {
        self.instances.len()
    }

    pub(crate) fn reuse(
        &mut self,
        previous: &Self,
        plan: &Plan,
        old_plan: &Plan,
        withdrawn: &BTreeSet<&'static str>,
        configurations: &Configurations,
    ) {
        #[cfg(feature = "ctx")]
        self.fibers.inherit(&previous.fibers);
        for change in previous.changes(plan, old_plan, withdrawn, configurations) {
            if let ComponentChange::Retain(id) = change {
                self.insert(previous.instances[id].clone());
                #[cfg(feature = "ctx")]
                self.copy_services(previous, id);
            }
        }
    }

    #[cfg(feature = "ctx")]
    fn copy_services(&mut self, from: &Self, id: &str) {
        if let Some(offers) = from.offers.as_ref() {
            for export in &from.instances[id].manifest.exports {
                if let Some(offer) = offers.get(&export.key()) {
                    offer.bind(&mut self.bindings);
                    self.offers
                        .get_or_insert_default()
                        .insert(export.key(), offer.clone());
                }
            }
        }
    }
    #[cfg(feature = "ctx")]
    pub(crate) fn restrict(&mut self, plan: &Plan) {
        self.order.retain(|id| plan.dependencies(id).is_some());
    }
    #[cfg(feature = "ctx")]
    pub(crate) fn replace_offer(&mut self, offer: &crate::service::scoped::Offer) -> bool {
        let Some(slot) = self
            .offers
            .as_mut()
            .and_then(|slots| slots.get_mut(&offer.token.key))
        else {
            return false;
        };
        if !Arc::ptr_eq(&slot.token, &offer.token) || slot.disposed {
            return false;
        }
        offer.bind(&mut self.bindings);
        *slot = offer.clone();
        true
    }
    pub(crate) fn changes<'a>(
        &'a self,
        plan: &'a Plan,
        old_plan: &'a Plan,
        withdrawn: &'a BTreeSet<&'static str>,
        configurations: &'a Configurations,
    ) -> impl Iterator<Item = ComponentChange> + 'a {
        let mut retained = BTreeSet::new();
        let changes = plan.startup_order().iter().map(move |&id| {
            let Some(instance) = self.instances.get(id) else {
                return ComponentChange::Start(id);
            };
            use crate::rules::Restart;
            let changed_provider = plan
                .dependencies(id)
                .expect("selected component")
                .keys()
                .find(|provider| !retained.contains(*provider));
            let reason = match crate::rules::restart_reason(
                withdrawn.contains(id),
                Configuration::matches(instance.configuration.as_ref(), configurations.get(id)),
                old_plan.dependencies(id) == plan.dependencies(id),
                plan.same_imports(old_plan, id),
                old_plan.routes.get(id) == plan.routes.get(id),
                changed_provider.is_none(),
            ) {
                Some(Restart::Withdrawn) => RestartReason::Withdrawn,
                Some(Restart::Configuration) => RestartReason::ConfigurationChanged,
                Some(Restart::Topology) => RestartReason::DependenciesChanged,
                Some(Restart::Provider) => {
                    RestartReason::DependencyRestarted(changed_provider.expect("changed provider"))
                }
                None => {
                    retained.insert(id);
                    return ComponentChange::Retain(id);
                }
            };
            ComponentChange::Restart {
                component: id,
                reason,
            }
        });
        let removed = self
            .order
            .iter()
            .rev()
            .copied()
            .filter(|id| plan.dependencies(id).is_none())
            .map(ComponentChange::Remove);
        changes.chain(removed)
    }

    pub(crate) fn matches_configurations(&self, configurations: &Configurations) -> bool {
        self.instances.iter().all(|(id, instance)| {
            Configuration::matches(instance.configuration.as_ref(), configurations.get(id))
        })
    }

    pub(crate) fn pin(&self, plan: &Plan, component: &'static str) -> Self {
        self.pin_subset(plan, plan.dependency_closure(component), BTreeSet::new())
    }

    pub(crate) fn pin_imports(&self, plan: &Plan, mut keys: BTreeSet<ServiceKey>) -> Self {
        let mut closure = BTreeSet::new();
        for binding in plan.bindings() {
            if plan.inherited_from(binding.key()).is_none() && keys.remove(&binding.key()) {
                closure.extend(plan.dependency_closure(binding.provider));
            }
        }
        self.pin_subset(plan, closure, keys)
    }

    fn pin_subset(
        &self,
        plan: &Plan,
        closure: BTreeSet<&'static str>,
        mut imports: BTreeSet<ServiceKey>,
    ) -> Self {
        let order = self
            .order
            .iter()
            .copied()
            .filter(|id| closure.contains(id))
            .collect();
        let mut pinned = Self::new(order, plan);
        for id in closure {
            pinned.insert(self.instances[id].clone());
            #[cfg(feature = "ctx")]
            pinned.copy_services(self, id);
            imports.extend(plan.imported_keys(id));
        }
        if !imports.is_empty() {
            let parent = self.bindings.parent.as_ref().expect("inherited dependency");
            for key in &imports {
                pinned
                    .bindings
                    .services
                    .insert(*key, self.bindings.services[key].clone());
            }
            pinned.bindings.cleanup_parent = Some(Arc::new(parent.generation.pin_imports(imports)));
        }
        pinned
    }

    #[cfg(feature = "ctx")]
    pub(crate) async fn start_fibers(
        &mut self,
        task_pool: &Arc<crate::task::TaskPool>,
        tasks: &mut crate::task::PendingTasks,
        startup: &crate::runtime::FiberStartup<'_>,
    ) -> Result<(), (&'static str, String)> {
        for id in &self.order {
            let instance = &self.instances[id];
            if instance.local.has_fibers() || self.fibers.has_dynamic(&instance.task_owner) {
                self.fibers
                    .activate(
                        &instance.local,
                        &instance.task_owner,
                        &mut self.bindings,
                        (task_pool, tasks),
                        startup,
                    )
                    .await
                    .map_err(|error| (*id, error))?;
            }
        }
        self.fibers.seal().map_err(|e| ("fiber", e.to_string()))?;
        Ok(())
    }

    /// After commit, only visibility and callback ownership can change in
    /// this generation. Rebuild the routing order for every new assembly,
    /// even when an individual instance can be reused.
    pub(crate) fn listener_index(&self) -> BTreeMap<TopicId, Listeners> {
        let mut table = BTreeMap::<_, Vec<_>>::new();
        for (position, id) in self.order.iter().enumerate() {
            let instance = &self.instances[id];
            #[cfg(feature = "ctx")]
            let listeners = instance
                .listeners
                .iter()
                .map(|slot| (slot, None))
                .chain(self.fibers.listeners(id));
            #[cfg(not(feature = "ctx"))]
            let listeners = instance.listeners.iter().map(|slot| (slot, ()));
            for (registration, (slot, _branch)) in listeners.enumerate() {
                let order = crate::rules::listener_key(slot.prepended(), position, registration);
                table.entry(slot.topic).or_default().push((
                    order,
                    ListenerEntry {
                        #[cfg(feature = "ctx")]
                        owner: _branch,
                        component: instance.manifest.id,
                        slot: Arc::downgrade(slot),
                        #[cfg(all(feature = "ctx", feature = "scheduling"))]
                        visibility: slot.visibility.clone(),
                    },
                ));
            }
        }
        table
            .into_iter()
            .map(|(id, mut records)| {
                records.sort_unstable_by_key(|(order, _)| *order);
                #[cfg(feature = "ctx")]
                let has_branches = records.iter().any(|(_, entry)| entry.owner.is_some());
                let entries = records.into_iter().map(|(_, e)| e).collect();
                (
                    id,
                    Listeners {
                        entries,
                        #[cfg(feature = "ctx")]
                        has_branches,
                    },
                )
            })
            .collect()
    }

    pub(crate) fn collect_settings(
        &self,
        kind: std::any::TypeId,
        active: impl Fn(&str) -> bool,
        result: &mut Vec<Arc<crate::context::Contribution>>,
    ) {
        for (id, instance) in &self.instances {
            if active(id) {
                result.extend(
                    instance
                        .contributions
                        .iter()
                        .filter_map(std::sync::Weak::upgrade)
                        .filter(|c| c.kind == kind),
                );
            }
        }
    }

    pub(crate) fn owners(&self) -> Owners {
        self.instances
            .iter()
            .map(|(&id, instance)| (id, instance.task_owner.clone()))
            .collect()
    }

    pub(crate) fn retained(&self, removed: &BTreeSet<InstanceId>) -> Vec<&'static str> {
        self.instances
            .values()
            .filter(|instance| {
                removed.contains(&instance.task_owner.id) && Arc::strong_count(instance) > 1
            })
            .map(|instance| instance.manifest.id)
            .collect()
    }

    pub(crate) fn finish(&mut self) -> Vec<CleanupFailure> {
        if self.instances.is_empty() {
            return Vec::new();
        }
        crate::context::wait_cleanup(self.finish_async())
    }

    pub(crate) async fn rollback(&mut self, allow_async: bool) -> Vec<CleanupFailure> {
        if !allow_async {
            return self.finish();
        }
        let mut guard = Rollback(Some(Box::pin(self.finish_async())));
        let outcome = guard.0.as_mut().expect("rollback in progress").await;
        guard.0 = None;
        outcome
    }

    pub(crate) async fn finish_async(&mut self) -> Vec<CleanupFailure> {
        let mut failures = Vec::new();
        #[cfg(feature = "ctx")]
        self.fibers.finish(&mut failures).await;
        for &id in self.order.iter().rev() {
            let Some(instance) = self.instances.remove(id).and_then(Arc::into_inner) else {
                continue;
            };
            let previous_failures = failures.len();
            let entries = instance.cleanup.into_inner().expect("component cleanups");
            failures.extend(
                cleanup_entries(
                    entries,
                    &instance.task_owner.context,
                    &instance.manifest,
                    &self.bindings,
                    #[cfg(feature = "ctx")]
                    Default::default(),
                )
                .await,
            );
            for binding in instance.bindings.into_values() {
                if let Err(reason) = run_component(|| {
                    drop(binding);
                    Ok(())
                }) {
                    failures.push(CleanupFailure {
                        component: id,
                        reason,
                    });
                }
            }
            if let Some(lease) = instance.exclusive {
                lease.complete(
                    failures.len() != previous_failures
                        || failures.iter().any(|f| f.component == id),
                );
            }
        }
        failures
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Component and local Fiber cleanup share the same unwind and panic rules.
pub(crate) async fn cleanup_entries(
    mut entries: Vec<Cleanup>,
    origin: &crate::Context,
    manifest: &Manifest,
    bindings: &Bindings,
    #[cfg(feature = "ctx")] labels: crate::service::scoped::Labels,
) -> Vec<CleanupFailure> {
    let id = manifest.id;
    let mut failures = Vec::new();
    while let Some(cleanup) = crate::rules::pop_cleanup(&mut entries) {
        let ctx = CallContext {
            #[cfg(feature = "ctx")]
            local: crate::service::scoped::View::published(labels.clone()),
            #[cfg(feature = "scheduling")]
            request: Default::default(),
            origin,
            owner: manifest,
            bindings,
            access: ServiceAccess::Cleaning,
            invocation: None,
        };
        let mut record = |reason| {
            failures.push(CleanupFailure {
                component: id,
                reason,
            })
        };
        match cleanup {
            Cleanup::Listener(listener) => {
                if let Err(reason) = run_component(|| {
                    listener.dispose();
                    Ok(())
                }) {
                    record(reason);
                }
            }
            #[cfg(all(feature = "ctx", feature = "scheduling"))]
            Cleanup::Task(task) => {
                if let Err(reason) = run_component(|| {
                    task.cancel();
                    Ok(())
                }) {
                    record(reason)
                }
            }
            #[cfg(feature = "ctx")]
            Cleanup::Group(group) => {
                if let Err(reason) = group.dispose().await {
                    record(reason)
                }
            }
            Cleanup::Effect(effect) => {
                if let Err(reason) = effect.dispose() {
                    record(reason);
                }
            }
            Cleanup::Sync(clean) => {
                if let Err(reason) = run_component(|| clean(ctx)) {
                    record(reason);
                }
            }
            Cleanup::Async(clean) => match run_component(|| Ok(clean(ctx))) {
                Err(reason) => record(reason),
                Ok(mut future) => {
                    // Poll and destroy independently. A panic in either must
                    // not discard the rest of this owner's cleanup stack.
                    let result = std::future::poll_fn(|cx| {
                        match run_component(|| Ok(future.as_mut().poll(cx))) {
                            Ok(poll) => poll.map(|result| run_component(|| result)),
                            Err(reason) => std::task::Poll::Ready(Err(reason)),
                        }
                    })
                    .await;
                    if let Err(reason) = result {
                        record(reason);
                    }
                    if let Err(reason) = run_component(|| {
                        drop(future);
                        Ok(())
                    }) {
                        record(reason);
                    }
                }
            },
        }
    }

    failures
}
