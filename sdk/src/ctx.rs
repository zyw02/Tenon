//! A plugin only sees the operations valid for its current phase. No Deref
//! to a kernel context: the closure-based transport stays out of the SDK.
use kernel::{
    CallContext, CallError, ClientService, ComponentError, Context, Service, StartContext,
    StartResult,
};

/// Manual release is permitted only in an admitted call of the owning instance.
/// Dropping this handle leaves automatic rollback and cleanup intact.
pub struct EffectDisposer(kernel::EffectDisposer);
impl EffectDisposer {
    #[cfg(feature = "wire")]
    #[doc(hidden)]
    pub fn from_kernel(disposer: kernel::EffectDisposer) -> Self {
        Self(disposer)
    }
    #[cfg(feature = "wire")]
    #[doc(hidden)]
    pub fn dispose_in(&self, edits: &kernel::InvocationEdits) -> crate::Result<bool> {
        edits.dispose(&self.0)
    }
    pub fn dispose(&self, ctx: &Ctx<'_, Call>) -> Result<bool, ComponentError> {
        self.0.dispose(&ctx.0)
    }
}

/// One service contract or a tuple of required contracts. An empty tuple
/// mounts unconditionally, like Cordis inject([]).
pub trait Dependencies {
    #[doc(hidden)]
    fn requirements() -> Vec<kernel::Import>;
}
impl Dependencies for () {
    fn requirements() -> Vec<kernel::Import> {
        Vec::new()
    }
}
impl<S: crate::Contract> Dependencies for S {
    fn requirements() -> Vec<kernel::Import> {
        vec![kernel::Import::of::<S>(S::MINOR)]
    }
}
macro_rules! dependencies {
    ($($s:ident),+) => {
        impl<$($s:crate::Contract),+> Dependencies for ($($s,)+) {
            fn requirements()->Vec<kernel::Import>{vec![$(kernel::Import::of::<$s>($s::MINOR)),+]}
        }
    }
}
dependencies!(A);
dependencies!(A, B);
dependencies!(A, B, C);
dependencies!(A, B, C, D);
dependencies!(A, B, C, D, E);
dependencies!(A, B, C, D, E, F);
dependencies!(A, B, C, D, E, F, G);
dependencies!(A, B, C, D, E, F, G, H);

pub enum Call {}
pub enum Setup {}
pub enum Cleanup {}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Call {}
    impl Sealed for super::Setup {}
    impl Sealed for super::Cleanup {}
}

#[doc(hidden)]
pub trait Phase: sealed::Sealed {
    type View<'a>;
}
impl Phase for Call {
    type View<'a> = CallContext<'a>;
}
impl Phase for Cleanup {
    type View<'a> = CallContext<'a>;
}
impl Phase for Setup {
    type View<'a> = StartContext<'a>;
}

/// Context supplied by the host for just one activation, invocation or cleanup.
pub struct Ctx<'a, P: Phase = Call>(pub(crate) P::View<'a>);

/// Macro support for both existing kernel consumers and SDK plugins.
#[doc(hidden)]
pub trait ClientSource {
    fn service_client<S: ClientService>(&self) -> S::Client<'_>;
}

/// Compatibility for Rust plugins written before `ctx.get(Service)`.
pub trait TypedGet {
    fn get<S: ClientService>(&self) -> Result<Option<S::Client<'_>>, CallError>;
}

macro_rules! service_access {
    ($phase:ty) => {
        impl TypedGet for Ctx<'_, $phase> {
            fn get<S: ClientService>(&self) -> Result<Option<S::Client<'_>>, CallError> {
                self.0.get::<S>()
            }
        }
        impl Ctx<'_, $phase> {
            /// The local registration for this body. Host-managed root
            /// plugins use plugin_instance() and the product's target.
            pub fn fiber(&self) -> Option<&crate::Fiber> {
                self.0.fiber()
            }
            /// Typed, immutable configuration for this activation.
            pub fn config<C: Send + Sync + 'static>(&self) -> Option<std::sync::Arc<C>> {
                self.0.config()
            }
            /// Identical source for typed local configuration in either build.
            pub fn config_snapshot<C: Send + Sync + 'static>(&self) -> Option<std::sync::Arc<C>> {
                self.config()
            }
            pub fn instance_id(&self) -> &Context {
                self.0.plugin()
            }
            /// Stable plugin identity. A copy grants no additional access.
            pub fn plugin_instance(&self) -> &Context {
                self.0.plugin()
            }
            /// Read metadata from this view without exposing its storage.
            pub fn meta<T: 'static>(&self) -> Option<&T> {
                self.0.meta::<T>()
            }
            /// The declared implementation name never falls back to another binding.
            pub fn get_named<S: ClientService>(
                &self,
                name: &'static str,
            ) -> Result<Option<S::Client<'_>>, CallError> {
                self.0.get_named::<S>(name)
            }
            /// Borrow the group's clients in the order set by the host.
            pub fn get_group<S: ClientService>(
                &self,
                name: &'static str,
            ) -> Result<Vec<S::Client<'_>>, CallError> {
                self.0.get_group::<S>(name)
            }
            #[doc(hidden)]
            pub fn group_size<S: ClientService>(
                &self,
                name: &'static str,
            ) -> Result<usize, CallError> {
                self.0.group_size::<S>(name)
            }
            #[doc(hidden)]
            pub fn group_member<S: ClientService>(
                &self,
                name: &'static str,
                index: usize,
            ) -> Result<S::Client<'_>, CallError> {
                self.0.group_member::<S>(name, index)
            }
        }
        impl ClientSource for Ctx<'_, $phase> {
            fn service_client<S: ClientService>(&self) -> S::Client<'_> {
                self.0.service_client::<S>()
            }
        }
    };
}
service_access!(Call);
service_access!(Setup);
service_access!(Cleanup);

impl ClientSource for CallContext<'_> {
    fn service_client<S: ClientService>(&self) -> S::Client<'_> {
        self.service_client::<S>()
    }
}
impl ClientSource for StartContext<'_> {
    fn service_client<S: ClientService>(&self) -> S::Client<'_> {
        self.service_client::<S>()
    }
}

/// A host-granted child position. The kernel checks the creating instance,
/// the calling context and the current target on every change.
#[derive(Clone)]
pub struct ChildSlot {
    id: std::borrow::Cow<'static, str>,
    control: kernel::PluginControl,
}
impl ChildSlot {
    pub async fn mount(&self, ctx: &Ctx<'_, Call>) -> crate::Result<crate::host::TargetReport> {
        Ok(ctx.0.set_child_async(&self.control, &self.id, true).await?)
    }
    pub async fn unmount(&self, ctx: &Ctx<'_, Call>) -> crate::Result<crate::host::TargetReport> {
        Ok(ctx
            .0
            .set_child_async(&self.control, &self.id, false)
            .await?)
    }
}

impl Ctx<'_, Setup> {
    #[doc(hidden)]
    #[cfg(feature = "wire")]
    pub fn startup_view(&self) -> Ctx<'_, Call> {
        Ctx(self.0.startup_view())
    }
    /// Host adapter for the kernel's original, read-only retirement bindings.
    #[doc(hidden)]
    #[cfg(feature = "wire")]
    pub fn defer_imports(
        &mut self,
        cleanup: impl for<'a> FnOnce(Ctx<'a, Call>) -> kernel::ServiceFuture<'a, StartResult>
        + Send
        + 'static,
    ) {
        self.0.defer_async(move |inner| cleanup(Ctx(inner)))
    }
    pub fn scope(&self) -> &str {
        self.plugin_instance().scope()
    }
    /// Mount a local plugin function with its own cleanup and listener set.
    /// It inherits this scope and cannot add global exports or permissions.
    pub fn plugin(
        &mut self,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_imports(Vec::new(), move |raw| apply(&mut Ctx(raw.reborrow())))
    }
    /// Mount with raw configuration, optional validation and commit handling.
    pub fn plugin_configured<C: Send + Sync + 'static>(
        &mut self,
        config: crate::PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_configured(Vec::new(), config, move |raw, value| {
                apply(&mut Ctx(raw.reborrow()), value)
            })
    }
    /// The supplied setup view and effects live through the async body.
    pub fn plugin_async(
        &mut self,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> crate::ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_configured_async(Vec::new(), crate::PluginConfig::new(()), move |raw, _| {
                apply(Ctx(raw))
            })
    }
    pub fn plugin_configured_async<C: Send + Sync + 'static>(
        &mut self,
        config: crate::PluginConfig<C>,
        apply: impl for<'a> Fn(
            Ctx<'a, Setup>,
            std::sync::Arc<C>,
        ) -> crate::ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_configured_async(Vec::new(), config, move |raw, value| apply(Ctx(raw), value))
    }
    pub fn inject_configured<S: Dependencies, C: Send + Sync + 'static>(
        &mut self,
        config: crate::PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_configured(S::requirements(), config, move |raw, value| {
                apply(&mut Ctx(raw.reborrow()), value)
            })
    }
    pub fn inject_async<S: Dependencies>(
        &mut self,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> crate::ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0.inject_configured_async(
            S::requirements(),
            crate::PluginConfig::new(()),
            move |raw, _| apply(Ctx(raw)),
        )
    }
    pub fn inject_configured_async<S: Dependencies, C: Send + Sync + 'static>(
        &mut self,
        config: crate::PluginConfig<C>,
        apply: impl for<'a> Fn(
            Ctx<'a, Setup>,
            std::sync::Arc<C>,
        ) -> crate::ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_configured_async(S::requirements(), config, move |raw, value| {
                apply(Ctx(raw), value)
            })
    }
    /// A separate manifest-backed component must occupy a host-granted slot.
    pub fn child(&self, id: impl Into<std::borrow::Cow<'static, str>>) -> ChildSlot {
        ChildSlot {
            id: id.into(),
            control: self.0.control(),
        }
    }

    /// Activate a local body each time its dependency becomes available.
    pub fn inject<S: Dependencies>(
        &mut self,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0.inject_imports(S::requirements(), move |raw| {
            apply(&mut Ctx(raw.reborrow()))
        })
    }
    /// Resident adapters supply already approved, possibly named imports.
    #[doc(hidden)]
    pub fn configured_imports<C: Send + Sync + 'static>(
        &mut self,
        requirements: Vec<kernel::Import>,
        config: crate::PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_configured(requirements, config, move |raw, value| {
                apply(&mut Ctx(raw.reborrow()), value)
            })
    }
    #[doc(hidden)]
    pub fn configured_imports_async<C: Send + Sync + 'static>(
        &mut self,
        requirements: Vec<kernel::Import>,
        config: crate::PluginConfig<C>,
        apply: impl for<'a> Fn(
            Ctx<'a, Setup>,
            std::sync::Arc<C>,
        ) -> crate::ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_configured_async(requirements, config, move |raw, value| {
                apply(Ctx(raw), value)
            })
    }
    #[doc(hidden)]
    pub fn inject_imports(
        &mut self,
        requirements: Vec<kernel::Import>,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<crate::Fiber, CallError> {
        self.0
            .inject_imports(requirements, move |raw| apply(&mut Ctx(raw.reborrow())))
    }
    #[doc(hidden)]
    pub fn isolate_keys(
        &mut self,
        keys: &[(kernel::ServiceKey, crate::ScopeLabel)],
    ) -> Ctx<'_, Setup> {
        Ctx(self.0.isolate_keys(keys))
    }
    /// Derive a context for one service. A fresh label never falls back to the parent.
    pub fn isolate<S: Service>(&mut self, label: Option<crate::ScopeLabel>) -> Ctx<'_, Setup> {
        Ctx(self.0.isolate::<S>(label))
    }
    /// Register the implementation in the private activation view.
    pub fn provide<S: Service>(&mut self, value: impl Into<Box<S::Api>>) -> StartResult {
        self.0.provide::<S>(value.into())
    }
    /// Internal adapter for an approved slot.
    #[doc(hidden)]
    pub fn register_slot<S: Service>(
        &mut self,
        name: Option<&'static str>,
        value: Option<Box<S::Api>>,
        check: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    ) -> crate::Result<crate::Provision<S>> {
        self.0.register_provision(name, value, check)
    }
    /// Declare a slot without publishing a value until registration.set(value).
    pub fn reserve_service<S: Service>(&mut self) -> crate::Result<crate::Provision<S>> {
        self.0.register_provision(None, None, None)
    }
    pub fn provide_with_handle<S: Service>(
        &mut self,
        value: impl Into<Box<S::Api>>,
    ) -> crate::Result<crate::Provision<S>> {
        self.0.register_provision(None, Some(value.into()), None)
    }
    pub fn provide_checked<S: Service>(
        &mut self,
        value: impl Into<Box<S::Api>>,
        check: impl Fn() -> bool + Send + Sync + 'static,
    ) -> crate::Result<crate::Provision<S>> {
        self.0
            .register_provision(None, Some(value.into()), Some(Box::new(check)))
    }
    pub fn provide_named_with_handle<S: Service>(
        &mut self,
        name: &'static str,
        value: impl Into<Box<S::Api>>,
    ) -> crate::Result<crate::Provision<S>> {
        self.0
            .register_provision(Some(name), Some(value.into()), None)
    }
    /// Construct independent service objects. The host chooses the count.
    pub fn provide_factory<S: Service>(
        &mut self,
        name: Option<&'static str>,
        factory: impl Fn(usize) -> crate::Result<Box<S::Api>> + Send + Sync + 'static,
    ) -> StartResult {
        self.0.provide_factory::<S>(name, factory)
    }
    pub fn task_scope(&self) -> Result<crate::TaskScope<'static>, CallError> {
        self.0.task_scope()
    }
    pub fn provide_named<S: Service>(
        &mut self,
        name: &'static str,
        value: impl Into<Box<S::Api>>,
    ) -> StartResult {
        self.0.provide_named::<S>(name, value.into())
    }
    pub fn effect<U>(
        &mut self,
        install: impl FnOnce() -> Result<U, ComponentError>,
    ) -> Result<EffectDisposer, ComponentError>
    where
        U: FnOnce() -> StartResult + Send + 'static,
    {
        self.0.effect(install).map(EffectDisposer)
    }
    pub fn defer_async(
        &mut self,
        cleanup: impl for<'a> FnOnce(Ctx<'a, Cleanup>) -> kernel::ServiceFuture<'a, StartResult>
        + Send
        + 'static,
    ) {
        self.0.defer_async(move |inner| cleanup(Ctx(inner)))
    }
    pub fn defer(
        &mut self,
        cleanup: impl FnOnce(&Ctx<'_, Cleanup>) -> StartResult + Send + 'static,
    ) {
        self.0.defer(move |inner| cleanup(&Ctx(inner)))
    }
}

impl<'a> Ctx<'a, Call> {
    #[cfg(feature = "wire")]
    #[doc(hidden)]
    pub fn return_window(&self, discovered: &[&'static str]) -> usize {
        self.0
            .return_window::<crate::discovery::IncrementalServiceService>(discovered)
    }
    #[cfg(feature = "wire")]
    #[doc(hidden)]
    pub fn with_transport_start(&self, sent_at: std::time::Instant) -> Self {
        Ctx(self.0.with_transport_start(sent_at))
    }
    #[cfg(feature = "wire")]
    #[doc(hidden)]
    pub fn invocation_edits(
        &self,
    ) -> Option<(kernel::InvocationLease<'_>, kernel::InvocationEdits)> {
        self.0.invocation_edits()
    }
    #[doc(hidden)]
    pub fn isolate_keys(&self, keys: &[(kernel::ServiceKey, crate::ScopeLabel)]) -> Ctx<'_, Call> {
        Ctx(self.0.isolate_keys(keys))
    }
    #[doc(hidden)]
    pub async fn configured_imports<C: Send + Sync + 'static>(
        &self,
        requirements: Vec<kernel::Import>,
        config: crate::PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> crate::Result<crate::Fiber> {
        self.0
            .mount_configured(requirements, config, move |raw, value| {
                apply(&mut Ctx(raw.reborrow()), value)
            })
            .await
    }
    #[doc(hidden)]
    pub async fn configured_imports_async<C: Send + Sync + 'static>(
        &self,
        requirements: Vec<kernel::Import>,
        config: crate::PluginConfig<C>,
        apply: impl for<'setup> Fn(
            Ctx<'setup, Setup>,
            std::sync::Arc<C>,
        ) -> crate::ServiceFuture<'setup, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> crate::Result<crate::Fiber> {
        self.0
            .mount_configured_async(requirements, config, move |raw, value| {
                apply(Ctx(raw), value)
            })
            .await
    }
    #[doc(hidden)]
    pub async fn inject_imports(
        &self,
        requirements: Vec<kernel::Import>,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> crate::Result<crate::Fiber> {
        self.0
            .mount_configured(requirements, crate::PluginConfig::new(()), move |raw, _| {
                apply(&mut Ctx(raw.reborrow()))
            })
            .await
    }
    /// Resolve through a service-specific child namespace of this invocation.
    pub fn isolate<S: Service>(&self, label: Option<crate::ScopeLabel>) -> Ctx<'_, Call> {
        Ctx(self.0.isolate::<S>(label))
    }
    #[doc(hidden)]
    pub fn from_invocation(ctx: CallContext<'a>) -> Self {
        Self(ctx)
    }
    pub fn caller(&self) -> Option<&Context> {
        self.0.caller()
    }
    pub fn component(&self) -> &'static str {
        self.0.component()
    }
    pub fn scope(&self) -> Option<&str> {
        self.0.scope()
    }
    pub fn revision(&self) -> Option<u64> {
        self.0.revision()
    }
    pub fn with_timeout(&self, timeout: std::time::Duration) -> Self {
        Ctx(self.0.with_timeout(timeout))
    }
    #[doc(hidden)]
    #[cfg(feature = "wire")]
    pub fn hold_execution(&self) -> Option<std::sync::Arc<dyn Send + Sync>> {
        self.0.hold_execution()
    }
    /// In-process adapters must not restart a relative timer on handoff.
    #[doc(hidden)]
    pub fn with_deadline(&self, at: std::time::Instant) -> Self {
        Ctx(self.0.with_deadline(at))
    }
    pub fn with_payload_bytes(&self, bytes: usize) -> Self {
        Ctx(self.0.with_payload_bytes(bytes))
    }
    #[doc(hidden)]
    pub fn with_payload_floor(&self, bytes: usize) -> Self {
        Ctx(self.0.with_payload_floor(bytes))
    }
    #[doc(hidden)]
    pub fn with_call_attachment<T: Send + Sync + 'static>(&self, value: T) -> Self {
        Ctx(self.0.with_call_attachment(value))
    }
    #[doc(hidden)]
    pub fn call_attachment<T: 'static>(&self) -> Option<&T> {
        self.0.call_attachment::<T>()
    }
    pub fn replica(&self) -> usize {
        self.0.replica()
    }
    pub fn task_scope(&self) -> Result<crate::TaskScope<'_>, CallError> {
        self.0.task_scope()
    }
    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.0.deadline()
    }
    pub fn cancelled(&self) -> bool {
        #[cfg(feature = "wire")]
        if self
            .0
            .envelope::<crate::channel::Invocation>()
            .is_some_and(|c| c.cancelled())
        {
            return true;
        }
        self.0.cancelled()
    }
}

impl Ctx<'_, Setup> {
    /// Shared plugin configuration surface. Products passing a typed String
    /// use the same source as a dylib receiving text from profile.json.
    pub fn config_text(&self) -> String {
        self.config::<String>()
            .as_deref()
            .cloned()
            .unwrap_or_default()
    }

    /// Decode a host-supplied JSON value. A String stays a JSON string, even
    /// when it looks like a number. Use config_snapshot for native Rust types.
    #[cfg(feature = "wire")]
    pub fn config_as<T: serde::de::DeserializeOwned>(&self) -> crate::Result<T> {
        let value = if let Some(json) = self.config::<crate::Value>() {
            std::sync::Arc::unwrap_or_clone(json)
        } else if let Some(text) = self.config::<String>() {
            crate::Value::String(std::sync::Arc::unwrap_or_clone(text))
        } else {
            crate::Value::Object(Default::default())
        };
        serde_json::from_value(value)
            .map_err(|error| format!("invalid plugin configuration: {error}").into())
    }

    pub fn extend<T: Send + Sync + 'static>(&mut self, meta: T) -> Ctx<'_, Setup> {
        Ctx(self.0.extend(meta))
    }
    pub fn intercept<P: crate::ServicePolicy>(&mut self, value: P::Value) -> Ctx<'_, Setup> {
        Ctx(self.0.intercept::<P>(value))
    }
    pub fn set<S: Service>(&mut self, value: impl Into<Box<S::Api>>) -> StartResult {
        self.0.set::<S>(value.into())
    }
    pub fn set_named<S: Service>(
        &mut self,
        name: &'static str,
        value: impl Into<Box<S::Api>>,
    ) -> StartResult {
        self.0.set_named::<S>(name, value.into())
    }
}
impl Ctx<'_, Call> {
    pub fn extend<T: Send + Sync + 'static>(&self, meta: T) -> Ctx<'_, Call> {
        Ctx(self.0.extend(meta))
    }
    pub fn intercept<P: crate::ServicePolicy>(&self, value: P::Value) -> Ctx<'_, Call> {
        Ctx(self.0.intercept::<P>(value))
    }
    pub fn resolve_intercept<P: crate::ServicePolicy>(&self) -> Result<P::Value, CallError> {
        self.0.interception::<P>()
    }
    pub fn set<S: Service>(&self, value: impl Into<Box<S::Api>>) -> StartResult {
        self.0.set::<S>(value.into())
    }
    pub fn set_named<S: Service>(
        &self,
        name: &'static str,
        value: impl Into<Box<S::Api>>,
    ) -> StartResult {
        self.0.set_named::<S>(name, value.into())
    }
}

impl Ctx<'_, Setup> {
    pub fn get_effects(&self) -> Vec<crate::EffectInfo> {
        self.0.get_effects()
    }
    pub fn effect_group(&mut self, label: impl Into<String>) -> crate::EffectGroup {
        self.0.effect_group(label)
    }
    #[doc(hidden)]
    pub fn attach_effects(&mut self, group: kernel::PreparedEffects) {
        self.0.attach_effects(group);
    }
    /// Wait for installation, then immediately transfer cleanup ownership.
    pub async fn effect_async<F, U, R>(
        &mut self,
        label: impl Into<String>,
        install: impl FnOnce() -> F,
    ) -> crate::Result<crate::EffectGroup>
    where
        F: Future<Output = crate::Result<U>> + Send,
        U: FnOnce() -> R + Send + 'static,
        R: Future<Output = StartResult> + Send + 'static,
    {
        let undo = install().await?;
        let group = self.effect_group(label);
        group.defer_async("dispose", undo)?;
        Ok(group)
    }
}
impl Ctx<'_, Call> {
    /// Live effects belong to this registration, including local injections.
    pub fn effect<U>(
        &self,
        install: impl FnOnce() -> crate::Result<U>,
    ) -> crate::Result<EffectDisposer>
    where
        U: FnOnce() -> StartResult + Send + 'static,
    {
        self.0.effect_owned(install).map(EffectDisposer)
    }
    pub fn get_effects(&self) -> Vec<crate::EffectInfo> {
        self.0.get_effects()
    }
    pub fn effect_group(&self, label: impl Into<String>) -> crate::Result<crate::EffectGroup> {
        self.0.effect_group(label)
    }
    #[doc(hidden)]
    pub fn discard_empty_group(&self, group: &crate::EffectGroup) {
        self.0.discard_empty_group(group)
    }
    pub async fn effect_async<F, U, R>(
        &self,
        label: impl Into<String>,
        install: impl FnOnce() -> F,
    ) -> crate::Result<crate::EffectGroup>
    where
        F: Future<Output = crate::Result<U>> + Send,
        U: FnOnce() -> R + Send + 'static,
        R: Future<Output = StartResult> + Send + 'static,
    {
        self.0.effect_async_owned(label, install).await
    }
    #[cfg(feature = "wire")]
    pub fn request_id(&self) -> Option<&str> {
        self.0
            .envelope::<crate::channel::Invocation>()
            .map(|c| c.id())
    }
}
