//! Lifecycle operations for a trusted image. Setup records a one-use batch.
//! The resident host resolves contracts and owns registrations and cleanup.
use crate::{
    Call, Ctx, Result, ServiceFuture, Setup, StartResult,
    config::{Apply, Body, PluginConfig, Value},
    events::Registration,
    services::{Contract, Description, Dispatch, Shape, View, checked_dispatch},
};
use std::{
    any::Any,
    marker::PhantomData,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ScopeLabel(u64);
impl ScopeLabel {
    // Keep allocation in the shared ABI library, not in a plugin's .bss.
    #[inline(never)]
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

pub type Scopes = Vec<(Shape, ScopeLabel)>;
fn derive<S: Contract>(base: &Scopes, label: Option<ScopeLabel>) -> Scopes {
    let mut scopes = base.clone();
    scopes.retain(|(shape, _)| shape.key != S::KEY);
    scopes.push((Shape::of::<S>(), label.unwrap_or_default()));
    scopes
}

pub trait Dependencies {
    #[doc(hidden)]
    fn requirements() -> Vec<Shape>;
}
impl Dependencies for () {
    fn requirements() -> Vec<Shape> {
        Vec::new()
    }
}
impl<S: Contract> Dependencies for S {
    fn requirements() -> Vec<Shape> {
        vec![Shape::of::<S>()]
    }
}
macro_rules! dependencies {
    ($($s:ident),+) => {
        impl<$($s:Contract),+> Dependencies for ($($s,)+) {
            fn requirements()->Vec<Shape>{vec![$(Shape::of::<$s>()),+]}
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

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum FiberState {
    Pending,
    Loading,
    Active,
    Failed,
    Disposed,
    Unloading,
}

pub trait Subscription: Send + Sync {
    fn effects(&self) -> Vec<crate::EffectInfo>;
    fn uid(&self) -> Option<u64>;
    fn config(&self, effective: bool) -> Option<Value>;
    fn resolve_config(&self, input: Value) -> Result<Value>;
    fn update(&self, input: Value, silent: bool) -> ServiceFuture<'_, StartResult>;
    fn state(&self) -> FiberState;
    fn last_error(&self) -> Option<String>;
    fn dispose(&self) -> Result<bool>;
    fn dispose_async(&self) -> ServiceFuture<'_, Result<bool>>;
    fn restart(&self) -> ServiceFuture<'_, StartResult>;
    fn settled(&self) -> ServiceFuture<'_, Result<FiberState>>;
}

#[derive(Default)]
enum Link {
    #[default]
    Pending,
    Live(Arc<dyn Subscription>),
    Disposed,
}

/// A local registration only. Dropping a user handle never unloads the plugin.
#[derive(Clone, Default)]
pub struct Fiber(Arc<Mutex<Link>>);
impl Fiber {
    #[doc(hidden)]
    pub fn bind(&self, handle: impl Subscription + 'static) -> StartResult {
        let mut state = self.0.lock().expect("registration");
        match *state {
            Link::Pending => *state = Link::Live(Arc::new(handle)),
            Link::Disposed => {
                drop(state);
                handle.dispose()?;
            }
            Link::Live(_) => return Err("registration already attached".into()),
        }
        Ok(())
    }
    fn handle(&self) -> Option<Arc<dyn Subscription>> {
        match &*self.0.lock().expect("registration") {
            Link::Live(handle) => Some(handle.clone()),
            _ => None,
        }
    }
    fn claim(&self) -> std::result::Result<Arc<dyn Subscription>, bool> {
        let mut state = self.0.lock().expect("registration");
        match &*state {
            Link::Pending => {
                *state = Link::Disposed;
                Err(true)
            }
            Link::Disposed => Err(false),
            Link::Live(handle) => Ok(handle.clone()),
        }
    }
    pub fn get_effects(&self) -> Vec<crate::EffectInfo> {
        self.handle().map(|h| h.effects()).unwrap_or_default()
    }
    pub fn uid(&self) -> Option<u64> {
        self.handle()?.uid()
    }
    pub fn state(&self) -> FiberState {
        match &*self.0.lock().expect("registration") {
            Link::Pending => FiberState::Pending,
            Link::Disposed => FiberState::Disposed,
            Link::Live(handle) => handle.state(),
        }
    }
    pub fn last_error(&self) -> Option<String> {
        self.handle()?.last_error()
    }
    pub fn is_disposed(&self) -> bool {
        self.state() == FiberState::Disposed
    }
    pub fn dispose(&self) -> Result<bool> {
        match self.claim() {
            Ok(handle) => handle.dispose(),
            Err(value) => Ok(value),
        }
    }
    pub async fn dispose_async(&self) -> Result<bool> {
        match self.claim() {
            Ok(handle) => handle.dispose_async().await,
            Err(value) => Ok(value),
        }
    }
    pub fn raw_config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.config()
    }
    pub fn config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.handle()?.config(false)?.downcast().ok()
    }
    pub fn effective_config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.handle()?.config(true)?.downcast().ok()
    }
    pub fn resolve_config<C: Send + Sync + 'static>(&self, value: C) -> Result<Arc<C>> {
        self.handle()
            .ok_or("registration not attached")?
            .resolve_config(Arc::new(value))?
            .downcast()
            .map_err(|_| "wrong plugin config type".into())
    }
    pub async fn update<C: Send + Sync + 'static>(&self, value: C) -> StartResult {
        self.update_with(value, false).await
    }
    pub async fn update_with<C: Send + Sync + 'static>(
        &self,
        value: C,
        silent: bool,
    ) -> StartResult {
        self.handle()
            .ok_or("registration not attached")?
            .update(Arc::new(value), silent)
            .await
    }
    pub async fn restart(&self) -> StartResult {
        self.handle()
            .ok_or("registration not attached")?
            .restart()
            .await
    }
    pub async fn settled(&self) -> Result<FiberState> {
        match self.handle() {
            Some(handle) => handle.settled().await,
            None => Ok(self.state()),
        }
    }
}

pub type Token = Box<dyn Any + Send + Sync>;
#[derive(Clone, Default)]
pub struct EffectDisposer(Arc<OnceLock<Token>>);
impl EffectDisposer {
    #[doc(hidden)]
    pub fn bind(&self, token: Token) -> StartResult {
        self.0
            .set(token)
            .map_err(|_| "effect already attached".to_owned())
    }
    pub fn dispose(&self, ctx: &Ctx<'_, Call>) -> Result<bool> {
        let Some(token) = self.0.get() else {
            return Ok(false);
        };
        ctx.control()?.dispose(token.as_ref())
    }
}

// Never report a clean image stop after a failed undo, including a failed
// candidate whose apply returned before the host could attach its batch.
pub type CleanupStatus = Arc<crate::effects::Cleanup>;
type Inverse = Box<dyn FnOnce() -> StartResult + Send>;
pub struct Undo {
    inverse: Mutex<Option<Inverse>>,
    status: CleanupStatus,
}
impl Undo {
    fn new(f: impl FnOnce() -> StartResult + Send + 'static, status: CleanupStatus) -> Self {
        Self {
            inverse: Mutex::new(Some(Box::new(f))),
            status,
        }
    }
    pub fn run(mut self) -> StartResult {
        self.finish()
    }
    fn finish(&mut self) -> StartResult {
        let Some(undo) = self.inverse.get_mut().expect("exclusive cleanup").take() else {
            return Ok(());
        };
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(undo)) {
            Ok(result) => result,
            Err(_) => Err("plugin effect cleanup panicked".into()),
        };
        if let Err(reason) = &result {
            let _ = self.status.set(reason.clone());
        }
        result
    }
}
impl Drop for Undo {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

pub struct Child {
    layers: crate::view::Layers,
    pub required: Vec<Shape>,
    pub apply: Apply,
    pub fiber: Fiber,
    status: CleanupStatus,
}
impl Child {
    pub fn is_async(&self) -> bool {
        matches!(self.apply.body, Body::Async(_))
    }
    fn setup(&self, spec: &Description, config: &str, scopes: &Scopes) -> Setup {
        let mut state = Setup::new(spec.clone(), config.into(), true, self.status.clone());
        state.fiber = Some(self.fiber.clone());
        state.inherited = scopes.clone();
        state
    }
    pub fn start(
        &self,
        spec: &Description,
        config: &str,
        scopes: Scopes,
        value: &Value,
        startup: Option<Box<crate::services::ReturnPath>>,
    ) -> Result<Batch> {
        let mut state = self.setup(spec, config, &scopes);
        state.effective = Some(value.clone());
        state.startup = startup;
        let Body::Sync(apply) = &self.apply.body else {
            return Err("asynchronous child requires async startup".into());
        };
        apply(
            &mut Ctx(
                View::Setup(&mut state, scopes),
                PhantomData,
                self.layers.clone(),
            ),
            value,
        )?;
        state.bind_slots();
        state.bind_tasks();
        Ok(state.batch)
    }
    pub async fn start_async(
        &self,
        spec: &Description,
        config: &str,
        scopes: Scopes,
        value: Value,
        startup: Option<Box<crate::services::ReturnPath>>,
    ) -> Result<Batch> {
        let mut state = self.setup(spec, config, &scopes);
        state.effective = Some(value.clone());
        state.startup = startup;
        let Body::Async(apply) = &self.apply.body else {
            return Err("expected an asynchronous child".into());
        };
        apply(
            Ctx(
                View::Setup(&mut state, scopes),
                PhantomData,
                self.layers.clone(),
            ),
            value,
        )
        .await?;
        state.bind_slots();
        state.bind_tasks();
        Ok(state.batch)
    }
}

pub enum Action {
    Deferred(crate::cleanup::Deferred),
    Slot(Arc<crate::child::Binding>),
    Tasks(Arc<crate::task::Binding>),
    Alarm(crate::alarm::Plan),
    Group(Token, crate::EffectGroup),
    Child(Child),
    Listen(Registration),
    Effect(Undo, EffectDisposer),
    Private(Shape, Box<dyn Dispatch>),
}

#[derive(Default)]
pub struct Batch(pub std::collections::VecDeque<(Scopes, Action)>);
impl Drop for Batch {
    fn drop(&mut self) {
        // Failed setup unwinds in the same order as committed effects.
        let mut ordered = false;
        while let Some((_, action)) = self.0.pop_back() {
            match action {
                Action::Group(..) | Action::Deferred(..) => ordered = true,
                Action::Effect(undo, _) if ordered => {
                    let owner = undo.status.clone();
                    owner.enqueue(Box::pin(async move { undo.run() }));
                }
                _ => {}
            }
        }
    }
}
impl Batch {
    pub fn lifecycle(&self) -> bool {
        !self.0.is_empty()
    }
}

pub trait Control: Send + Sync {
    fn profile_config(&self) -> &str;
    fn tasks(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<Box<dyn crate::task::Group + '_>>;
    fn reserve_group(&self, label: String) -> Result<(crate::EffectGroup, Token)>;
    fn discard_group(&self, token: &(dyn Any + Send + Sync));
    fn effects(&self) -> Vec<crate::EffectInfo>;
    fn registry(&self) -> Vec<Fiber>;
    fn fiber(&self) -> Option<Fiber>;
    fn cleanup_status(&self) -> Result<CleanupStatus>;
    fn replace(
        &self,
        scopes: &Scopes,
        shape: Shape,
        implementation: Box<dyn Dispatch>,
    ) -> StartResult;
    fn effect(&self, undo: Undo) -> Result<Token>;
    fn dispose(&self, token: &(dyn Any + Send + Sync)) -> Result<bool>;
    fn present(&self, scopes: &Scopes, name: &str) -> Result<bool>;
}

impl Ctx<'_, Setup> {
    pub fn isolate<S: Contract>(&mut self, label: Option<ScopeLabel>) -> Ctx<'_, Setup> {
        let View::Setup(state, scopes) = &mut self.0 else {
            unreachable!()
        };
        Ctx(
            View::Setup(state, derive::<S>(scopes, label)),
            PhantomData,
            self.2.clone(),
        )
    }
    pub fn fiber(&self) -> Option<&Fiber> {
        let View::Setup(state, _) = &self.0 else {
            unreachable!()
        };
        state.fiber.as_ref()
    }
    pub fn plugin(
        &mut self,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(
            Vec::new(),
            PluginConfig::new(()).apply(move |ctx, _| apply(ctx)),
        )
    }
    pub fn plugin_async(
        &mut self,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(
            Vec::new(),
            PluginConfig::new(()).apply_async(move |ctx, _| apply(ctx)),
        )
    }
    pub fn plugin_configured<C: Send + Sync + 'static>(
        &mut self,
        config: PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(Vec::new(), config.apply(apply))
    }
    pub fn plugin_configured_async<C: Send + Sync + 'static>(
        &mut self,
        config: PluginConfig<C>,
        apply: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber> {
        self.mount(Vec::new(), config.apply_async(apply))
    }
    pub fn inject<S: Dependencies>(
        &mut self,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(
            S::requirements(),
            PluginConfig::new(()).apply(move |ctx, _| apply(ctx)),
        )
    }
    pub fn inject_async<S: Dependencies>(
        &mut self,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(
            S::requirements(),
            PluginConfig::new(()).apply_async(move |ctx, _| apply(ctx)),
        )
    }
    pub fn inject_configured<S: Dependencies, C: Send + Sync + 'static>(
        &mut self,
        config: PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(S::requirements(), config.apply(apply))
    }
    pub fn inject_configured_async<S: Dependencies, C: Send + Sync + 'static>(
        &mut self,
        config: PluginConfig<C>,
        apply: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber> {
        self.mount(S::requirements(), config.apply_async(apply))
    }
    fn mount(&mut self, required: Vec<Shape>, apply: Apply) -> Result<Fiber> {
        let View::Setup(state, scopes) = &mut self.0 else {
            unreachable!()
        };
        for shape in &required {
            if !state.description.imports(shape) {
                return Err(format!(
                    "undeclared or incompatible dependency {}",
                    shape.key
                ));
            }
        }
        let fiber = Fiber::default();
        let child = Child {
            layers: self.2.clone(),
            required,
            apply,
            fiber: fiber.clone(),
            status: state.status.clone(),
        };
        state
            .batch
            .0
            .push_back((scopes.clone(), Action::Child(child)));
        Ok(fiber)
    }
    pub fn effect<U>(&mut self, install: impl FnOnce() -> Result<U>) -> Result<EffectDisposer>
    where
        U: FnOnce() -> StartResult + Send + 'static,
    {
        let View::Setup(state, _) = &mut self.0 else {
            unreachable!()
        };
        let undo = Undo::new(install()?, state.status.clone());
        let disposer = EffectDisposer::default();
        state
            .batch
            .0
            .push_back((vec![], Action::Effect(undo, disposer.clone())));
        Ok(disposer)
    }
    pub fn set<S: Contract>(&mut self, value: impl Into<S::Implementation>) -> StartResult {
        self.put::<S>(Shape::of::<S>(), value.into(), true)
    }
    pub fn set_named<S: Contract>(
        &mut self,
        name: &'static str,
        value: impl Into<S::Implementation>,
    ) -> StartResult {
        self.put::<S>(Shape::binding::<S>(name)?, value.into(), true)
    }
    pub(crate) fn put<S: Contract>(
        &mut self,
        shape: Shape,
        value: S::Implementation,
        replace: bool,
    ) -> StartResult {
        let View::Setup(state, scopes) = &mut self.0 else {
            unreachable!()
        };
        let key = shape.key.as_str();
        if let Some((spec, label)) = scopes.iter().find(|(s, _)| s.key == key) {
            if *spec != shape || !state.description.imports(&shape) {
                return Err(format!("undeclared private service {}", key));
            }
            let previous = state.batch.0.iter_mut().find_map(|(path, action)| {
                if let Action::Private(saved, dispatch) = action
                    && *saved == shape
                    && path.iter().any(|(s, l)| s == spec && l == label)
                {
                    return Some(dispatch);
                }
                None
            });
            match (previous, replace) {
                (Some(dispatch), true) => *dispatch = self.2.bind(checked_dispatch::<S>(value)?),
                (None, false) => state.batch.0.push_back((
                    scopes.clone(),
                    Action::Private(shape, self.2.bind(checked_dispatch::<S>(value)?)),
                )),
                _ => {
                    return Err(format!(
                        "private service {} missing or already provided",
                        key
                    ));
                }
            }
        } else {
            if state.child
                || !state.description.provide.contains(&shape)
                || state.offers.contains_key(key)
                || state.entries.contains_key(key) != replace
            {
                return Err(format!("undeclared, missing or duplicate service {}", key));
            }
            state
                .entries
                .insert(key.into(), self.2.bind(checked_dispatch::<S>(value)?));
            if !scopes.is_empty() {
                state.export_scopes.insert(key.to_owned(), scopes.clone());
            } else {
                state.export_scopes.remove(key);
            }
        }
        Ok(())
    }
}

impl Ctx<'_, Call> {
    pub(crate) fn control(&self) -> Result<&dyn Control> {
        match &self.0 {
            View::Owner(path, ..) => path
                .control
                .as_deref()
                .ok_or_else(|| "inactive invocation".into()),
            _ => Ok(self.portal()?),
        }
    }
    pub fn isolate<S: Contract>(&self, label: Option<ScopeLabel>) -> Ctx<'_, Call> {
        match &self.0 {
            View::Owner(p, r, scopes) => Ctx(
                View::Owner(p, r.clone(), derive::<S>(scopes, label)),
                PhantomData,
                self.2.clone(),
            ),
            _ => {
                let result = self
                    .portal()
                    .and_then(|port| port.isolated(Shape::of::<S>(), label.unwrap_or_default()));
                Ctx(
                    match result {
                        Ok(port) => View::Derived(port),
                        Err(e) => View::Invalid(self.instance_id(), e),
                    },
                    PhantomData,
                    self.2.clone(),
                )
            }
        }
    }
    pub async fn plugin(
        &self,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(
            Vec::new(),
            PluginConfig::new(()).apply(move |ctx, _| apply(ctx)),
        )
        .await
    }
    pub async fn plugin_async(
        &self,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(
            Vec::new(),
            PluginConfig::new(()).apply_async(move |ctx, _| apply(ctx)),
        )
        .await
    }
    pub async fn plugin_configured<C: Send + Sync + 'static>(
        &self,
        config: PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(Vec::new(), config.apply(apply)).await
    }
    pub async fn plugin_configured_async<C: Send + Sync + 'static>(
        &self,
        config: PluginConfig<C>,
        apply: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber> {
        self.mount(Vec::new(), config.apply_async(apply)).await
    }
    pub async fn inject<S: Dependencies>(
        &self,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(
            S::requirements(),
            PluginConfig::new(()).apply(move |ctx, _| apply(ctx)),
        )
        .await
    }
    pub async fn inject_async<S: Dependencies>(
        &self,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(
            S::requirements(),
            PluginConfig::new(()).apply_async(move |ctx, _| apply(ctx)),
        )
        .await
    }
    pub async fn inject_configured<S: Dependencies, C: Send + Sync + 'static>(
        &self,
        config: PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.mount(S::requirements(), config.apply(apply)).await
    }
    pub async fn inject_configured_async<S: Dependencies, C: Send + Sync + 'static>(
        &self,
        config: PluginConfig<C>,
        apply: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber> {
        self.mount(S::requirements(), config.apply_async(apply))
            .await
    }
    async fn mount(&self, required: Vec<Shape>, apply: Apply) -> Result<Fiber> {
        let fiber = Fiber::default();
        let child = Child {
            layers: self.2.clone(),
            required,
            apply,
            fiber: fiber.clone(),
            status: self.control()?.cleanup_status()?,
        };
        match &self.0 {
            View::Owner(path, _, scopes) => path.mount(scopes.clone(), child).await?,
            _ => self.portal()?.mount(child).await?,
        }
        Ok(fiber)
    }
    pub fn set<S: Contract>(&self, value: impl Into<S::Implementation>) -> StartResult {
        self.replace_service(Shape::of::<S>(), checked_dispatch::<S>(value.into())?)
    }
    pub fn set_named<S: Contract>(
        &self,
        name: &'static str,
        value: impl Into<S::Implementation>,
    ) -> StartResult {
        self.replace_service(
            Shape::binding::<S>(name)?,
            checked_dispatch::<S>(value.into())?,
        )
    }
    fn replace_service(&self, shape: Shape, value: Box<dyn Dispatch>) -> StartResult {
        let empty = vec![];
        let scopes = match &self.0 {
            View::Owner(_, _, scopes) => scopes,
            _ => &empty,
        };
        self.control()?.replace(scopes, shape, self.2.bind(value))
    }
    pub fn effect<U>(&self, install: impl FnOnce() -> Result<U>) -> Result<EffectDisposer>
    where
        U: FnOnce() -> StartResult + Send + 'static,
    {
        let control = self.control()?;
        let status = control.cleanup_status()?;
        let token = control.effect(Undo::new(install()?, status))?;
        let disposer = EffectDisposer::default();
        disposer.bind(token)?;
        Ok(disposer)
    }
}

pub struct Registry(Vec<Fiber>);
impl Registry {
    pub fn size(&self) -> usize {
        self.values().count()
    }
    pub fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.values().filter_map(Fiber::uid)
    }
    pub fn entries(&self) -> impl Iterator<Item = (u64, &Fiber)> {
        self.values().filter_map(|f| Some((f.uid()?, f)))
    }
    pub fn values(&self) -> impl Iterator<Item = &Fiber> {
        self.0.iter().filter(|item| !item.is_disposed())
    }
    pub fn get(&self, uid: u64) -> Option<&Fiber> {
        self.values().find(|f| f.uid() == Some(uid))
    }
    pub fn has(&self, uid: u64) -> bool {
        self.get(uid).is_some()
    }
    /// Only children in this owner's snapshot are eligible. A UID is
    /// never used to find an unrelated registration in another scope.
    pub async fn delete(&self, uid: u64) -> Result<bool> {
        match self.get(uid) {
            Some(f) => f.dispose_async().await,
            None => Ok(false),
        }
    }
}

impl Ctx<'_, Setup> {
    pub fn registry(&self) -> Registry {
        let View::Setup(state, _) = &self.0 else {
            unreachable!()
        };
        Registry(
            state
                .batch
                .0
                .iter()
                .filter_map(|(_, action)| match action {
                    Action::Child(child) => Some(child.fiber.clone()),
                    _ => None,
                })
                .collect(),
        )
    }
}
impl Ctx<'_, Call> {
    pub fn registry(&self) -> Registry {
        Registry(self.control().map(|c| c.registry()).unwrap_or_default())
    }
    pub fn fiber(&self) -> Option<Fiber> {
        self.control().ok()?.fiber()
    }
}
