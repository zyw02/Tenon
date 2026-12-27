//! A local override is visible only to contexts carrying its opaque label.
//! Storage belongs to the assembly under construction, never to a global map.
use super::*;
#[cfg(feature = "scheduling")]
use crate::scheduling::scope::BranchTasks;
use std::sync::atomic::{AtomicU64, Ordering};

/// An opaque, shareable service namespace. A label is not a service handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopeLabel(u64);
impl ScopeLabel {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(
            NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .expect("scope label space exhausted"),
        )
    }
}
impl Default for ScopeLabel {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Default)]
pub(crate) struct Labels(Option<Arc<Layer>>);
struct Layer {
    entry: Attribute,
    parent: Labels,
}
#[derive(Clone)]
enum Attribute {
    Isolation(ServiceKey, ScopeLabel),
    Metadata(Arc<dyn Any + Send + Sync>),
    #[cfg(feature = "scheduling")]
    Certified(Arc<dyn Any + Send + Sync>),
    Policy(std::any::TypeId, Arc<dyn Any + Send + Sync>),
    Branch {
        fiber: Fiber,
        imports: Box<[ServiceKey]>,
        #[cfg(feature = "scheduling")]
        tasks: Arc<BranchTasks>,
    },
    Configuration(Config),
}
impl Labels {
    pub(crate) fn configured(&self, value: Config) -> Self {
        self.push(Attribute::Configuration(value))
    }
    fn config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.iter()
            .find_map(|attr| match attr {
                Attribute::Configuration(cfg) => Some(cfg.clone().downcast().ok()),
                _ => None,
            })
            .flatten()
    }
    fn push(&self, entry: Attribute) -> Self {
        Self(Some(Arc::new(Layer {
            entry,
            parent: self.clone(),
        })))
    }
    fn isolated(&self, keys: &[(ServiceKey, ScopeLabel)]) -> Self {
        keys.iter().fold(self.clone(), |labels, &(key, label)| {
            labels.push(Attribute::Isolation(key, label))
        })
    }
    fn iter(&self) -> impl Iterator<Item = &Attribute> {
        std::iter::successors(self.0.as_deref(), |layer| layer.parent.0.as_deref())
            .map(|l| &l.entry)
    }
    #[cfg(feature = "scheduling")]
    fn tasks(&self) -> Option<&Arc<BranchTasks>> {
        self.iter().find_map(|e| match e {
            Attribute::Branch { tasks, .. } => Some(tasks),
            _ => None,
        })
    }
    // A retained activation keeps the same layer through derived views. A
    // restart of the very same Fiber creates a new layer. The registration
    // holds this layer alive, so its address cannot be recycled before exit.
    fn parent_key(&self) -> usize {
        self.iter()
            .find(|v| matches!(v, Attribute::Branch { .. }))
            .map_or(0, |v| std::ptr::from_ref(v).addr())
    }
    // A new registration keeps explicit extensions, constraints and isolation
    // labels. It cannot turn the receiver of one event into persistent state.
    #[cfg(feature = "scheduling")]
    fn persistent(&self) -> Self {
        use super::dispatch::{Filter, Global, Received, Receiver};
        let transient = |value: &Attribute| {
            matches!(value, Attribute::Certified(_))
                || matches!(value,Attribute::Metadata(v) if
            v.is::<Received>() || v.is::<Receiver>() || v.is::<Filter>() || v.is::<Global>())
        };
        let Some(last) = self
            .iter()
            .take_while(|e| !matches!(e, Attribute::Branch { .. }))
            .enumerate()
            .filter(|(_, v)| transient(v))
            .map(|(i, _)| i)
            .last()
        else {
            return self.clone();
        };
        let mut cursor = self;
        let mut keep = Vec::new();
        for _ in 0..=last {
            let layer = cursor.0.as_ref().expect("known label");
            if !transient(&layer.entry) {
                keep.push(layer.entry.clone())
            }
            cursor = &layer.parent;
        }
        keep.into_iter()
            .rev()
            .fold(cursor.clone(), |ctx, v| ctx.push(v))
    }
    #[cfg(not(feature = "scheduling"))]
    fn persistent(&self) -> Self {
        self.clone()
    }
    fn branch(&self) -> Option<&Fiber> {
        self.iter().find_map(|e| {
            if let Attribute::Branch { fiber, .. } = e {
                Some(fiber)
            } else {
                None
            }
        })
    }
    pub(super) fn meta<T: 'static>(&self) -> Option<&T> {
        self.iter().find_map(|e| {
            if let Attribute::Metadata(m) = e {
                m.downcast_ref()
            } else {
                None
            }
        })
    }
    #[cfg(feature = "scheduling")]
    pub(super) fn receiving(&self, receiver: Option<&super::dispatch::Receiver>) -> Self {
        match receiver {
            Some(value) => self.push(Attribute::Metadata(Arc::new(super::dispatch::Received(
                value.clone(),
            )))),
            None => self.clone(),
        }
    }
    pub(crate) fn shadows_injection(&self, key: ServiceKey) -> bool {
        // Isolation selects a binding. Only a branch that declares the
        // import replaces the manifest's injection for that service key.
        self.iter().any(
            |entry| matches!(entry, Attribute::Branch { imports, .. } if imports.contains(&key)),
        )
    }

    #[cfg(feature = "scheduling")]
    pub(super) fn certified<T: 'static>(&self) -> Option<&T> {
        self.iter().find_map(|entry| match entry {
            Attribute::Certified(value) => value.downcast_ref(),
            _ => None,
        })
    }
    #[cfg(feature = "scheduling")]
    pub(super) fn certify<T: Send + Sync + 'static>(&self, value: T) -> Self {
        self.push(Attribute::Certified(Arc::new(value)))
    }
    pub(crate) fn policies<'a, P: crate::ServicePolicy>(&'a self, into: &mut Vec<&'a P::Value>) {
        let start = into.len();
        for e in self.iter() {
            if let Attribute::Policy(kind, config) = e
                && *kind == std::any::TypeId::of::<P>()
            {
                into.push(config.downcast_ref().expect("policy type"));
            }
        }
        into[start..].reverse();
    }
    pub(super) fn shadows_discovery<S: Service>(&self, key: ServiceKey) -> bool {
        self.iter().any(|entry| match entry {
            Attribute::Isolation(local, _) => {
                *local == key
                    || S::SLOT_SEPARATOR.is_some_and(|sep| {
                        local
                            .reserved_names(S::ID, sep)
                            .any(|name| key.name == Some(name))
                    })
            }
            _ => false,
        })
    }
    pub(super) fn lookup(&self, key: ServiceKey) -> Option<ScopeLabel> {
        self.iter().find_map(|entry| match entry {
            Attribute::Isolation(k, label) if *k == key => Some(*label),
            _ => None,
        })
    }
}

#[cfg(feature = "scheduling")]
impl StartContext<'_> {
    pub(crate) fn branch_tasks(&self) -> Option<&Arc<BranchTasks>> {
        self.labels.tasks()
    }
}
#[cfg(feature = "scheduling")]
impl CallContext<'_> {
    pub(crate) fn branch_tasks(&self) -> Option<&Arc<BranchTasks>> {
        self.local.labels.tasks()
    }
}
impl StartContext<'_> {
    /// Preserve the registering view for teardown. An event receiver is a
    /// dispatch-time value and must not turn into a persistent registration.
    pub(crate) fn cleanup_labels(&self) -> Labels {
        self.labels.persistent()
    }
    pub fn extend<T: Send + Sync + 'static>(&mut self, meta: T) -> StartContext<'_> {
        let mut view = self.reborrow();
        view.labels = view.labels.push(Attribute::Metadata(Arc::new(meta)));
        view
    }
    pub fn meta<T: 'static>(&self) -> Option<&T> {
        self.labels.meta::<T>()
    }
    pub fn intercept<P: crate::ServicePolicy>(&mut self, value: P::Value) -> StartContext<'_> {
        let mut view = self.reborrow();
        view.labels = view.labels.push(Attribute::Policy(
            std::any::TypeId::of::<P>(),
            Arc::new(value),
        ));
        view
    }
}
// Distinct from private ctx.extend labels. Only the explicit tagged value is
// visible to the receiver of this one service hop, never other caller data.
struct Attachment<T>(T);
impl CallContext<'_> {
    #[doc(hidden)]
    pub fn with_call_attachment<T: Send + Sync + 'static>(&self, value: T) -> Self {
        let mut view = self.derive_request();
        view.local.labels = view
            .local
            .labels
            .push(Attribute::Metadata(Arc::new(Attachment(value))));
        view
    }
    #[doc(hidden)]
    pub fn call_attachment<T: 'static>(&self) -> Option<&T> {
        self.invocation
            .as_ref()?
            .derived?
            .meta::<Attachment<T>>()
            .map(|v| &v.0)
    }
    pub fn extend<T: Send + Sync + 'static>(&self, meta: T) -> CallContext<'_> {
        let mut view = self.derive_request();
        view.local.labels = view.local.labels.push(Attribute::Metadata(Arc::new(meta)));
        view
    }
    pub fn meta<T: 'static>(&self) -> Option<&T> {
        self.local.labels.meta::<T>()
    }
    pub fn intercept<P: crate::ServicePolicy>(&self, value: P::Value) -> CallContext<'_> {
        let mut view = self.derive_request();
        view.local.labels = view.local.labels.push(Attribute::Policy(
            std::any::TypeId::of::<P>(),
            Arc::new(value),
        ));
        view
    }
}

type Address = (ScopeLabel, ServiceKey);
#[derive(Default)]
pub(crate) struct Local {
    // Leave only one optional pointer in every instance. The map exists
    // solely during startup of providers that request dynamic handles.
    #[allow(clippy::box_collection)]
    slots: Option<Box<BTreeMap<ServiceKey, Arc<RegistrationKey>>>>,
    branch: Option<Fiber>,
    fibers: Vec<Arc<Registration>>,
    isolated: BTreeMap<Address, Arc<Binding>>,
}

#[derive(Clone, Default)]
pub(crate) struct Spaces(Option<Arc<BTreeMap<Address, Weak<Binding>>>>);
impl Spaces {
    pub(crate) fn extend(&mut self, local: &Local) {
        if local.isolated.is_empty() {
            return;
        }
        let table = Arc::make_mut(self.0.get_or_insert_default());
        table.extend(
            local
                .isolated
                .iter()
                .map(|(&id, item)| (id, Arc::downgrade(item))),
        );
    }
    fn get(&self, id: &Address) -> Option<Weak<Binding>> {
        self.0.as_ref()?.get(id).cloned()
    }
}

#[derive(Default, Clone)]
pub(crate) struct View<'a> {
    pub(super) labels: Labels,
    pending: Option<&'a Local>,
    provisional: Option<&'a BTreeMap<ServiceKey, Arc<Binding>>>,
}
impl<'a> View<'a> {
    pub(crate) fn published(labels: Labels) -> Self {
        Self {
            labels,
            pending: None,
            provisional: None,
        }
    }
    pub(super) fn preparing(labels: Labels, started: &'a Started) -> Self {
        Self {
            labels,
            pending: Some(&started.local),
            provisional: Some(&started.bindings),
        }
    }
    pub(super) fn own(&self, bindings: &Bindings, key: ServiceKey) -> Option<Weak<Binding>> {
        match self.provisional {
            Some(preparing) => preparing.get(&key).map(Arc::downgrade),
            None => bindings.services.get(&key).cloned(),
        }
    }
    pub(super) fn resolve(&self, bindings: &Bindings, key: ServiceKey) -> Option<Weak<Binding>> {
        let id = (self.labels.lookup(key)?, key);
        // A fresh label shadows the parent, including an absent implementation.
        Some(
            self.pending
                .and_then(|p| p.isolated.get(&id))
                .map(Arc::downgrade)
                .or_else(|| bindings.spaces.get(&id))
                .unwrap_or_default(),
        )
    }
}

impl StartContext<'_> {
    /// A private override lives as long as its owning plugin instance.
    pub fn isolate<S: Service>(&mut self, label: Option<ScopeLabel>) -> StartContext<'_> {
        self.isolate_keys(&[(ServiceKey::unnamed(S::ID), label.unwrap_or_default())])
    }
    /// Host adapters must scope the full address, including a named slot.
    /// A fresh label shadows the entire route, even if it has no provider.
    #[doc(hidden)]
    pub fn isolate_keys(&mut self, keys: &[(ServiceKey, ScopeLabel)]) -> StartContext<'_> {
        let mut view = self.reborrow();
        view.labels = view.labels.isolated(keys);
        view
    }
    pub(super) fn install_isolated<S: Service>(
        &mut self,
        label: ScopeLabel,
        key: ServiceKey,
        service: Box<dyn Any + Send + Sync>,
    ) -> StartResult {
        let id = (label, key);
        if self.bindings.spaces.get(&id).is_some()
            || self.component.local.isolated.contains_key(&id)
        {
            return Err(format!("duplicate scoped service {key}").into());
        }
        // This is a private provision. It is never published as a global
        // export or made available through the host's ServiceHandle API.
        let mut manifest = self.component.manifest.clone();
        let export = manifest.export_position::<S>(key).unwrap_or_else(|| {
            let exports = &mut Arc::make_mut(&mut manifest).exports;
            let minor = S::CONTRACT.map_or(0, |c| c.0);
            exports.push(match key.name {
                Some(name) => crate::Export::named::<S>(name, minor),
                None => crate::Export::of::<S>(minor),
            });
            exports.len() - 1
        });
        let binding = Arc::new(Binding {
            branch: self.component.local.branch.clone(),
            labels: self.labels.clone(),
            owner: manifest,
            export,
            instance: self.events.owner.clone(),
            service,
        });
        self.component.local.isolated.insert(id, binding);
        Ok(())
    }
}
impl CallContext<'_> {
    /// Select a private label without mutating the parent or its privileges.
    pub fn isolate<S: Service>(&self, label: Option<ScopeLabel>) -> CallContext<'_> {
        self.isolate_keys(&[(ServiceKey::unnamed(S::ID), label.unwrap_or_default())])
    }
    #[doc(hidden)]
    pub fn isolate_keys(&self, keys: &[(ServiceKey, ScopeLabel)]) -> CallContext<'_> {
        let mut view = self.derive_request();
        view.local.labels = view.local.labels.isolated(keys);
        view
    }
}

// A service running on a different executor can ask the host for a
// synchronous lifecycle operation. Never send the borrowed invocation or
// its clients to that executor. The token cannot invoke a dependency or
// acquire a new business permit. Every edit pins the exact original
// generation only for that edit, including during cancellation.
#[cfg(all(feature = "scheduling", feature = "contract-metadata"))]
mod edits;
#[cfg(all(feature = "scheduling", feature = "contract-metadata"))]
pub use edits::{InvocationEdits, InvocationLease};

// A registration belongs to an instance. Each activation belongs to the exact
// binding(s) selected in one or more consecutive assembly generations.
use crate::runtime::run_component;
use std::sync::atomic::AtomicBool;

mod control;
mod provision;
pub(crate) use control::{Busy, Change, Frame};
use control::{Config, ConfigSpec, Journal, Load, Signal};
pub use control::{Fiber, FiberState, PluginConfig, Update};
pub(crate) use provision::{Offer, Offers, RegistrationKey, ServiceEdit};
pub use provision::{Provision, ProvisionState};
pub use provision::{ReplacementBase, ReplacementView};

type Apply = dyn for<'a> Fn(&mut StartContext<'a>, Config) -> StartResult + Send + Sync;
enum Body {
    Sync(Box<Apply>),
    Async(Box<Load>),
}
struct Registration {
    uid: u64,
    published: AtomicBool,
    owner: Weak<TaskOwner>,
    labels: Labels,
    required: Vec<crate::Import>,
    apply: Body,
    config: ConfigSpec,
    signal: Signal,
    disposed: AtomicBool,
}

/// A cached event route must not keep a disposed child registration alive.
pub(crate) struct ListenerOwner(Weak<Registration>);
impl ListenerOwner {
    pub(crate) fn active(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|r| !r.disposed.load(Ordering::Acquire))
    }
}
impl Local {
    pub(crate) fn has_fibers(&self) -> bool {
        !self.fibers.is_empty()
    }
}

impl Fiber {
    pub fn is_disposed(&self) -> bool {
        if self.revoked() {
            return true;
        }
        match self.frame() {
            Some(frame) => !frame.live(),
            None => self
                .0
                .upgrade()
                .is_none_or(|r| r.published.load(Ordering::Acquire)),
        }
    }
    pub(crate) fn revoked(&self) -> bool {
        self.0
            .upgrade()
            .is_none_or(|r| r.disposed.load(Ordering::Acquire))
    }
}

impl StartContext<'_> {
    /// Subscribe to an optional dependency without adding an activation edge
    /// to the owning component. Its callback has its own reversible effects.
    pub fn inject<S: Service>(
        &mut self,
        apply: impl Fn(&mut StartContext<'_>) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber, CallError> {
        self.inject_imports(
            vec![crate::Import::of::<S>(S::CONTRACT.map_or(0, |c| c.0))],
            apply,
        )
    }
    #[doc(hidden)]
    pub fn inject_imports(
        &mut self,
        required: Vec<crate::Import>,
        apply: impl Fn(&mut StartContext<'_>) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber, CallError> {
        self.register_body(
            required,
            ConfigSpec::default(),
            Body::Sync(Box::new(move |raw, _| apply(raw))),
        )
    }

    #[doc(hidden)]
    pub fn inject_configured<C: Send + Sync + 'static>(
        &mut self,
        required: Vec<crate::Import>,
        config: PluginConfig<C>,
        apply: impl Fn(&mut StartContext<'_>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber, CallError> {
        self.register_body(
            required,
            config.erase(),
            Body::Sync(Box::new(move |raw, config| {
                apply(raw, config.downcast_ref().expect("resolved config type"))
            })),
        )
    }

    #[doc(hidden)]
    pub fn inject_configured_async<C: Send + Sync + 'static>(
        &mut self,
        required: Vec<crate::Import>,
        config: PluginConfig<C>,
        apply: impl for<'a> Fn(StartContext<'a>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber, CallError> {
        self.register_body(
            required,
            config.erase(),
            Body::Async(Box::new(move |raw, config| {
                apply(raw, config.downcast().expect("resolved config type"))
            })),
        )
    }
    fn register_body(
        &mut self,
        required: Vec<crate::Import>,
        config: ConfigSpec,
        apply: Body,
    ) -> Result<Fiber, CallError> {
        let registration =
            Registration::create(&self.events.owner, &self.labels, required, config, apply)?;
        let handle = Fiber::for_reg(&registration);
        self.component.local.fibers.push(registration);
        Ok(handle)
    }
}

impl Registration {
    fn create(
        owner: &Arc<TaskOwner>,
        labels: &Labels,
        required: Vec<crate::Import>,
        config: ConfigSpec,
        apply: Body,
    ) -> Result<Arc<Self>, CallError> {
        // Both setup-time inject and CallContext::mount use this check.
        // Required keys select dependencies, never additional public imports.
        for dep in &required {
            let key = dep.key();
            if labels.lookup(key).is_none()
                && !owner
                    .manifest
                    .imports
                    .iter()
                    .any(|i| i.same_service(*dep) && !i.is_group())
            {
                return Err(CallError::UndeclaredDependency {
                    component: owner.manifest.id,
                    service: dep.id(),
                });
            }
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let uid = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| CallError::Retired)?;
        Ok(Arc::new(Self {
            uid,
            published: AtomicBool::new(false),
            owner: Arc::downgrade(owner),
            required,
            labels: labels.persistent(),
            apply,
            config,
            signal: Signal::default(),
            disposed: AtomicBool::new(false),
        }))
    }
}

struct Release {
    entries: Mutex<Vec<Cleanup>>,
    owner: Arc<TaskOwner>,
    labels: Labels,
}
struct Mounted {
    // The binding snapshot belongs to this generation only. A reused child
    // must never keep earlier parent generations pinned after retirement.
    bindings: Arc<Bindings>,
    active: Arc<Active>,
}
impl Release {
    async fn finish(&self, bindings: &Bindings) -> Vec<crate::CleanupFailure> {
        let entries = std::mem::take(&mut *self.entries.lock().expect("fiber cleanup"));
        crate::resource::cleanup_entries(
            entries,
            &self.owner.context,
            &self.owner.manifest,
            bindings,
            self.labels.clone(),
        )
        .await
    }
}
struct Active {
    registration: Arc<Registration>,
    sources: Vec<Weak<Binding>>,
    release: Release,
    listeners: Vec<Arc<Listener>>,
    local: Local,
}
struct Staging {
    part: Started,
    labels: Labels,
    bindings: Arc<Bindings>,
    owner: Arc<TaskOwner>,
}
#[derive(Default)]
pub(crate) struct Activations {
    journal: Option<Box<Journal>>,
    staging: Option<Box<Mutex<Staging>>>,
    previous: BTreeMap<usize, Weak<Active>>,
    active: Vec<Arc<Mounted>>,
    by_owner: BTreeMap<&'static str, std::ops::Range<usize>>,
    snapshot: Option<Arc<Bindings>>,
}
impl Registration {
    fn resolve(
        &self,
        owner: &TaskOwner,
        bindings: &Bindings,
    ) -> Result<Option<Vec<Weak<Binding>>>, String> {
        let mut sources = Vec::with_capacity(self.required.len());
        for dep in &self.required {
            let key = dep.key();
            let target = bindings.single_target(owner.manifest.id, key);
            let (selected, entry) = match self.labels.lookup(key) {
                Some(label) => (key, bindings.spaces.get(&(label, key))),
                None => (target, bindings.services.get(&target).cloned()),
            };
            if self.labels.lookup(key).is_none() && !bindings.ready(selected) {
                return Ok(None);
            }
            let Some(binding) = entry.and_then(|weak| weak.upgrade()) else {
                return Ok(None);
            };
            if !binding
                .owner
                .exports
                .iter()
                .any(|exp| exp.key() == selected && dep.compatible(*exp))
            {
                return Err(format!("incompatible injected service {key}"));
            }
            if binding.instance.is_cancelled()
                || binding.branch.as_ref().is_some_and(Fiber::revoked)
            {
                return Ok(None);
            }
            sources.push(Arc::downgrade(&binding));
        }
        Ok(Some(sources))
    }
}
impl Activations {
    #[cfg(feature = "scheduling")]
    pub(crate) fn task_branches(&self) -> impl Iterator<Item = &Arc<BranchTasks>> {
        self.active
            .iter()
            .filter_map(|m| m.active.release.labels.tasks())
    }

    pub(crate) fn needs_async_disposal(&self, fiber: &Fiber) -> bool {
        self.active.iter().any(|mount| {
            let release = &mount.active.release;
            release.labels.iter().any(
                |attr| matches!(attr, Attribute::Branch { fiber: parent, .. } if parent.0.ptr_eq(&fiber.0)),
            ) && release
                .entries
                .lock()
                .expect("fiber effects")
                .iter()
                .any(|entry| matches!(entry, Cleanup::Async(_) | Cleanup::Group(_)))
        })
    }
    pub(crate) fn edit_stack(
        &self,
        id: &'static str,
        fiber: &Fiber,
        edit: impl FnOnce(&mut Vec<Cleanup>),
    ) {
        let Some(range) = self.by_owner.get(id) else {
            return;
        };
        if let Some(mount) = self.active[range.clone()].iter().find(|m| {
            std::ptr::eq(Arc::as_ptr(&m.active.registration), fiber.0.as_ptr()) && !fiber.revoked()
        }) {
            edit(&mut mount.active.release.entries.lock().expect("fiber effects"));
        }
    }
    pub(crate) fn frame(&self, fiber: &Fiber) -> Option<Frame> {
        self.journal.as_ref()?.get(fiber)
    }
    pub(crate) fn publish(&mut self) -> Vec<Busy> {
        self.journal
            .as_deref_mut()
            .map_or_else(Vec::new, Journal::publish)
    }
    pub(crate) fn edit(&mut self, edit: Change) {
        self.journal.get_or_insert_default().edit(edit);
    }
    pub(crate) fn inherit(&mut self, previous: &Self) {
        if let Some(journal) = &previous.journal {
            self.journal.get_or_insert_default().inherit(journal);
        }
        self.previous = previous
            .active
            .iter()
            .map(|mount| {
                (
                    Arc::as_ptr(&mount.active.registration).addr(),
                    Arc::downgrade(&mount.active),
                )
            })
            .collect();
    }
    pub(crate) fn has_dynamic(&self, owner: &Arc<TaskOwner>) -> bool {
        self.journal
            .as_ref()
            .is_some_and(|journal| journal.has_dynamic(owner))
    }
    pub(crate) fn registered(&self, owner: &crate::Context, labels: &Labels) -> Vec<Fiber> {
        self.journal
            .as_ref()
            .map_or_else(Vec::new, |journal| journal.registered(owner, labels))
    }
    pub(crate) fn seal(&mut self) -> Result<(), &'static str> {
        if let Some(journal) = self.journal.as_mut() {
            journal.seal()?;
        }
        self.previous.clear();
        self.snapshot = None;
        Ok(())
    }
    pub(crate) async fn activate(
        &mut self,
        local: &Local,
        owner: &Arc<TaskOwner>,
        bindings: &mut Bindings,
        tasks: (&Arc<TaskPool>, &mut PendingTasks),
        startup: &crate::runtime::FiberStartup<'_>,
    ) -> Result<(), String> {
        let (task_pool, pending_tasks) = tasks;
        let preparation = startup.cancellation;
        let start = self.active.len();
        let mut registrations = local.fibers.clone();
        self.journal
            .get_or_insert_default()
            .append(owner, 0, &mut registrations);
        let mut next = 0;
        while next < registrations.len() {
            let reg = registrations[next].clone();
            next += 1;
            if reg.disposed.load(Ordering::Acquire) {
                continue;
            }
            let (frame, changed, updating) = self.journal.get_or_insert_default().prepare(&reg);
            if !frame.live() {
                continue;
            }
            let Some(sources) = reg.resolve(owner, bindings)? else {
                frame.deactivate();
                continue;
            };
            let reused = self
                .previous
                .get(&Arc::as_ptr(&reg).addr())
                .and_then(Weak::upgrade)
                .filter(|old| {
                    crate::rules::reuse_fiber(
                        Arc::ptr_eq(&old.registration, &reg),
                        old.sources.len() == sources.len()
                            && old.sources.iter().zip(&sources).all(|(a, b)| a.ptr_eq(b)),
                        reg.disposed.load(Ordering::Acquire),
                    )
                });
            let (effective, reuse) = frame
                .activate(&reg, reused.is_some(), changed, updating)
                .inspect_err(|e| reg.signal.failure(Some(e.clone())))?;
            let mut failure = None;
            let active = if let Some(active) = reused.filter(|_| reuse) {
                active
            } else {
                // Branches retain the same manifest, including typed name
                // reservations. Private routes remain in the inherited labels.
                let mut part = Started::new(owner.manifest.clone());
                self.journal
                    .get_or_insert_default()
                    .loading
                    .push(reg.signal.stage(FiberState::Loading));
                let fiber = Fiber::for_reg(&reg);
                let labels = reg
                    .labels
                    .configured(effective.clone())
                    .push(Attribute::Branch {
                        fiber: fiber.clone(),
                        // Calls and cleanup share this immutable activation view.
                        // Keep only the keys, never the registration or its body.
                        imports: reg.required.iter().map(|dep| dep.key()).collect(),
                        #[cfg(feature = "scheduling")]
                        tasks: Arc::default(),
                    });
                part.local.branch = Some(fiber);
                let events = ComponentEvents {
                    owner: owner.clone(),
                };
                // The preparation owns unfinished effects even if the caller
                // drops the async startup future at an arbitrary await.
                self.staging = Some(Box::new(Mutex::new(Staging {
                    part,
                    labels: labels.clone(),
                    owner: owner.clone(),
                    bindings: self
                        .snapshot
                        .get_or_insert_with(|| Arc::new(bindings.clone()))
                        .clone(),
                })));
                let mut setup = StartContext {
                    bindings,
                    component: &mut self
                        .staging
                        .as_mut()
                        .expect("staged body")
                        .get_mut()
                        .expect("stage")
                        .part,
                    events: &events,
                    task_pool,
                    pending_tasks,
                    preparation,
                    labels: labels.clone(),
                };
                let result = match &reg.apply {
                    Body::Sync(apply) => run_component(|| apply(&mut setup, effective.clone())),
                    Body::Async(_) if !startup.allow_async => {
                        Err("local plugin requires asynchronous startup".to_owned())
                    }
                    Body::Async(apply) => {
                        match run_component(|| Ok(apply(setup, effective.clone()))) {
                            Ok(future) => startup.run(future).await,
                            Err(reason) => Err(reason),
                        }
                    }
                };
                let part = self
                    .staging
                    .take()
                    .expect("staged body")
                    .into_inner()
                    .expect("stage")
                    .part;
                let release = Release {
                    entries: Mutex::new(part.cleanup),
                    owner: owner.clone(),
                    labels,
                };
                failure = result.err();
                if !part.bindings.is_empty() || !part.contributions.is_empty() {
                    failure.get_or_insert_with(|| {
                        "local injection cannot replace a static export or setting".to_owned()
                    });
                }
                reg.signal.failure(failure.clone());
                Arc::new(Active {
                    registration: reg.clone(),
                    sources,
                    release,
                    listeners: part.listeners,
                    local: part.local,
                })
            };
            let mount = Arc::new(Mounted {
                bindings: self
                    .snapshot
                    .get_or_insert_with(|| Arc::new(bindings.clone()))
                    .clone(),
                active,
            });
            // Retain even a failed start through rollback. Its cleanup errors
            // must reach the owner and its exclusive lease, just like apply.
            if let Some(error) = failure {
                self.active.push(mount);
                return Err(error);
            }
            if reg.disposed.load(Ordering::Acquire) {
                self.active.push(mount);
                return Err("local registration cancelled during startup".into());
            }
            if !mount.active.local.isolated.is_empty() {
                self.snapshot = None;
                bindings.spaces.extend(&mount.active.local);
            }
            registrations.extend(mount.active.local.fibers.iter().cloned());
            self.journal.get_or_insert_default().append(
                owner,
                mount.active.release.labels.parent_key(),
                &mut registrations,
            );
            self.active.push(mount);
        }
        if self.active.len() > start {
            self.by_owner
                .insert(owner.manifest.id, start..self.active.len());
        }
        Ok(())
    }
    pub(crate) fn listeners(
        &self,
        id: &'static str,
    ) -> impl Iterator<Item = (&Arc<Listener>, Option<ListenerOwner>)> {
        let range = self.by_owner.get(id).cloned().unwrap_or(0..0);
        self.active[range]
            .iter()
            .map(|m| &m.active)
            .flat_map(|item| {
                item.listeners.iter().map(move |slot| {
                    (
                        slot,
                        Some(ListenerOwner(Arc::downgrade(&item.registration))),
                    )
                })
            })
    }
    pub(crate) async fn finish(&mut self, errors: &mut Vec<crate::CleanupFailure>) {
        // Hold transition guards through rollback, including asynchronous
        // disposers. A waiter must never see a partially reclaimed candidate.
        let _loading = self
            .journal
            .as_mut()
            .map(|j| std::mem::take(&mut j.loading));
        if let Some(stage) = self.staging.take() {
            let stage = stage.into_inner().expect("stage");
            errors.extend(
                crate::resource::cleanup_entries(
                    stage.part.cleanup,
                    &stage.owner.context,
                    &stage.owner.manifest,
                    &stage.bindings,
                    stage.labels,
                )
                .await,
            );
        }
        while let Some(slot) = self.active.pop() {
            if let Some(mount) = Arc::into_inner(slot)
                && let Some(active) = Arc::into_inner(mount.active)
            {
                let _unloading = active.registration.signal.stage(FiberState::Unloading);
                errors.extend(active.release.finish(&mount.bindings).await);
            }
        }
    }
}

impl StartContext<'_> {
    /// Rebuild the listener's own lightweight invocation context at dispatch.
    /// Never capture the registering setup borrow or the publisher's grants.
    pub fn on_scoped<T: Topic>(
        &mut self,
        options: ListenerOptions,
        listener: impl for<'a> Fn(CallContext<'a>, &T::Payload) -> StartResult + Send + Sync + 'static,
    ) -> Result<ListenerDisposer, MessageError> {
        self.on_scoped_at::<T>(T::ID, options, listener)
    }

    #[doc(hidden)]
    pub fn on_scoped_at<T: Topic>(
        &mut self,
        topic: crate::TopicId,
        options: ListenerOptions,
        listener: impl for<'a> Fn(CallContext<'a>, &T::Payload) -> StartResult + Send + Sync + 'static,
    ) -> Result<ListenerDisposer, MessageError> {
        self.events
            .allow_at::<T>(topic, &self.component.manifest.observes)?;
        let labels = self.labels.clone();
        let owner = self.events.owner.clone();
        let entry = Listener::scoped::<T>(
            topic,
            move |view, value| {
                let generation = view.generation;
                #[cfg(feature = "scheduling")]
                let labels = labels.receiving(view.receiver.as_ref());
                listener(
                    CallContext {
                        #[cfg(feature = "scheduling")]
                        request: view.request,
                        origin: &owner.context,
                        owner: &owner.manifest,
                        local: View::published(labels.clone()),
                        bindings: &generation.bindings,
                        invocation: None,
                        access: ServiceAccess::Committed(generation),
                    },
                    value,
                )
            },
            options,
        );
        Ok(self.track_listener(entry))
    }
}

// Readers retain one object across the entire call. A swap never holds the
// value lock while executing plugin code or destroying the old object.
pub(super) struct Value<S: Service>(std::sync::RwLock<Arc<Box<S::Api>>>);
impl<S: Service> Value<S> {
    pub(super) fn new(value: Box<S::Api>) -> Self {
        Self(std::sync::RwLock::new(Arc::new(value)))
    }
    pub(super) fn read(&self) -> Arc<Box<S::Api>> {
        self.0.read().expect("service value").clone()
    }
    fn replace(&self, next: Arc<Box<S::Api>>) -> Arc<Box<S::Api>> {
        std::mem::replace(&mut *self.0.write().expect("service value"), next)
    }
}

impl StartContext<'_> {
    pub fn set<S: Service>(&mut self, value: Box<S::Api>) -> StartResult {
        let key = ServiceKey::unnamed(S::ID);
        if self.component.local.declares(key) && !self.component.bindings.contains_key(&key) {
            return self.publish_key::<S>(key, value);
        }
        self.context().set::<S>(value)
    }
    pub fn set_named<S: Service>(&mut self, name: &'static str, value: Box<S::Api>) -> StartResult {
        let key = ServiceKey::named(S::ID, name);
        if self.component.local.declares(key) && !self.component.bindings.contains_key(&key) {
            return self.publish_key::<S>(key, value);
        }
        self.context().set_named::<S>(name, value)
    }
}
impl CallContext<'_> {
    pub fn set<S: Service>(&self, value: Box<S::Api>) -> StartResult {
        self.set_key::<S>(ServiceKey::unnamed(S::ID), value)
    }
    pub fn set_named<S: Service>(&self, name: &'static str, value: Box<S::Api>) -> StartResult {
        self.set_key::<S>(ServiceKey::named(S::ID, name), value)
    }
    fn set_key<S: Service>(&self, key: ServiceKey, value: Box<S::Api>) -> StartResult {
        let binding = self
            .local
            .resolve(self.bindings, key)
            .or_else(|| self.local.own(self.bindings, key))
            .and_then(|entry| entry.upgrade())
            .ok_or_else(|| CallError::Unavailable(S::ID).with_name(key.name))?;
        let same_branch = match (binding.branch.as_ref(), self.local.labels.branch()) {
            (None, None) => true,
            (Some(a), Some(b)) => a.0.ptr_eq(&b.0) && !a.revoked(),
            _ => false,
        };
        if !same_branch
            || !binding.instance.context.same_instance(self.origin)
            || matches!(self.access, ServiceAccess::Cleaning)
        {
            return Err(CallError::UndeclaredDependency {
                component: self.owner.id,
                service: S::ID,
            }
            .with_name(key.name)
            .into());
        }
        binding.checked_view::<S>(self.bindings, self.access, key, None)?;
        let current = binding
            .service
            .downcast_ref::<Value<S>>()
            .ok_or("set requires a single SDK-provided service object")?;
        let next = Arc::new(value);
        let old = if let ServiceAccess::Committed(view) = self.access {
            let state = binding.instance.state.upgrade().ok_or(CallError::Retired)?;
            let guard = state.lock().expect("kernel state");
            // A draining callback can finish against its original view, but
            // cannot publish a change after its authority has been revoked.
            if !guard
                .current_owner(&binding.instance)
                .is_some_and(|g| Arc::ptr_eq(g, view))
            {
                return Err(CallError::Retired.into());
            }
            view.provider_available(binding.component())?;
            current.replace(next)
        } else {
            current.replace(next)
        };
        // User code in Drop must run outside both locks.
        drop(old);
        Ok(())
    }
}
