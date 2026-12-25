//! Configuration and control are scoped to a single registration. Candidate
//! values are owned by the next assembly, never written to a live registration.
use super::*;
use std::task::{Poll, Waker};

pub(super) type Config = Arc<dyn Any + Send + Sync>;
type Resolve = dyn Fn(Config) -> Result<Config, ComponentError> + Send + Sync;
/// A local plugin may accept a compatible config without rebuilding its
/// effects. The decision function is pure and may run in a rejected proposal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Update {
    Accept,
    Restart,
}
type Decision = dyn Fn(&Config, &Config) -> Result<Update, ComponentError> + Send + Sync;
type TypedDecision<C> = dyn Fn(&C, &C) -> Result<Update, ComponentError> + Send + Sync;
type Commit = dyn Fn(&Config) -> StartResult + Send + Sync;
pub(super) type Load =
    dyn for<'a> Fn(StartContext<'a>, Config) -> ServiceFuture<'a, StartResult> + Send + Sync;

pub(super) struct ConfigSpec {
    initial: Config,
    resolve: Box<Resolve>,
    commit: Option<Box<Commit>>,
    update: Option<Box<Decision>>,
}

impl Default for ConfigSpec {
    fn default() -> Self {
        Self {
            initial: Arc::new(()),
            resolve: Box::new(Ok),
            commit: None,
            update: None,
        }
    }
}

type ConfigResolver<C> = dyn Fn(&C) -> Result<C, ComponentError> + Send + Sync;
type CommitListener<C> = dyn Fn(&C) -> StartResult + Send + Sync;
/// Typed equivalent of a plugin's raw configuration, schema and commit hook.
/// The resolver runs only when the required services are available.
pub struct PluginConfig<C> {
    raw: C,
    resolve: Option<Box<ConfigResolver<C>>>,
    commit: Option<Box<CommitListener<C>>>,
    update: Option<Box<TypedDecision<C>>>,
}
impl<C: Send + Sync + 'static> PluginConfig<C> {
    pub fn new(raw: C) -> Self {
        Self {
            raw,
            resolve: None,
            commit: None,
            update: None,
        }
    }
    pub fn resolve(
        mut self,
        resolver: impl Fn(&C) -> Result<C, ComponentError> + Send + Sync + 'static,
    ) -> Self {
        self.resolve = Some(Box::new(resolver));
        self
    }
    pub fn on_update(
        mut self,
        decide: impl Fn(&C, &C) -> Result<Update, ComponentError> + Send + Sync + 'static,
    ) -> Self {
        self.update = Some(Box::new(decide));
        self
    }
    /// Called after a successful publication. Use update_with(value, true)
    /// to suppress this notification. Restart never writes configuration.
    pub fn on_commit(
        mut self,
        handler: impl Fn(&C) -> StartResult + Send + Sync + 'static,
    ) -> Self {
        self.commit = Some(Box::new(handler));
        self
    }
    pub(super) fn erase(self) -> ConfigSpec {
        ConfigSpec {
            initial: Arc::new(self.raw),
            resolve: Box::new(move |raw| match &self.resolve {
                Some(resolve) => Ok(Arc::new(resolve(
                    raw.downcast_ref::<C>().ok_or("wrong plugin config type")?,
                )?)),
                None => Ok(raw),
            }),
            update: self.update.map(|decide| {
                Box::new(move |old: &Config, new: &Config| {
                    decide(
                        old.downcast_ref().ok_or("wrong old config type")?,
                        new.downcast_ref().ok_or("wrong next config type")?,
                    )
                }) as Box<Decision>
            }),
            commit: self.commit.map(|save| {
                Box::new(move |raw: &Config| {
                    save(raw.downcast_ref::<C>().ok_or("wrong plugin config type")?)
                }) as Box<Commit>
            }),
        }
    }
}

#[derive(Default)]
struct Monitor {
    changing: Option<FiberState>,
    loading: usize,
    unloading: usize,
    failure: Option<String>,
    waiters: BTreeMap<usize, Waker>,
}

#[derive(Clone, Default)]
pub(super) struct Signal(Arc<Mutex<Monitor>>);

/// One handle controls one local registration. It does not retain a plugin
/// instance, a service object, or the kernel.
#[derive(Clone)]
pub struct Fiber(pub(super) Weak<Registration>, Signal);

/// Cordis 4.2 state codes. A failed candidate never hides a working instance.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum FiberState {
    Pending = 0,
    Loading = 1,
    Active = 2,
    Failed = 3,
    Disposed = 4,
    Unloading = 5,
}

pub(crate) struct Busy(Signal, Option<FiberState>);
impl Drop for Busy {
    fn drop(&mut self) {
        let waiters = {
            let mut m = self.0.0.lock().expect("fiber monitor");
            match self.1 {
                Some(FiberState::Loading) => m.loading -= 1,
                Some(FiberState::Unloading) => m.unloading -= 1,
                _ => m.changing = None,
            }
            if m.busy().is_some() {
                return;
            }
            std::mem::take(&mut m.waiters)
        };
        for waker in waiters.into_values() {
            let _ = run_component(|| {
                waker.wake();
                Ok(())
            });
        }
    }
}
impl Monitor {
    fn busy(&self) -> Option<FiberState> {
        self.changing.or({
            if self.loading > 0 {
                Some(FiberState::Loading)
            } else if self.unloading > 0 {
                Some(FiberState::Unloading)
            } else {
                None
            }
        })
    }
}
impl Signal {
    pub(super) fn stage(&self, phase: FiberState) -> Busy {
        let mut monitor = self.0.lock().expect("fiber monitor");
        if phase == FiberState::Loading {
            monitor.loading += 1;
        } else {
            monitor.unloading += 1;
        }
        Busy(self.clone(), Some(phase))
    }
    pub(super) fn failure(&self, error: Option<String>) {
        self.0.lock().expect("fiber monitor").failure = error;
    }
    fn begin(&self, state: FiberState) -> Result<Busy, ComponentError> {
        let mut m = self.0.lock().expect("fiber monitor");
        if m.busy().is_some() {
            return Err("fiber transition already in progress".into());
        }
        m.changing = Some(state);
        Ok(Busy(self.clone(), None))
    }
}

#[derive(Clone)]
pub(crate) struct Frame {
    handle: Weak<Registration>,
    raw: Config,
    effective: Option<Config>,
    withdrawn: bool,
}
#[derive(Clone)]
pub(crate) struct Change {
    pub(crate) handle: Fiber,
    raw: Option<Config>,
    withdraw: bool,
    install: Option<(u64, Arc<Registration>)>,
}
impl Change {
    pub(crate) fn install_revision(&self) -> Option<u64> {
        self.install.as_ref().map(|item| item.0)
    }
}
type Children = BTreeMap<(usize, usize), Vec<Arc<Registration>>>;

#[derive(Default)]
pub(super) struct Journal {
    published: BTreeMap<usize, Frame>,
    previous: BTreeMap<usize, Frame>,
    pub(super) loading: Vec<Busy>,
    attached: Children,
    waiting: Children,
    pub(super) change: Option<Change>,
}

impl Journal {
    pub(super) fn publish(&mut self) -> Vec<Busy> {
        for f in self.published.values() {
            if let Some(reg) = f.handle.upgrade() {
                reg.published.store(true, Ordering::Release);
            }
        }
        std::mem::take(&mut self.loading)
    }
    pub(super) fn inherit(&mut self, previous: &Self) {
        self.previous.clone_from(&previous.published);
        self.waiting.clone_from(&previous.attached);
    }
    pub(super) fn edit(&mut self, edit: Change) {
        if let Some((_, registration)) = &edit.install {
            let key = (
                registration.owner.as_ptr().addr(),
                registration.labels.parent_key(),
            );
            self.waiting
                .entry(key)
                .or_default()
                .push(registration.clone());
        }
        self.change = Some(edit);
    }
    pub(super) fn has_dynamic(&self, owner: &Arc<TaskOwner>) -> bool {
        self.waiting.contains_key(&(Arc::as_ptr(owner).addr(), 0))
    }
    pub(super) fn append(
        &mut self,
        owner: &Arc<TaskOwner>,
        parent: usize,
        to: &mut Vec<Arc<Registration>>,
    ) {
        let key = (Arc::as_ptr(owner).addr(), parent);
        if let Some(extra) = self.waiting.remove(&key) {
            to.extend(extra.iter().cloned());
            self.attached.insert(key, extra);
        }
    }
    pub(super) fn registered(&self, owner: &crate::Context, labels: &Labels) -> Vec<Fiber> {
        let parent = labels.parent_key();
        let mut members: Vec<_> = self
            .published
            .values()
            .filter(|frame| frame.live())
            .filter_map(|frame| frame.handle.upgrade())
            .filter(|r| {
                r.labels.parent_key() == parent
                    && r.owner
                        .upgrade()
                        .is_some_and(|o| o.context.same_instance(owner))
                    && !r.disposed.load(Ordering::Acquire)
            })
            .map(|r| (r.uid, Fiber::for_reg(&r)))
            .collect();
        members.sort_unstable_by_key(|(id, _)| *id);
        members.into_iter().map(|(_, f)| f).collect()
    }
    pub(super) fn get(&self, handle: &Fiber) -> Option<Frame> {
        self.published
            .get(&handle.0.as_ptr().addr())
            .filter(|f| f.handle.ptr_eq(&handle.0))
            .cloned()
    }
    pub(super) fn prepare(&mut self, reg: &Arc<Registration>) -> (&mut Frame, bool, bool) {
        let key = Arc::as_ptr(reg).addr();
        let mut frame = self
            .previous
            .remove(&key)
            .filter(|f| std::ptr::eq(f.handle.as_ptr(), Arc::as_ptr(reg)))
            .unwrap_or_else(|| Frame {
                handle: Arc::downgrade(reg),
                raw: reg.config.initial.clone(),
                effective: None,
                withdrawn: false,
            });
        let changed = self
            .change
            .as_ref()
            .is_some_and(|edit| edit.handle.0.ptr_eq(&frame.handle));
        let updating = changed && self.change.as_ref().is_some_and(|edit| edit.raw.is_some());
        if changed {
            let edit = self.change.take().expect("matched registration");
            if let Some(raw) = edit.raw {
                frame.raw = raw;
            }
            frame.withdrawn = edit.withdraw;
        }
        if frame.withdrawn {
            frame.deactivate();
        }
        (
            self.published.entry(key).or_insert(frame),
            changed,
            updating,
        )
    }
    pub(super) fn seal(&mut self) -> Result<(), &'static str> {
        self.previous.clear();
        // Never reattach children to a later activation of the same parent.
        self.waiting.clear();
        self.attached.retain(|_, items| {
            items.retain(|r| {
                self.published
                    .get(&Arc::as_ptr(r).addr())
                    .is_some_and(Frame::live)
            });
            !items.is_empty()
        });
        if self.change.is_some() {
            return Err("fiber no longer belongs to the active assembly");
        }
        Ok(())
    }
}
impl Frame {
    pub(crate) fn live(&self) -> bool {
        !self.withdrawn
    }
    pub(super) fn deactivate(&mut self) {
        self.effective = None;
    }
    pub(crate) fn effective<C: Send + Sync + 'static>(self) -> Option<Arc<C>> {
        self.effective?.downcast().ok()
    }
    pub(super) fn activate(
        &mut self,
        reg: &Registration,
        can_reuse: bool,
        changed: bool,
        updating: bool,
    ) -> Result<(Config, bool), String> {
        let prior = self.effective.take();
        let mut accepted = false;
        let effective = match prior {
            Some(config) if can_reuse && !changed => config,
            previous => {
                let next = run_component(|| (reg.config.resolve)(self.raw.clone()))?;
                if can_reuse
                    && updating
                    && let Some(old) = previous
                    && let Some(decide) = &reg.config.update
                {
                    accepted = run_component(|| decide(&old, &next))? == Update::Accept;
                }
                next
            }
        };
        self.effective = Some(effective.clone());
        Ok((
            effective,
            crate::rules::keep_activation(can_reuse, changed, updating, accepted),
        ))
    }
}
impl Fiber {
    pub(super) fn for_reg(reg: &Arc<Registration>) -> Self {
        Self(Arc::downgrade(reg), reg.signal.clone())
    }
    pub(super) fn frame(&self) -> Option<Frame> {
        let owner = self.0.upgrade()?.owner.upgrade()?;
        let state = owner.state.upgrade()?;
        state
            .lock()
            .expect("kernel state")
            .fiber_frame(&owner, self)
    }
    /// Process-local opaque registration number. It is never an authority.
    pub fn uid(&self) -> Option<u64> {
        let reg = self.0.upgrade()?;
        if self.is_disposed() {
            return None;
        }
        Some(reg.uid)
    }
    pub fn state(&self) -> FiberState {
        let (busy, failed) = {
            let m = self.1.0.lock().expect("fiber monitor");
            (m.busy(), m.failure.is_some())
        };
        if let Some(state) = busy {
            return state;
        }
        if let Some(frame) = self.frame() {
            if !frame.live() || self.disabled() {
                return FiberState::Disposed;
            }
            if frame.effective.is_some() {
                return FiberState::Active;
            }
            if failed {
                return FiberState::Failed;
            }
            return FiberState::Pending;
        }
        if failed {
            return FiberState::Failed;
        }
        if self.disabled() || self.is_disposed() {
            return FiberState::Disposed;
        }
        FiberState::Pending
    }
    fn disabled(&self) -> bool {
        self.0.upgrade().is_none_or(|reg| {
            reg.disposed.load(Ordering::Acquire)
                || reg.owner.upgrade().is_none_or(|o| o.is_cancelled())
        })
    }
    pub fn last_error(&self) -> Option<String> {
        self.1.0.lock().expect("fiber monitor").failure.clone()
    }
    /// Inspect this registration in the owner's current assembly. After a
    /// successful withdrawal the list is empty, even if an admitted call
    /// still holds the old assembly and can invoke its listeners.
    pub fn get_effects(&self) -> Vec<crate::EffectInfo> {
        let Some(reg) = self.0.upgrade() else {
            return Vec::new();
        };
        let Some(owner) = reg.owner.upgrade() else {
            return Vec::new();
        };
        let Some(state) = owner.state.upgrade() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(view) = state.lock().expect("kernel state").current_owner(&owner) {
            view.edit_owner_stack(owner.manifest.id, Some(self), |stack| {
                out = crate::EffectInfo::list(stack)
            });
        }
        out
    }
    pub fn raw_config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.config()
    }
    pub fn config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.frame()?.raw.downcast().ok()
    }
    pub fn effective_config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.frame()?.effective()
    }
    pub fn resolve_config<C: Send + Sync + 'static>(
        &self,
        raw: C,
    ) -> Result<Arc<C>, ComponentError> {
        let reg = self.0.upgrade().ok_or("fiber is disposed")?;
        if !reg.config.initial.is::<C>() {
            return Err("wrong plugin config type".into());
        }
        run_component(|| (reg.config.resolve)(Arc::new(raw)))?
            .downcast()
            .map_err(|_| "wrong plugin config type".into())
    }
    /// Like Fiber.await(). A registration with missing dependencies settles
    /// in Pending. A rejected first activation returns its original diagnostic.
    pub async fn settled(&self) -> Result<FiberState, ComponentError> {
        struct Wait<'a>(&'a Signal, Box<u8>);
        impl Wait<'_> {
            fn key(&self) -> usize {
                std::ptr::from_ref(&*self.1).addr()
            }
        }
        impl Drop for Wait<'_> {
            fn drop(&mut self) {
                let w = self
                    .0
                    .0
                    .lock()
                    .expect("fiber monitor")
                    .waiters
                    .remove(&self.key());
                drop(w);
            }
        }
        let wait = Wait(&self.1, Box::new(0));
        std::future::poll_fn(|cx| {
            let w = cx.waker().clone();
            let mut m = self.1.0.lock().expect("fiber monitor");
            if m.busy().is_none() {
                return Poll::Ready(());
            }
            let old = m.waiters.insert(wait.key(), w);
            drop(m);
            drop(old);
            Poll::Pending
        })
        .await;
        let state = self.state();
        if state == FiberState::Failed {
            return Err(self
                .last_error()
                .unwrap_or_else(|| "fiber failed".into())
                .into());
        }
        Ok(state)
    }
    pub async fn restart(&self) -> StartResult {
        self.change(None, false, true, true).await
    }
    pub async fn update<C: Send + Sync + 'static>(&self, config: C) -> StartResult {
        self.update_with(config, false).await
    }
    pub async fn update_with<C: Send + Sync + 'static>(
        &self,
        config: C,
        no_save: bool,
    ) -> StartResult {
        self.change(Some(Arc::new(config)), false, no_save, true)
            .await
    }
    /// Synchronous counterpart for synchronous cleanup. The withdrawal is
    /// transactional. Existing calls retain their registrations until drained.
    /// For async effects or a pending sweep use dispose_async instead.
    pub fn dispose(&self) -> Result<bool, ComponentError> {
        let mut operation = std::pin::pin!(self.withdraw(false));
        match operation
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending if self.is_disposed() => Ok(true),
            Poll::Pending => Err("pending cleanup requires dispose_async()".into()),
        }
    }
    /// Revoke admission and reclaim idle registrations. A call already in
    /// progress is allowed to finish against its pinned generation.
    pub async fn dispose_async(&self) -> Result<bool, ComponentError> {
        self.withdraw(true).await
    }
    async fn withdraw(&self, allow_async: bool) -> Result<bool, ComponentError> {
        if self.disabled() || self.is_disposed() {
            return Ok(false);
        }
        // A parent may cancel a new registration in the same setup callback,
        // before the first assembly has any frame to retire.
        if self.frame().is_none() {
            let Some(reg) = self.0.upgrade() else {
                return Ok(false);
            };
            let Some(owner) = reg.owner.upgrade() else {
                return Ok(false);
            };
            let Some(state) = owner.state.upgrade() else {
                return Ok(false);
            };
            let guard = state.lock().expect("kernel state");
            if guard.current_owner(&owner).is_none() && !owner.is_cancelled() {
                return Ok(!reg.disposed.swap(true, Ordering::AcqRel));
            }
        }
        self.change(None, true, true, allow_async).await?;
        Ok(true)
    }
    async fn change(
        &self,
        raw: Option<Config>,
        withdraw: bool,
        no_save: bool,
        allow_async: bool,
    ) -> StartResult {
        let reg = self.0.upgrade().ok_or("fiber is disposed")?;
        if reg.disposed.load(Ordering::Acquire) {
            return Err("fiber is disposed".into());
        }
        let owner = reg.owner.upgrade().ok_or("plugin is no longer active")?;
        if raw
            .as_ref()
            .is_some_and(|c| c.as_ref().type_id() != reg.config.initial.as_ref().type_id())
        {
            return Err("wrong plugin config type".into());
        }
        let _busy = self.1.begin(if withdraw {
            FiberState::Unloading
        } else {
            FiberState::Loading
        })?;
        let edit = Change {
            handle: self.clone(),
            raw: raw.clone(),
            withdraw,
            install: None,
        };
        edit.submit(&owner, allow_async).await?;
        reg.signal.failure(None);
        if !no_save && let (Some(raw), Some(save)) = (raw, &reg.config.commit) {
            run_component(|| save(&raw))
                .map_err(|e| format!("configuration published, commit hook failed: {e}"))?;
        }
        Ok(())
    }
}
impl StartContext<'_> {
    pub fn config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        self.labels.config()
    }
    #[doc(hidden)]
    pub fn with_plugin_config<C: Send + Sync + 'static>(
        &mut self,
        value: Arc<C>,
    ) -> StartContext<'_> {
        let mut view = self.reborrow();
        view.labels = view.labels.configured(value);
        view
    }
    /// Local registration of the active plugin body, if any.
    pub fn fiber(&self) -> Option<&Fiber> {
        self.labels.branch()
    }
}
impl CallContext<'_> {
    pub fn config<C: Send + Sync + 'static>(&self) -> Option<Arc<C>> {
        if let (ServiceAccess::Committed(view), Some(fiber)) = (self.access, self.fiber()) {
            return view.fiber_frame(fiber)?.effective();
        }
        self.local.labels.config()
    }
    pub fn fiber(&self) -> Option<&Fiber> {
        self.local.labels.branch()
    }
}

impl StartContext<'_> {
    #[doc(hidden)]
    pub fn local_registry(&self) -> Vec<Fiber> {
        self.component
            .local
            .fibers
            .iter()
            .filter(|r| !r.disposed.load(Ordering::Acquire))
            .map(Fiber::for_reg)
            .collect()
    }
}
impl CallContext<'_> {
    #[doc(hidden)]
    pub fn local_registry(&self) -> Vec<Fiber> {
        match self.access {
            ServiceAccess::Committed(view) => view.local_registry(self.origin, &self.local.labels),
            _ => Vec::new(),
        }
    }
    #[doc(hidden)]
    pub async fn mount_configured<C: Send + Sync + 'static>(
        &self,
        deps: Vec<crate::Import>,
        config: PluginConfig<C>,
        apply: impl Fn(&mut StartContext<'_>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber, ComponentError> {
        self.mount(
            deps,
            config.erase(),
            Body::Sync(Box::new(move |c, v| {
                apply(c, v.downcast_ref().expect("resolved config type"))
            })),
        )
        .await
    }
    #[doc(hidden)]
    pub async fn mount_configured_async<C: Send + Sync + 'static>(
        &self,
        deps: Vec<crate::Import>,
        config: PluginConfig<C>,
        apply: impl for<'a> Fn(StartContext<'a>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber, ComponentError> {
        self.mount(
            deps,
            config.erase(),
            Body::Async(Box::new(move |c, v| {
                apply(c, v.downcast().expect("resolved config type"))
            })),
        )
        .await
    }
    async fn mount(
        &self,
        deps: Vec<crate::Import>,
        config: ConfigSpec,
        apply: Body,
    ) -> Result<Fiber, ComponentError> {
        let ServiceAccess::Committed(view) = self.access else {
            return Err(CallError::Retired.into());
        };
        let owner = view
            .registration_owner(self.component())
            .ok_or(CallError::Retired)?;
        if !owner.context.same_instance(self.origin) {
            return Err(CallError::Retired.into());
        }
        let reg = Registration::create(owner, &self.local.labels, deps, config, apply)?;
        let handle = Fiber::for_reg(&reg);
        let edit = Change {
            handle: handle.clone(),
            raw: None,
            withdraw: false,
            install: Some((view.revision(), reg)),
        };
        edit.submit(owner, true).await?;
        Ok(handle)
    }
}
