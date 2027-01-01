use std::any::Any;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::ListenerOptions;
use crate::assembly::DependencyRoutes;
use crate::inline_event::Listener;
use crate::preparation_cancellation::PreparationAttempt;
use crate::runtime::{Admission, Generation, State};
#[cfg(feature = "scheduling")]
use crate::scheduling::{ChannelScope, Clock, Request, ServicePool};
use crate::task::{PendingTasks, TaskOwner, TaskPool};
#[cfg(feature = "scheduling")]
use crate::{CallOptions, ScheduleError};
use crate::{ComponentEvents, Manifest, Service, ServiceId, ServiceKey, TaskContext};
use crate::{EmitError, ListenerDisposer, MessageError, Topic};

pub type ComponentError = Box<dyn Error + Send + Sync>;
pub type StartResult = Result<(), ComponentError>;
/// An asynchronous operation that may borrow its service for one admitted call.
pub type ServiceFuture<'call, R> = Pin<Box<dyn Future<Output = R> + Send + 'call>>;

/// A driver that must borrow its caller's state across an awaited dependency.
/// Both views expire with the operation. SDK clients use the closure adapter.
#[doc(hidden)]
pub trait ServiceOperation<S: Service, R> {
    fn invoke<'call>(self, api: &'call S::Api, ctx: CallContext<'call>) -> ServiceFuture<'call, R>
    where
        Self: 'call;
}

impl<S: Service, R, F> ServiceOperation<S, R> for F
where
    F: for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
{
    fn invoke<'call>(self, api: &'call S::Api, ctx: CallContext<'call>) -> ServiceFuture<'call, R>
    where
        Self: 'call,
    {
        self(api, ctx)
    }
}
pub(crate) enum Cleanup {
    Listener(Arc<Listener>),
    #[cfg(feature = "ctx")]
    Group(Arc<crate::effect::Group>),
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    Task(Arc<dyn crate::effect::TaskCleanup>),
    Effect(Arc<crate::effect::Effect>),
    Sync(Box<dyn for<'call> FnOnce(CallContext<'call>) -> StartResult + Send>),
    Async(
        Box<dyn for<'call> FnOnce(CallContext<'call>) -> ServiceFuture<'call, StartResult> + Send>,
    ),
}

#[derive(Clone)]
pub(crate) struct Bindings {
    #[cfg(feature = "ctx")]
    pub(crate) unready: Option<Arc<std::collections::BTreeSet<ServiceKey>>>,
    #[cfg(feature = "ctx")]
    pub(crate) spaces: scoped::Spaces,
    policies: Option<Arc<crate::interception::Policies>>,
    pub(crate) parent: Option<Arc<crate::runtime::ParentView>>,
    // A task may outlive its host. Pin only the transitive dependencies
    // needed for its cleanup, never the entire parent assembly.
    pub(crate) cleanup_parent: Option<Arc<crate::resource::Resources>>,
    pub(crate) services: BTreeMap<ServiceKey, Weak<Binding>>,
    routes: Arc<DependencyRoutes>,
}

impl Bindings {
    #[cfg(feature = "ctx")]
    pub(crate) fn ready(&self, key: ServiceKey) -> bool {
        !self
            .unready
            .as_ref()
            .is_some_and(|blocked| blocked.contains(&key))
    }
    pub(crate) fn new(plan: &crate::Plan) -> Self {
        Self {
            #[cfg(feature = "ctx")]
            spaces: Default::default(),
            #[cfg(feature = "ctx")]
            unready: None,
            policies: plan.policies.clone(),
            parent: None,
            cleanup_parent: None,
            services: BTreeMap::new(),
            routes: plan.routes.clone(),
        }
    }
    // A parent provider's nested dependencies must come from its own scope.
    fn origin<'a>(
        &'a self,
        key: ServiceKey,
        binding: &Binding,
        mut access: ServiceAccess<'a>,
    ) -> (&'a Self, ServiceAccess<'a>) {
        let mut current = self;
        loop {
            let parent = current.parent.as_ref().map(|p| &p.generation);
            let Some(next) = parent
                .map(|g| &g.bindings)
                .or_else(|| current.cleanup_parent.as_ref().map(|r| &r.bindings))
            else {
                break;
            };
            if !next
                .services
                .get(&key)
                .is_some_and(|candidate| std::ptr::eq(candidate.as_ptr(), binding))
            {
                break;
            }
            current = next;
            if let Some(generation) = parent
                && matches!(access, ServiceAccess::Committed(_))
            {
                access = ServiceAccess::Committed(generation);
            }
        }
        (current, access)
    }
}

// Concurrent lookups update Arc's counters while reading the same registration.
// Separate those cache lines on x86-64. This cost is per service, not per call.
#[cfg_attr(all(target_arch = "x86_64", feature = "scheduling"), repr(align(64)))]
pub(crate) struct Binding {
    #[cfg(feature = "ctx")]
    branch: Option<scoped::Fiber>,
    #[cfg(feature = "ctx")]
    labels: scoped::Labels,
    owner: Arc<Manifest>,
    // Position in this immutable manifest, checked when the binding is created.
    export: usize,
    instance: Arc<TaskOwner>,
    service: Box<dyn Any + Send + Sync>,
}

mod client;
mod imports;
pub(crate) use imports::ImportIndex;
#[cfg(all(feature = "ctx", feature = "scheduling"))]
mod certified;
#[cfg(all(feature = "ctx", feature = "scheduling"))]
pub(crate) mod dispatch;
#[cfg(all(feature = "scheduling", feature = "contract-metadata"))]
pub(crate) mod local;
#[cfg(feature = "scheduling")]
mod replicas;
#[cfg(feature = "ctx")]
pub(crate) mod scoped;
#[cfg(all(feature = "ctx", feature = "scheduling"))]
pub use certified::InvocationGrant;
pub use client::{ClientService, ServiceProxy};

enum ApiRef<'a, T: ?Sized> {
    Borrowed(&'a T),
    #[cfg(any(feature = "ctx", feature = "scheduling"))]
    Replica(Arc<Box<T>>),
}

impl<T: ?Sized> AsRef<T> for ApiRef<'_, T> {
    fn as_ref(&self) -> &T {
        match self {
            Self::Borrowed(api) => api,
            #[cfg(any(feature = "ctx", feature = "scheduling"))]
            Self::Replica(api) => api,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ServiceAccess<'view> {
    Committed(&'view Arc<Generation>),
    Preparing,
    Cleaning,
}

impl Binding {
    #[cfg(feature = "scheduling")]
    pub(crate) fn pool(&self) -> Option<&Arc<ServicePool>> {
        self.instance.services.as_ref()
    }

    #[cfg(feature = "scheduling")]
    #[inline]
    fn try_enter<'a, 's>(
        &self,
        mut request: Request<'a>,
        scope: impl FnOnce() -> ChannelScope<'s>,
    ) -> Result<(Option<crate::scheduling::Permit<'_>>, Request<'a>), CallError> {
        if request.signal.is_some_and(|s| s.cancelled()) {
            return Err(ScheduleError::Cancelled.into());
        }
        request.options = request
            .options
            .bounded(self.pool().and_then(|p| p.policy.timeout));
        if request.options.expired() {
            return Err(ScheduleError::DeadlineExceeded.into());
        }
        Ok((
            self.pool()
                .map(|pool| pool.try_call(scope, &request.options))
                .transpose()?,
            request,
        ))
    }

    #[inline]
    pub(crate) fn matches<S: Service>(&self, key: ServiceKey) -> bool {
        self.owner
            .exports
            .get(self.export)
            .is_some_and(|e| e.matches::<S>(key))
    }

    pub(crate) fn component(&self) -> &'static str {
        self.owner.id
    }

    // Lookup and invocation use the same identity and revocation checks. A
    // lookup never takes a replica, an execution permit, or a service reference.
    fn checked_view<'call, S: Service>(
        &self,
        bindings: &'call Bindings,
        access: ServiceAccess<'call>,
        key: ServiceKey,
        caller: Option<&crate::Context>,
    ) -> Result<(&'call Bindings, ServiceAccess<'call>), CallError> {
        #[cfg(feature = "ctx")]
        if self.branch.as_ref().is_some_and(scoped::Fiber::revoked) {
            return Err(CallError::Unavailable(key.service).with_name(key.name));
        }
        if !self.matches::<S>(key) {
            return Err(CallError::InterfaceMismatch(key.service).with_name(key.name));
        }
        let caller_view = access;
        let (bindings, access) = bindings.origin(key, self, access);
        match access {
            ServiceAccess::Committed(generation) => {
                generation.provider_available(self.component())?
            }
            ServiceAccess::Preparing if self.instance.is_cancelled() => {
                return Err(CallError::Withdrawn(self.component()));
            }
            _ => {}
        }
        // Preserve the provider's fault as the primary cause. A withdrawn
        // consumer also loses the right to enter still-healthy dependencies.
        if let (ServiceAccess::Committed(view), Some(consumer)) = (caller_view, caller) {
            view.provider_available(consumer.component())?;
        }
        Ok((bindings, access))
    }

    fn invocation<'call, S: Service>(
        &'call self,
        bindings: &'call Bindings,
        access: ServiceAccess<'call>,
        key: ServiceKey,
        member: Option<&'call DependencyMember<'_, S>>,
        #[cfg(feature = "scheduling")] request: Request<'call>,
    ) -> Result<(ApiRef<'call, S::Api>, CallContext<'call>), CallError> {
        // All dependency paths carry the requested key and its labels together.
        // Only host entry has no member. Capture before crossing into a parent.
        let policies = bindings.policies.as_deref();
        let (bindings, access) =
            self.checked_view::<S>(bindings, access, key, member.map(|m| m.consumer))?;
        // checked_view matched this exact export against S and the target.
        // The pinned binding keeps the immutable declaration alive.
        let invocation = crate::interception::Invocation {
            caller: member.map(|m| (m.consumer, m.requested_name)),
            export: &self.owner.exports[self.export],
            policies,
            #[cfg(feature = "ctx")]
            derived: member.map(|m| &m.layers),
        };
        let api = self
            .service
            .downcast_ref::<Box<S::Api>>()
            .map(|api| ApiRef::Borrowed(api.as_ref()));
        #[cfg(feature = "ctx")]
        let api = api.or_else(|| {
            self.service
                .downcast_ref::<scoped::Value<S>>()
                .map(|s| ApiRef::Replica(s.read()))
        });
        #[cfg(feature = "scheduling")]
        let api = api.or_else(|| {
            if let Some(table) = self.service.downcast_ref::<replicas::Table>() {
                return table.get::<S>(request.slot).map(ApiRef::Replica);
            }
            self.service
                .downcast_ref::<Vec<Box<S::Api>>>()?
                .get(request.slot)
                .map(|api| ApiRef::Borrowed(api.as_ref()))
        });
        let api =
            api.ok_or_else(|| CallError::InterfaceMismatch(key.service).with_name(key.name))?;
        // Admission and rechecking the binding may have contended on locks.
        #[cfg(feature = "scheduling")]
        if request.signal.is_some_and(|s| s.cancelled()) {
            return Err(ScheduleError::Cancelled.into());
        }
        #[cfg(feature = "scheduling")]
        if request.options.expired() {
            return Err(ScheduleError::DeadlineExceeded.into());
        }
        Ok((
            api,
            CallContext {
                #[cfg(feature = "ctx")]
                local: scoped::View::published(self.labels.clone()),
                #[cfg(feature = "scheduling")]
                request,
                invocation: Some(invocation),
                origin: &self.instance.context,
                owner: &self.owner,
                bindings,
                access,
            },
        ))
    }
}

pub(crate) struct Started {
    #[cfg(feature = "ctx")]
    pub(crate) local: scoped::Local,
    pub(crate) contributions: Vec<Weak<crate::context::Contribution>>,
    pub(crate) manifest: Arc<Manifest>,
    pub(crate) bindings: BTreeMap<ServiceKey, Arc<Binding>>,
    pub(crate) cleanup: Vec<Cleanup>,
    pub(crate) listeners: Vec<Arc<Listener>>,
}

impl Started {
    pub(crate) fn new(manifest: Arc<Manifest>) -> Self {
        Self {
            manifest,
            #[cfg(feature = "ctx")]
            local: Default::default(),
            contributions: Vec::new(),
            bindings: BTreeMap::new(),
            cleanup: Vec::new(),
            listeners: Vec::new(),
        }
    }
}

/// Capabilities borrowed by a component during startup.
pub struct StartContext<'a> {
    #[cfg(feature = "ctx")]
    pub(crate) labels: scoped::Labels,
    pub(crate) bindings: &'a Bindings,
    pub(crate) component: &'a mut Started,
    pub(crate) events: &'a ComponentEvents,
    pub(crate) task_pool: &'a Arc<TaskPool>,
    pub(crate) pending_tasks: &'a mut PendingTasks,
    pub(crate) preparation: Option<&'a PreparationAttempt>,
}

impl StartContext<'_> {
    /// Inspect host support without dispatching any work before publication.
    #[cfg(feature = "scheduling")]
    pub fn has_async_queue(&self) -> bool {
        self.task_pool.has_async_queue()
    }

    /// Shorten all startup borrows together for a scoped SDK facade.
    #[doc(hidden)]
    pub fn reborrow(&mut self) -> StartContext<'_> {
        StartContext {
            #[cfg(feature = "ctx")]
            labels: self.labels.clone(),
            bindings: self.bindings,
            component: self.component,
            events: self.events,
            task_pool: self.task_pool,
            pending_tasks: self.pending_tasks,
            preparation: self.preparation,
        }
    }

    /// Whether the host requested cancellation of this preparation.
    pub fn preparation_cancelled(&self) -> bool {
        self.preparation
            .is_some_and(PreparationAttempt::is_cancelled)
    }

    /// Wait for a cancellation request, returning false when the wait budget
    /// expires or the host prepared this assembly without cancellation control.
    pub fn wait_for_preparation_cancellation(&self, budget: Duration) -> bool {
        self.preparation.is_some_and(|attempt| attempt.wait(budget))
    }

    /// Register a synchronous listener that becomes visible when this instance commits.
    pub fn on<T: Topic>(
        &mut self,
        callback: impl Fn(&T::Payload) -> StartResult + Send + Sync + 'static,
    ) -> Result<ListenerDisposer, MessageError> {
        self.on_with_options::<T>(ListenerOptions::default(), callback)
    }

    /// Register a listener that is claimed by at most one dispatch.
    pub fn once<T: Topic>(
        &mut self,
        callback: impl Fn(&T::Payload) -> StartResult + Send + Sync + 'static,
    ) -> Result<ListenerDisposer, MessageError> {
        self.on_with_options::<T>(
            ListenerOptions {
                once: true,
                prepend: false,
            },
            callback,
        )
    }

    /// Register in ordinary assembly order or prepend ahead of the other listeners.
    pub fn on_with_options<T: Topic>(
        &mut self,
        options: ListenerOptions,
        callback: impl Fn(&T::Payload) -> StartResult + Send + Sync + 'static,
    ) -> Result<ListenerDisposer, MessageError> {
        self.events.allow::<T>(&self.component.manifest.observes)?;
        let listener = Listener::new::<T>(callback, options);
        Ok(self.track_listener(listener))
    }

    fn track_listener(&mut self, listener: Arc<Listener>) -> ListenerDisposer {
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        let listener = {
            let mut listener = listener;
            if self.meta::<dispatch::Global>().is_some() {
                let slot = Arc::get_mut(&mut listener).expect("unpublished listener");
                Arc::get_mut(&mut slot.visibility)
                    .expect("unpublished visibility")
                    .global = true;
            }
            listener
        };
        let token = ListenerDisposer(Arc::downgrade(&listener));
        // The owner already holds this registration. Keep its cleanup in
        // order without allocating a closure or capturing another context.
        self.component
            .cleanup
            .push(Cleanup::Listener(listener.clone()));
        self.component.listeners.push(listener);
        token
    }

    /// Obtain this instance's declared event access. The handle can be passed
    /// to the service or its owned tasks and becomes usable on commit.
    pub fn events(&self) -> ComponentEvents {
        self.events.clone()
    }

    /// Reserve a managed background task for this component. Its callback can
    /// start after publication and its resources remain available until it exits.
    /// Preparation uses both the scope limit and any configured kernel task limit.
    pub fn spawn_on_activation(
        &mut self,
        name: &str,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        self.pending_tasks
            .add(self.task_pool, &self.events.owner, name, false, task)
    }

    /// A managed activation task whose error or panic withdraws its instance.
    pub fn spawn_critical_on_activation(
        &mut self,
        name: &str,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        self.pending_tasks
            .add(self.task_pool, &self.events.owner, name, true, task)
    }

    /// Reserve an asynchronous task for dispatch after this instance commits.
    /// It uses the host's executor and the normal background task quota.
    pub fn spawn_on_activation_async(
        &mut self,
        name: &str,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> ServiceFuture<'scope, StartResult>
        + Send
        + 'static,
    ) -> Result<(), CallError> {
        self.pending_tasks.add_async(
            self.task_pool,
            &self.events.owner,
            name,
            false,
            Box::new(task),
        )
    }

    /// Reserve an asynchronous activation task that determines availability.
    pub fn spawn_critical_on_activation_async(
        &mut self,
        name: &str,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> ServiceFuture<'scope, StartResult>
        + Send
        + 'static,
    ) -> Result<(), CallError> {
        self.pending_tasks.add_async(
            self.task_pool,
            &self.events.owner,
            name,
            true,
            Box::new(task),
        )
    }

    #[doc(hidden)]
    pub fn with_dependency<S: Service, R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        self.context().with_dependency::<S, R>(run)
    }

    #[doc(hidden)]
    pub fn with_dependency_named<S: Service, R>(
        &self,
        name: &'static str,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        self.context().with_dependency_named::<S, R>(name, run)
    }

    /// Await a dependency in the private startup view.
    #[doc(hidden)]
    pub fn with_dependency_async<'startup, S: Service, R: 'startup>(
        &'startup self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>
        + Send
        + 'startup,
    ) -> impl Future<Output = Result<R, CallError>> + Send + 'startup {
        let context = self.context();
        async move { context.with_dependency_async::<S, R>(run).await }
    }

    /// Await a named dependency in the private startup view.
    #[doc(hidden)]
    pub fn with_dependency_named_async<'startup, S: Service, R: 'startup>(
        &'startup self,
        name: &'static str,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>
        + Send
        + 'startup,
    ) -> impl Future<Output = Result<R, CallError>> + Send + 'startup {
        let context = self.context();
        async move { context.with_dependency_named_async::<S, R>(name, run).await }
    }

    /// Inspect and invoke the group's members during startup.
    pub fn dependency_group<S: Service>(
        &self,
        name: &'static str,
    ) -> Result<impl ExactSizeIterator<Item = DependencyMember<'_, S>>, CallError> {
        self.context().dependency_group::<S>(name)
    }

    /// Provide a value under the key carried by S. Do not interpret a callable value as a factory.
    pub fn provide<S: Service>(&mut self, service: Box<S::Api>) -> StartResult {
        self.publish_key::<S>(ServiceKey::unnamed(S::ID), service)
    }

    /// Backwards-compatible spelling for existing native providers.
    pub fn publish<S: Service>(&mut self, service: Box<S::Api>) -> StartResult {
        self.provide::<S>(service)
    }

    /// Provide the implementation for a named declaration.
    pub fn provide_named<S: Service>(
        &mut self,
        name: &'static str,
        service: Box<S::Api>,
    ) -> StartResult {
        self.publish_key::<S>(ServiceKey::named(S::ID, name), service)
    }

    /// Backwards-compatible spelling for existing native providers.
    pub fn publish_named<S: Service>(
        &mut self,
        name: &'static str,
        service: Box<S::Api>,
    ) -> StartResult {
        self.provide_named::<S>(name, service)
    }

    fn publish_key<S: Service>(&mut self, key: ServiceKey, service: Box<S::Api>) -> StartResult {
        #[cfg(feature = "scheduling")]
        if self
            .component
            .manifest
            .schedule
            .is_some_and(|p| p.replicas() != 1 || p.elastic())
        {
            return Err(ScheduleError::InvalidConfiguration.into());
        }
        #[cfg(feature = "ctx")]
        if self.component.manifest.dynamic_lookups {
            return self.install::<S>(key, Box::new(scoped::Value::<S>::new(service)));
        }
        self.install::<S>(key, Box::new(service))
    }

    /// Create only the handlers. The plugin's registrations and effects run once.
    #[cfg(feature = "scheduling")]
    pub fn provide_factory<S: Service>(
        &mut self,
        name: Option<&'static str>,
        factory: impl Fn(usize) -> Result<Box<S::Api>, ComponentError> + Send + Sync + 'static,
    ) -> StartResult {
        let schedule = self
            .component
            .manifest
            .schedule
            .ok_or(ScheduleError::InvalidConfiguration)?;
        let key = ServiceKey {
            service: S::ID,
            name,
        };
        if self.component.manifest.export_position::<S>(key).is_none()
            || self.component.bindings.contains_key(&key)
        {
            return Err(ScheduleError::InvalidConfiguration.into());
        }
        if schedule.elastic() {
            let table = replicas::Table::new::<S>(schedule.replicas(), factory)?;
            return self.install::<S>(key, Box::new(table));
        }
        let handlers = (0..schedule.replicas())
            .map(factory)
            .collect::<Result<Vec<_>, _>>()?;
        self.install::<S>(key, Box::new(handlers))
    }

    /// Backwards-compatible factory entry point. Ordinary objects use `provide`.
    #[cfg(feature = "scheduling")]
    pub fn publish_replicas<S: Service>(
        &mut self,
        name: Option<&'static str>,
        factory: impl Fn(usize) -> Result<Box<S::Api>, ComponentError> + Send + Sync + 'static,
    ) -> StartResult {
        self.provide_factory::<S>(name, factory)
    }

    fn install<S: Service>(
        &mut self,
        key: ServiceKey,
        service: Box<dyn Any + Send + Sync>,
    ) -> StartResult {
        #[cfg(feature = "ctx")]
        if let Some(label) = self.labels.lookup(key) {
            return self.install_isolated::<S>(label, key, service);
        }
        let manifest = &self.component.manifest;
        let Some(export) = manifest.export_position::<S>(key) else {
            return Err(format!("{} did not declare export {key}", manifest.id).into());
        };
        let std::collections::btree_map::Entry::Vacant(entry) = self.component.bindings.entry(key)
        else {
            return Err(format!("{} published {key} twice", manifest.id).into());
        };
        entry.insert(Arc::new(Binding {
            #[cfg(feature = "ctx")]
            branch: None,
            #[cfg(feature = "ctx")]
            labels: self.labels.clone(),
            owner: manifest.clone(),
            export,
            instance: self.events.owner.clone(),
            service,
        }));
        Ok(())
    }

    /// Own a synchronous cleanup in the component, including failed startup.
    pub fn defer(
        &mut self,
        cleanup: impl for<'call> FnOnce(CallContext<'call>) -> StartResult + Send + 'static,
    ) {
        #[cfg(feature = "ctx")]
        let labels = self.cleanup_labels();
        self.component
            .cleanup
            .push(Cleanup::Sync(Box::new(move |ctx| {
                #[cfg(feature = "ctx")]
                let ctx = ctx.with_cleanup_labels(labels);
                cleanup(ctx)
            })));
    }

    /// Borrow the same private dependency view as with_dependency_async.
    /// It cannot outlive apply, or acquire a committed registration grant.
    #[doc(hidden)]
    #[cfg(all(feature = "ctx", feature = "contract-metadata", feature = "scheduling"))]
    pub fn startup_view(&self) -> CallContext<'_> {
        self.context()
    }

    fn context(&self) -> CallContext<'_> {
        CallContext {
            #[cfg(feature = "ctx")]
            local: scoped::View::preparing(self.labels.clone(), self.component),
            #[cfg(feature = "scheduling")]
            request: Request::default(),
            origin: self.plugin(),
            invocation: None,
            owner: &self.component.manifest,
            bindings: self.bindings,
            access: ServiceAccess::Preparing,
        }
    }
}

/// A service invocation's borrowed view of its declared dependencies.
pub struct CallContext<'a> {
    #[cfg(feature = "ctx")]
    pub(crate) local: scoped::View<'a>,
    #[cfg(feature = "scheduling")]
    pub(crate) request: Request<'a>,
    pub(crate) invocation: Option<crate::interception::Invocation<'a>>,
    pub(crate) origin: &'a crate::Context,
    pub(crate) owner: &'a Manifest,
    pub(crate) bindings: &'a Bindings,
    pub(crate) access: ServiceAccess<'a>,
}

impl<'view> CallContext<'view> {
    #[cfg(feature = "ctx")]
    pub(crate) fn with_cleanup_labels(mut self, labels: scoped::Labels) -> Self {
        self.local.labels = labels;
        self
    }
    /// An entry plugin may only select a group the host granted to this
    /// activation. Nested consumers cannot reclassify their upstream request.
    #[cfg(feature = "scheduling")]
    pub fn with_flow(&self, grant: &FlowGrant) -> Result<Self, CallError> {
        if !matches!(self.access, ServiceAccess::Committed(_))
            || self.invocation.is_none()
            || self.caller().is_some()
            || !self.origin.same_instance(&grant.owner)
            || self.request.options.group != 0
        {
            return Err(ScheduleError::PermissionDenied.into());
        }
        let mut child = self.derive_request();
        child.request.options.group = grant.group.get();
        Ok(child)
    }

    #[doc(hidden)]
    #[cfg(all(feature = "ctx", feature = "contract-metadata", feature = "scheduling"))]
    pub fn with_envelope<'a, T: Send + Sync + 'static>(&'a self, value: &'a T) -> CallContext<'a> {
        let mut context = self.derive_request();
        context.request.envelope = Some(value);
        context
    }
    #[doc(hidden)]
    #[cfg(all(feature = "ctx", feature = "contract-metadata", feature = "scheduling"))]
    pub fn envelope<T: 'static>(&self) -> Option<&T> {
        self.request.envelope?.downcast_ref()
    }
    /// Deadline and handler selection belong to this call, never to shared plugin state.
    #[cfg(feature = "scheduling")]
    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.request.options.deadline
    }

    /// A read-only view of the caller's cancellation and effective deadline.
    /// An ordinary service switch alone must not cancel an admitted call.
    #[cfg(feature = "scheduling")]
    pub fn cancelled(&self) -> bool {
        self.request.options.expired() || self.request.signal.is_some_and(|s| s.cancelled())
    }

    #[cfg(feature = "scheduling")]
    pub fn replica(&self) -> usize {
        self.request.slot
    }

    /// Opaque identity propagated from the host. It grants no access by itself.
    #[cfg(feature = "scheduling")]
    pub fn route_id(&self) -> Option<std::num::NonZeroU64> {
        self.request.options.route
    }

    /// Derive a view for subsequent calls without changing caller identity or group.
    #[cfg(feature = "scheduling")]
    pub fn with_payload_bytes(&self, bytes: usize) -> Self {
        let mut child = self.derive_request();
        child.request.options.bytes = bytes;
        child
    }

    /// An SDK adapter may account for additional wire bytes, but must not
    /// reset the caller's existing charge, deadline, cancellation or scope.
    #[doc(hidden)]
    #[cfg(feature = "scheduling")]
    pub fn with_payload_floor(&self, bytes: usize) -> Self {
        let mut child = self.derive_request();
        child.request.options = child.request.options.at_least_bytes(bytes);
        child
    }

    #[cfg(feature = "scheduling")]
    pub fn with_timeout(&self, shorter: Duration) -> Self {
        match std::time::Instant::now().checked_add(shorter) {
            Some(at) => self.with_deadline(at),
            None => self.derive_request(),
        }
    }

    /// A resident adapter must drop this hold only after its external
    /// execution has actually exited. It cannot start another operation.
    #[doc(hidden)]
    #[cfg(all(feature = "scheduling", feature = "ctx", feature = "contract-metadata"))]
    pub fn hold_execution(&self) -> Option<Arc<dyn Send + Sync>> {
        self.request.inline?.external.hold()
    }

    /// Preserve an in-process adapter's absolute instant, even after expiry.
    #[doc(hidden)]
    #[cfg(feature = "scheduling")]
    pub fn with_deadline(&self, at: std::time::Instant) -> Self {
        let mut child = self.derive_request();
        child.request.options = child.request.options.with_deadline(at);
        child
    }

    #[inline]
    fn derive_request(&self) -> Self {
        Self {
            #[cfg(feature = "ctx")]
            local: self.local.clone(),
            #[cfg(feature = "scheduling")]
            request: self.request,
            invocation: self.invocation,
            origin: self.origin,
            owner: self.owner,
            bindings: self.bindings,
            access: self.access,
        }
    }
    /// Component that owns the service receiving this invocation.
    pub fn component(&self) -> &'static str {
        self.owner.id
    }

    /// SDK codec selection only. No service handles or provider manifests are
    /// exposed. The selected codec still uses the ordinary typed import route.
    #[doc(hidden)]
    #[cfg(feature = "contract-metadata")]
    pub fn declared_imports(&self) -> &[crate::Import] {
        &self.owner.imports
    }

    /// Revision of the assembly that admitted this call.
    pub fn revision(&self) -> Option<u64> {
        match self.access {
            ServiceAccess::Committed(generation) => Some(generation.revision()),
            ServiceAccess::Preparing | ServiceAccess::Cleaning => None,
        }
    }

    /// The scope of the admitted service view. A preparing call has no published scope.
    pub fn scope(&self) -> Option<&str> {
        match self.access {
            ServiceAccess::Committed(generation) => Some(generation.scope()),
            ServiceAccess::Preparing | ServiceAccess::Cleaning => None,
        }
    }

    /// Dispatch on the enclosing call's service view, even during normal drain.
    /// A fault still revokes the affected emitters and listeners immediately.
    pub fn emit<T: Topic>(&self, payload: &T::Payload) -> Result<(), EmitError> {
        self.emit_at::<T>(T::ID, payload)
    }

    #[doc(hidden)]
    pub fn emit_at<T: Topic>(
        &self,
        topic: crate::TopicId,
        payload: &T::Payload,
    ) -> Result<(), EmitError> {
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(MessageError::Inactive(self.owner.id).into());
        };
        generation
            .events_for(self.owner.id)
            .allow_at::<T>(topic, &self.owner.emits)?;
        crate::inline_event::dispatch_admitted::<T>(topic, payload, generation, self)
    }

    /// Dispatch against the same service view as the outer call, including during drain.
    #[doc(hidden)]
    pub fn with_dependency<S: Service, R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        self.with_dependency_key::<S, R>(ServiceKey::unnamed(S::ID), run)
    }

    #[doc(hidden)]
    pub fn with_continuation<S: Service, R>(
        &self,
        parent: Option<&ServiceContinuation<'_>>,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        self.dependency::<S>(ServiceKey::unnamed(S::ID))?
            .call_continued(parent, run)
    }

    /// Dispatch to the declared name in the same service view as the outer call.
    #[doc(hidden)]
    pub fn with_dependency_named<S: Service, R>(
        &self,
        name: &'static str,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        self.with_dependency_key::<S, R>(ServiceKey::named(S::ID, name), run)
    }

    fn with_dependency_key<S: Service, R>(
        &self,
        key: ServiceKey,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        self.dependency::<S>(key)?.call(run)
    }

    /// Await a declared dependency while keeping the outer call's service view.
    #[doc(hidden)]
    pub async fn with_dependency_async<S: Service, R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<R, CallError> {
        let member = self.dependency::<S>(ServiceKey::unnamed(S::ID))?;
        member.call_operation(run).await
    }

    /// Await a named dependency while keeping the outer call's service view.
    #[doc(hidden)]
    pub async fn with_dependency_named_async<S: Service, R>(
        &self,
        name: &'static str,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<R, CallError> {
        let member = self.dependency::<S>(ServiceKey::named(S::ID, name))?;
        member.call_operation(run).await
    }

    #[doc(hidden)]
    pub async fn with_operation_async<S: Service, R>(
        &self,
        operation: impl ServiceOperation<S, R>,
    ) -> Result<R, CallError> {
        let member = self.dependency::<S>(ServiceKey::unnamed(S::ID))?;
        member.call_operation(operation).await
    }

    /// Return the declared group in configuration order. Each member has its
    /// own admission check, so the consumer can stop or continue between calls.
    ///
    /// ```compile_fail
    /// use kernel::{DependencyMember, Service, ServiceHandle, ServiceId};
    /// struct Step;
    /// impl Service for Step {
    ///     const ID: ServiceId = ServiceId { name: "step", major: 1 };
    ///     type Api = ();
    /// }
    /// fn keep_member(handle: &ServiceHandle<Step>) -> DependencyMember<'static, Step> {
    ///     handle.call(|_, ctx| ctx.dependency_group::<Step>("steps").unwrap().next().unwrap())
    ///         .unwrap()
    /// }
    /// ```
    pub fn dependency_group<S: Service>(
        &self,
        name: &'static str,
    ) -> Result<impl ExactSizeIterator<Item = DependencyMember<'view, S>> + use<'view, S>, CallError>
    {
        let key = ServiceKey::named(S::ID, name);
        self.require_import::<S>(key, true)?;
        let bindings = self.bindings;
        let access = self.access;
        let targets = bindings.routes[self.owner.id][&key]
            .group_targets()
            .expect("declared group in the service view");
        // A group is a single declared route. Isolating that route hides
        // its members without granting access to their individual names.
        #[cfg(feature = "ctx")]
        let targets = &targets[..crate::rules::visible_group_size(
            targets.len(),
            self.local.labels.lookup(key).is_some(),
        )];
        let consumer = self.origin;
        #[cfg(feature = "scheduling")]
        let request = self.request;
        #[cfg(feature = "ctx")]
        let layers = self.local.labels.clone();
        Ok(targets.iter().copied().map(move |target| DependencyMember {
            planned: None,
            #[cfg(feature = "ctx")]
            layers: layers.clone(),
            #[cfg(feature = "ctx")]
            local_binding: None,
            #[cfg(feature = "scheduling")]
            request,
            consumer,
            bindings,
            access,
            target,
            requested_name: key.name,
            marker: std::marker::PhantomData,
        }))
    }

    #[cfg(feature = "ctx")]
    // Permission for one key, shared by enumeration, lookup and invocation.
    // A grant cannot create a binding. Resolution still uses the caller's
    // committed generation, including its filtered parent exports.
    fn discoverable<S: Service>(&self, key: ServiceKey) -> bool {
        let Some(name) = key.name else { return false };
        if key.service != S::ID || !self.owner.dynamic_lookups {
            return false;
        }
        // A public binding's readiness says nothing about a local override.
        // Exact private addresses stay available through explicit get_named.
        if self.local.labels.shadows_discovery::<S>(key) {
            return false;
        }
        // Explicit imports, including aliases and group targets, keep their
        // own policy. A namespace grant must not manufacture a second path.
        let declared = self.owner.imports.iter().any(|i| i.key() == key)
            || self
                .bindings
                .routes
                .get(self.owner.id)
                .is_some_and(|r| r.values().any(|route| route.targets().contains(&key)));
        crate::rules::discovery_allowed(
            matches!(self.access, ServiceAccess::Committed(_)),
            self.owner.discovery_granted::<S>(name),
            declared,
            self.owner.export_position::<S>(key).is_some(),
        )
    }

    fn require_import<S: Service>(&self, key: ServiceKey, group: bool) -> Result<(), CallError> {
        if !self.owner.imports.iter().any(|import| {
            crate::rules::import_allowed(import.matches::<S>(key), import.is_group(), group)
        }) {
            #[cfg(feature = "ctx")]
            if !group && self.discoverable::<S>(key) {
                return Ok(());
            }
            return Err(CallError::UndeclaredDependency {
                component: self.owner.id,
                service: key.service,
            }
            .with_name(key.name));
        }
        Ok(())
    }

    fn dependency<S: Service>(
        &self,
        key: ServiceKey,
    ) -> Result<DependencyMember<'view, S>, CallError> {
        #[cfg(feature = "ctx")]
        let local_binding = self.local.resolve(self.bindings, key).or_else(|| {
            if self.owner.dynamic_lookups && self.owner.export_position::<S>(key).is_some() {
                return Some(self.local.own(self.bindings, key).unwrap_or_default());
            }
            None
        });
        #[cfg(feature = "ctx")]
        let scoped = local_binding.is_some();
        #[cfg(not(feature = "ctx"))]
        let scoped = false;
        // A private label shadows the entire public route, even if empty.
        let (target, planned) = if scoped {
            (key, None)
        } else if let ServiceAccess::Committed(view) = self.access
            && let Some((target, provider)) = view.imports.find::<S>(self.origin, key)
        {
            // Test builds cross-check each hit against the original resolver.
            debug_assert!(self.require_import::<S>(key, false).is_ok());
            debug_assert_eq!(target, self.bindings.single_target(self.owner.id, key));
            debug_assert!(
                self.bindings
                    .services
                    .get(&target)
                    .is_some_and(|p| p.ptr_eq(provider))
            );
            (target, Some(provider))
        } else {
            self.require_import::<S>(key, false)?;
            (self.bindings.single_target(self.owner.id, key), None)
        };
        Ok(DependencyMember {
            planned,
            #[cfg(feature = "ctx")]
            layers: self.local.labels.clone(),
            #[cfg(feature = "ctx")]
            local_binding,
            #[cfg(feature = "scheduling")]
            request: self.request,
            consumer: self.origin,
            bindings: self.bindings,
            access: self.access,
            target,
            requested_name: key.name,
            marker: std::marker::PhantomData,
        })
    }

    #[cfg(feature = "scheduling")]
    pub fn has_blocking_pool(&self) -> bool {
        matches!(self.access, ServiceAccess::Committed(generation) if generation.has_blocking_pool())
    }

    /// Whether this host permits finite jobs on its asynchronous executor.
    #[cfg(feature = "scheduling")]
    pub fn has_async_queue(&self) -> bool {
        matches!(self.access, ServiceAccess::Committed(generation) if generation.has_async_queue())
    }

    /// Submit a finite future through the same bounded queue as finite
    /// blocking work. The caller need not run on the host's executor.
    /// Cancellation drops the future and releases its pins before notification.
    #[cfg(feature = "scheduling")]
    pub fn spawn_async_tracked(
        &self,
        name: &str,
        payload_bytes: usize,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> ServiceFuture<'scope, StartResult>
        + Send
        + 'static,
    ) -> Result<crate::TaskReceipt, CallError> {
        let generation = self.task_view()?;
        Ok(generation
            .enqueue_finite(
                self.owner.id,
                name,
                self.with_payload_bytes(payload_bytes).request,
                crate::scheduling::FiniteTask::Async(Box::new(task)),
                crate::scheduling::Tracking::Receipt,
            )?
            .expect("tracked task"))
    }

    /// Enqueue finite synchronous work. The host must explicitly supply a
    /// shared blocking pool. Do not synchronously join another job in this pool.
    #[cfg(feature = "scheduling")]
    pub fn spawn_blocking(
        &self,
        name: &str,
        payload_bytes: usize,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(CallError::TaskOutsideCall);
        };
        let request = self.with_payload_bytes(payload_bytes).request;
        generation
            .spawn_blocking(
                self.owner.id,
                name,
                request,
                Box::new(task),
                crate::scheduling::Tracking::Detached,
            )
            .map(|_| ())
    }

    /// As spawn_blocking, with a cancellable, single-waiter completion signal.
    #[cfg(feature = "scheduling")]
    pub fn spawn_blocking_tracked(
        &self,
        name: &str,
        payload_bytes: usize,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<crate::TaskReceipt, CallError> {
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(CallError::TaskOutsideCall);
        };
        let request = self.with_payload_bytes(payload_bytes).request;
        Ok(generation
            .spawn_blocking(
                self.owner.id,
                name,
                request,
                Box::new(task),
                crate::scheduling::Tracking::Receipt,
            )?
            .expect("tracked task"))
    }

    fn task_view(&self) -> Result<&'view Arc<Generation>, CallError> {
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(CallError::TaskOutsideCall);
        };
        #[cfg(feature = "scheduling")]
        if self.request.signal.is_some_and(|signal| signal.cancelled()) {
            return Err(ScheduleError::Cancelled.into());
        }
        Ok(generation)
    }

    /// Run owned background work under the calling component. Tasks are admitted
    /// only while its committed assembly accepts new work.
    pub fn spawn_task(
        &self,
        name: &str,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        self.task_view()?
            .spawn_task(self.owner.id, name, false, task)
    }

    /// Run a task whose error or panic withdraws this component instance and
    /// the components that require it in each affected service view.
    pub fn spawn_critical_task(
        &self,
        name: &str,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        self.task_view()?
            .spawn_task(self.owner.id, name, true, task)
    }

    /// Start an owned task on the host's asynchronous executor.
    pub fn spawn_task_async(
        &self,
        name: &str,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> ServiceFuture<'scope, StartResult>
        + Send
        + 'static,
    ) -> Result<(), CallError> {
        self.task_view()?
            .spawn_async_task(self.owner.id, name, false, Box::new(task))
    }

    /// Start an asynchronous task that determines this instance's availability.
    pub fn spawn_critical_task_async(
        &self,
        name: &str,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> ServiceFuture<'scope, StartResult>
        + Send
        + 'static,
    ) -> Result<(), CallError> {
        self.task_view()?
            .spawn_async_task(self.owner.id, name, true, Box::new(task))
    }
}

/// A declared group's member borrowed from the current service view.
pub struct DependencyMember<'view, S> {
    planned: Option<&'view Weak<Binding>>,
    #[cfg(feature = "ctx")]
    local_binding: Option<Weak<Binding>>,
    #[cfg(feature = "ctx")]
    layers: scoped::Labels,
    #[cfg(feature = "scheduling")]
    request: Request<'view>,
    consumer: &'view crate::Context,
    bindings: &'view Bindings,
    access: ServiceAccess<'view>,
    target: ServiceKey,
    requested_name: Option<&'static str>,
    marker: std::marker::PhantomData<fn() -> S>,
}

#[cfg(feature = "scheduling")]
mod continuation;
#[cfg(feature = "scheduling")]
pub use continuation::{AsyncServiceContinuation, WrappedServiceOperation};

/// A live synchronous wrapper, borrowed only by its immediate call stack.
/// It has no service authority of its own and cannot cross a thread boundary.
#[doc(hidden)]
pub struct ServiceContinuation<'a> {
    #[cfg(feature = "scheduling")]
    frame: AsyncServiceContinuation<'a>,
    local: std::marker::PhantomData<&'a std::rc::Rc<()>>,
}

#[cfg(feature = "scheduling")]
pub(crate) struct ScopedLoan<'a>(pub(crate) &'a crate::scheduling::DispatchSlot);
#[cfg(feature = "scheduling")]
impl Drop for ScopedLoan<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release)
    }
}

impl<S: Service> DependencyMember<'_, S> {
    /// Enter a synchronous around-hook with normal admission. The continuation
    /// stays in the driver, never in a plugin, wire envelope, or task.
    #[doc(hidden)]
    pub fn call_wrapped<R>(
        &self,
        parent: Option<&ServiceContinuation<'_>>,
        run: impl for<'c> FnOnce(&'c S::Api, &'c ServiceContinuation<'c>) -> R,
    ) -> Result<R, CallError> {
        self.call(|api, ctx| {
            #[cfg(not(feature = "scheduling"))]
            let _ = (ctx, parent);
            run(
                api,
                &ServiceContinuation {
                    #[cfg(feature = "scheduling")]
                    frame: self.frame(&ctx, parent.map(|p| &p.frame)),
                    local: std::marker::PhantomData,
                },
            )
        })
    }

    /// A plugin can wrap a tool that it also implements. Only borrow its
    /// slot during the nested dispatch. Resolve the actual target and check
    /// the declared edge again, even when the reservation is reused.
    #[doc(hidden)]
    pub fn call_continued<R>(
        &self,
        parent: Option<&ServiceContinuation<'_>>,
        run: impl for<'c> FnOnce(&'c S::Api, CallContext<'c>) -> R,
    ) -> Result<R, CallError> {
        #[cfg(not(feature = "scheduling"))]
        let _ = parent;
        #[cfg(feature = "scheduling")]
        if let Some(first) = parent {
            let binding = self.binding()?;
            if let Some((request, _loan)) = self.borrow_frame(&binding, &first.frame)? {
                let (api, ctx) = binding.invocation::<S>(
                    self.bindings,
                    self.access,
                    self.target,
                    Some(self),
                    request,
                )?;
                return Ok(run(api.as_ref(), ctx));
            }
        }
        self.call(run)
    }

    // A nested private service of this very instance runs on the caller's
    // reservation. A concurrent sibling cannot borrow the same slot.
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    fn scoped_loan(&self, binding: &Binding) -> Result<Option<ScopedLoan<'_>>, CallError> {
        if self.local_binding.is_none() || !binding.instance.context.same_instance(self.consumer) {
            return Ok(None);
        }
        let Some(flag) = self.request.inline else {
            return Ok(None);
        };
        if flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Err(ScheduleError::WouldDeadlock.into());
        }
        Ok(Some(ScopedLoan(flag)))
    }
    #[cfg(feature = "scheduling")]
    fn channel_scope(&self) -> ChannelScope<'_> {
        ChannelScope {
            name: self.request.scope.unwrap_or_else(|| self.consumer.scope()),
            grant: match self.access {
                ServiceAccess::Committed(generation) => generation.routing_grant(self.target),
                _ => None,
            },
        }
    }
    /// The address of the selected provider within this scope.
    pub fn key(&self) -> ServiceKey {
        self.target
    }

    pub fn call<R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        let binding = self.binding()?;
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        if let Some(_loan) = self.scoped_loan(&binding)? {
            let (api, ctx) = binding.invocation::<S>(
                self.bindings,
                self.access,
                self.target,
                Some(self),
                self.request,
            )?;
            return Ok(run(api.as_ref(), ctx));
        }
        #[cfg(feature = "scheduling")]
        let caller = self.request.caller(self.consumer);
        #[cfg(feature = "scheduling")]
        let (permit, request) =
            binding.try_enter(self.request.through(&caller), || self.channel_scope())?;
        let (api, context) = binding.invocation::<S>(
            self.bindings,
            self.access,
            self.target,
            Some(self),
            #[cfg(feature = "scheduling")]
            request.enter(permit.as_ref()),
        )?;
        let result = run(api.as_ref(), context);
        #[cfg(feature = "joint-scheduling")]
        crate::scheduling::Permit::complete(permit);
        Ok(result)
    }

    pub async fn call_async<R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<R, CallError> {
        self.call_operation(run).await
    }

    #[doc(hidden)]
    pub fn call_operation<R>(
        &self,
        run: impl ServiceOperation<S, R>,
    ) -> impl Future<Output = Result<R, CallError>> {
        self.call_resolved(run, None)
    }

    // Only the immediate named call can supply the binding it just checked.
    // A retained member still resolves on first poll. Both paths recheck
    // the selected provider and caller in invocation() after admission.
    async fn call_resolved<R>(
        &self,
        run: impl ServiceOperation<S, R>,
        resolved: Option<Arc<Binding>>,
    ) -> Result<R, CallError> {
        let binding = match resolved {
            // Local overrides may be revoked independently before queueing.
            #[cfg(feature = "ctx")]
            Some(_) if self.local_binding.is_some() => self.binding()?,
            Some(binding) => binding,
            None => self.binding()?,
        };
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        let loan = self.scoped_loan(&binding)?;
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        if let Some(_loan) = loan {
            let (api, ctx) = binding.invocation::<S>(
                self.bindings,
                self.access,
                self.target,
                Some(self),
                self.request,
            )?;
            return binding
                .instance
                .clock
                .until(
                    self.request.options.deadline,
                    std::pin::pin!(async { Ok(run.invoke(api.as_ref(), ctx).await) }),
                )
                .await;
        }
        #[cfg(feature = "scheduling")]
        let caller = self.request.caller(self.consumer);
        #[cfg(feature = "scheduling")]
        if binding.pool().is_some() || self.request.options.deadline.is_some() {
            let pool = binding.pool();
            // Only the deadline may change while bounding this hop. Borrow
            // the remaining request fields from the member across admission.
            let deadline = self
                .request
                .options
                .bounded(pool.and_then(|p| p.policy.timeout))
                .deadline;
            let wait = crate::scheduling::WaitCharge::default();
            let work = std::pin::pin!(async {
                let scope = self.channel_scope();
                let check = || {
                    if self.request.signal.is_some_and(|s| s.cancelled()) {
                        return Err(ScheduleError::Cancelled.into());
                    }
                    if let ServiceAccess::Committed(caller) = self.access {
                        caller.provider_available(self.consumer.component())?;
                    }
                    let (_, access) = self.bindings.origin(self.target, &binding, self.access);
                    if let ServiceAccess::Committed(generation) = access {
                        generation.provider_available(binding.component())?;
                    }
                    Ok(())
                };
                let request = || {
                    let mut hop = self.request.through(&caller);
                    hop.options.deadline = deadline;
                    hop
                };
                let permit = match pool {
                    // Optional dependencies can form a runtime callback path.
                    // Let it use a spare slot, never wait behind its own caller.
                    Some(pool) if request().holds(&binding.instance.context) => {
                        check()?;
                        Some(pool.try_call(|| scope, &request().options).map_err(|e| {
                            if e == ScheduleError::Busy {
                                ScheduleError::WouldDeadlock
                            } else {
                                e
                            }
                        })?)
                    }
                    Some(pool) => Some(
                        pool.enter(
                            scope,
                            self.consumer.component(),
                            request().options,
                            request().callers,
                            &wait,
                            check,
                        )
                        .await?,
                    ),
                    None => None,
                };
                let (api, context) = binding.invocation::<S>(
                    self.bindings,
                    self.access,
                    self.target,
                    Some(self),
                    request().enter(permit.as_ref()),
                )?;
                let result = crate::scheduling::Permit::run(
                    permit.as_ref(),
                    Some(&self.target),
                    run.invoke(api.as_ref(), context),
                )
                .await;
                #[cfg(feature = "joint-scheduling")]
                crate::scheduling::Permit::complete(permit);
                Ok(result)
            });
            return binding
                .instance
                .clock
                .until_service(deadline, pool.map(|p| (p.as_ref(), &wait)), work)
                .await;
        }
        let (api, context) = binding.invocation::<S>(
            self.bindings,
            self.access,
            self.target,
            Some(self),
            #[cfg(feature = "scheduling")]
            self.request.through(&caller).enter(None),
        )?;
        Ok(run.invoke(api.as_ref(), context).await)
    }

    fn binding(&self) -> Result<Arc<Binding>, CallError> {
        #[cfg(feature = "ctx")]
        if let Some(local) = &self.local_binding {
            return local
                .upgrade()
                .filter(|b| !b.branch.as_ref().is_some_and(scoped::Fiber::revoked))
                .ok_or_else(|| CallError::Unavailable(S::ID).with_name(self.requested_name));
        }
        self.planned
            .or_else(|| self.bindings.services.get(&self.target))
            .and_then(Weak::upgrade)
            .ok_or_else(|| CallError::Unavailable(S::ID).with_name(self.requested_name))
    }
}

/// A callable handle to one service instance in one scope. The inner service is
/// borrowed for each call. Inherited access must remain continuously granted
/// in the issuing scope in addition to the provider being reused.
pub struct ServiceHandle<S> {
    #[cfg(feature = "scheduling")]
    pub(crate) pool: Option<Weak<ServicePool>>,
    #[cfg(feature = "scheduling")]
    pub(crate) clock: Clock,
    pub(crate) state: Weak<Mutex<State>>,
    pub(crate) scope: String,
    pub(crate) key: ServiceKey,
    pub(crate) expected: Weak<Binding>,
    pub(crate) grant: Option<Weak<()>>,
    pub(crate) marker: std::marker::PhantomData<fn() -> S>,
}

/// Opaque classification authority for a single local entry activation.
#[cfg(feature = "scheduling")]
#[derive(Clone)]
pub struct FlowGrant {
    owner: crate::Context,
    group: std::num::NonZeroU64,
}

impl<S: Service> ServiceHandle<S> {
    /// The exact, host-authorized address bound to this handle.
    pub fn key(&self) -> ServiceKey {
        self.key
    }

    #[cfg(feature = "scheduling")]
    fn channel_scope(&self) -> ChannelScope<'_> {
        ChannelScope {
            name: &self.scope,
            grant: self.grant.clone(),
        }
    }

    /// Open one ordered stream of calls to this keyed provider. The host
    /// keeps the grant for as long as it may submit work for the stream.
    /// The first admitted reservation fixes the destination until close.
    #[cfg(feature = "scheduling")]
    pub fn open_route(&self) -> Result<crate::RouteGrant, CallError> {
        self.recheck()?;
        let pool = self
            .pool
            .as_ref()
            .ok_or(ScheduleError::Unsupported)?
            .upgrade()
            .ok_or(CallError::Retired)?;
        Ok(pool.open_route(self.channel_scope())?)
    }

    #[cfg(feature = "scheduling")]
    pub fn grant_flow(&self, group: std::num::NonZeroU64) -> Result<FlowGrant, CallError> {
        if self.grant.is_some() {
            return Err(ScheduleError::PermissionDenied.into());
        }
        let (_admission, binding) = self.admit()?;
        Ok(FlowGrant {
            owner: binding.instance.context.clone(),
            group,
        })
    }

    /// A diagnostic snapshot of this provider, including all aliases.
    #[cfg(feature = "scheduling")]
    pub fn load(&self) -> Result<Option<crate::Load>, CallError> {
        self.recheck()?;
        Ok(self
            .pool
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|pool| pool.load()))
    }

    /// The provider's load and cumulative completed queue waits. Both are
    /// sampled under the same queue lock, across aliases of this pool.
    #[cfg(feature = "queue-metrics")]
    pub fn load_with_queue_wait(
        &self,
    ) -> Result<Option<(crate::Load, crate::QueueWait)>, CallError> {
        self.recheck()?;
        Ok(self
            .pool
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|pool| pool.load_with_queue_wait()))
    }

    /// Check the exact binding and its continuous grant without making a
    /// service call or acquiring a slot. The observation reserves no rights.
    #[cfg(feature = "scheduling")]
    pub fn is_current(&self) -> bool {
        self.recheck().is_ok()
    }

    #[cfg(feature = "scheduling")]
    fn recheck(&self) -> Result<(), CallError> {
        let state = self.state.upgrade().ok_or(CallError::Retired)?;
        let state = state.lock().expect("kernel state");
        state.recheck(&self.scope, self.key, &self.expected, self.grant.as_ref())
    }
    /// Start a call if the bound instance can accept work in the scope.
    ///
    /// The callback's result cannot borrow the service.
    ///
    /// ```compile_fail
    /// use kernel::{Service, ServiceHandle, ServiceId};
    /// struct Text;
    /// impl Service for Text {
    ///     const ID: ServiceId = ServiceId { name: "text", major: 1 };
    ///     type Api = String;
    /// }
    /// fn leak(handle: &ServiceHandle<Text>) -> &str {
    ///     handle.call(|service, _| service.as_str()).unwrap()
    /// }
    /// ```
    pub fn call<R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        self.call_now(
            run,
            #[cfg(feature = "scheduling")]
            CallOptions::default(),
        )
    }

    #[cfg(feature = "scheduling")]
    pub fn call_with<R>(
        &self,
        options: CallOptions,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        self.call_now(run, options)
    }

    fn call_now<R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
        #[cfg(feature = "scheduling")] options: CallOptions,
    ) -> Result<R, CallError> {
        let (admission, binding) = self.admit()?;
        let generation = admission.generation();
        #[cfg(feature = "scheduling")]
        let (permit, request) = binding.try_enter(
            Request {
                scope: Some(&self.scope),
                options,
                ..Request::default()
            },
            || self.channel_scope(),
        )?;
        let (api, context) = binding.invocation::<S>(
            &generation.bindings,
            ServiceAccess::Committed(generation),
            self.key,
            None,
            #[cfg(feature = "scheduling")]
            request.enter(permit.as_ref()),
        )?;
        let result = run(api.as_ref(), context);
        #[cfg(feature = "joint-scheduling")]
        crate::scheduling::Permit::complete(permit);
        Ok(result)
    }

    /// Await a service call on the host's executor. The first poll attempts
    /// admission. The call holds its view until its callback future completes
    /// or has been dropped.
    ///
    /// ```compile_fail
    /// use kernel::{Service, ServiceHandle, ServiceId};
    /// struct Text;
    /// impl Service for Text {
    ///     const ID: ServiceId = ServiceId { name: "text", major: 1 };
    ///     type Api = String;
    /// }
    /// async fn leak(handle: &ServiceHandle<Text>) -> &str {
    ///     handle
    ///         .call_async(|service, _| Box::pin(async move { service.as_str() }))
    ///         .await
    ///         .unwrap()
    /// }
    /// ```
    pub async fn call_async<R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<R, CallError> {
        #[cfg(feature = "scheduling")]
        return self.call_async_with(CallOptions::default(), run).await;
        #[cfg(not(feature = "scheduling"))]
        self.run_admitted(run).await
    }

    #[cfg(feature = "scheduling")]
    pub async fn call_async_with<R>(
        &self,
        options: CallOptions,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<R, CallError> {
        let pool = self
            .pool
            .as_ref()
            .map(|pool| pool.upgrade().ok_or(CallError::Retired))
            .transpose()?;
        let options = options.bounded(pool.as_ref().and_then(|p| p.policy.timeout));
        let wait = crate::scheduling::WaitCharge::default();
        // Keep the provider future in one place. The deadline wrapper
        // needs only its pinned reference, even while thousands wait.
        let work = std::pin::pin!(async {
            let (permit, admitted) = if let Some(pool) = &pool {
                loop {
                    let permit = pool
                        .enter(self.channel_scope(), "", options, None, &wait, || {
                            self.recheck()
                        })
                        .await?;
                    match self.admit() {
                        Ok(admitted) => break (Some(permit), admitted),
                        Err(e @ (CallError::ScopeCallLimit(_) | CallError::KernelCallLimit(_))) => {
                            // A current quota owner may need this provider to
                            // complete. Hold neither credit while suspended.
                            drop(permit);
                            Box::pin(pool.wait_shared(
                                &self.state,
                                &self.scope,
                                options.bytes,
                                e,
                                || self.recheck(),
                            ))
                            .await?;
                        }
                        Err(e) => return Err(e),
                    }
                }
            } else {
                (None, self.admit()?)
            };
            let request = Request {
                scope: Some(&self.scope),
                options,
                slot: 0,
                inline: None,
                callers: None,
                #[cfg(all(feature = "ctx", feature = "contract-metadata"))]
                envelope: None,
                signal: None,
            };
            let result = self
                .run_admitted(
                    run,
                    request.enter(permit.as_ref()),
                    admitted,
                    permit.as_ref(),
                )
                .await;
            #[cfg(feature = "joint-scheduling")]
            if result.is_ok() {
                crate::scheduling::Permit::complete(permit);
            }
            result
        });
        self.clock
            .until_service(options.deadline, pool.as_deref().map(|p| (p, &wait)), work)
            .await
    }

    async fn run_admitted<R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
        #[cfg(feature = "scheduling")] request: Request<'_>,
        #[cfg(feature = "scheduling")] admitted: (Admission, Arc<Binding>),
        #[cfg(feature = "scheduling")] permit: Option<&crate::scheduling::Permit<'_>>,
    ) -> Result<R, CallError> {
        #[cfg(not(feature = "scheduling"))]
        let admitted = self.admit()?;
        let (admission, binding) = admitted;
        let generation = admission.generation();
        let (api, context) = binding.invocation::<S>(
            &generation.bindings,
            ServiceAccess::Committed(generation),
            self.key,
            None,
            #[cfg(feature = "scheduling")]
            request,
        )?;
        let task = run(api.as_ref(), context);
        #[cfg(feature = "scheduling")]
        return Ok(crate::scheduling::Permit::run(permit, Some(&self.key), task).await);
        #[cfg(not(feature = "scheduling"))]
        Ok(task.await)
    }

    fn admit(&self) -> Result<(Admission, Arc<Binding>), CallError> {
        let state = self.state.upgrade().ok_or(CallError::Retired)?;
        state.lock().expect("kernel state").admit(
            &self.scope,
            self.key,
            &self.expected,
            self.grant.as_ref(),
        )
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum CallError {
    #[cfg(feature = "scheduling")]
    Scheduling(ScheduleError),
    Retired,
    OutsideService,
    Withdrawn(&'static str),
    Unavailable(ServiceId),
    InterfaceMismatch(ServiceId),
    UndeclaredDependency {
        component: &'static str,
        service: ServiceId,
    },
    NamedService {
        name: &'static str,
        error: Box<CallError>,
    },
    ScopeCallLimit(usize),
    KernelCallLimit(usize),
    TaskOutsideCall,
    AsyncTaskExecutorUnavailable,
    TaskLimit(usize),
    KernelTaskLimit(usize),
    TaskStart(String),
}

impl CallError {
    fn with_name(self, name: Option<&'static str>) -> Self {
        match name {
            Some(name) => Self::NamedService {
                name,
                error: Box::new(self),
            },
            None => self,
        }
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "scheduling")]
            Self::Scheduling(error) => error.fmt(f),
            Self::Retired => f.write_str("the assembly is retired"),
            Self::OutsideService => f.write_str("no service is receiving this invocation"),
            Self::Withdrawn(component) => write!(f, "component {component} was withdrawn"),
            Self::Unavailable(service) => write!(f, "service {service} is unavailable"),
            Self::InterfaceMismatch(service) => write!(f, "different Rust contract for {service}"),
            Self::UndeclaredDependency { component, service } => {
                write!(f, "{component} did not declare dependency {service}")
            }
            Self::NamedService { name, error } => write!(f, "{error} (service name {name})"),
            Self::ScopeCallLimit(limit) => {
                write!(
                    f,
                    "the scope reached its concurrent service call limit of {limit}"
                )
            }
            Self::KernelCallLimit(limit) => {
                write!(
                    f,
                    "the kernel reached its concurrent service call limit of {limit}"
                )
            }
            Self::TaskOutsideCall => {
                f.write_str("background work requires a committed service call")
            }
            Self::AsyncTaskExecutorUnavailable => {
                f.write_str("the host did not configure an asynchronous task executor")
            }
            Self::TaskLimit(limit) => {
                write!(f, "the scope reached its background task limit of {limit}")
            }
            Self::KernelTaskLimit(limit) => {
                write!(f, "the kernel reached its background task limit of {limit}")
            }
            Self::TaskStart(reason) => write!(f, "failed to start background work: {reason}"),
        }
    }
}

impl Error for CallError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::NamedService { error, .. } => Some(error.as_ref()),
            _ => None,
        }
    }
}

#[cfg(feature = "scheduling")]
impl From<ScheduleError> for CallError {
    fn from(value: ScheduleError) -> Self {
        Self::Scheduling(value)
    }
}
