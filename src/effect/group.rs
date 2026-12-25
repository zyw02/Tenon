//! One atomic ownership record per labelled group. Dropping a manual disposal
//! future returns the exact unfinished operation to its automatic owner.
use super::*;
use crate::ServiceFuture;
use std::{
    collections::BTreeMap,
    task::{Poll, Waker},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectInfo {
    pub label: String,
    pub children: Vec<EffectInfo>,
}
impl EffectInfo {
    fn leaf(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            children: Vec::new(),
        }
    }
    // Cordis uses JSON.stringify for string event names. Escape only
    // while rendering diagnostics, including in builds without a codec.
    fn listener(name: &str) -> Self {
        use std::fmt::Write;
        let mut label = String::with_capacity(name.len() + 10);
        label.push_str("ctx.on(\"");
        for ch in name.chars() {
            match ch {
                '"' => label.push_str("\\\""),
                '\\' => label.push_str("\\\\"),
                '\n' => label.push_str("\\n"),
                '\t' => label.push_str("\\t"),
                '\r' => label.push_str("\\r"),
                '\x08' => label.push_str("\\b"),
                '\x0c' => label.push_str("\\f"),
                '\0'..='\x1f' => write!(label, "\\u{:04x}", ch as u32).unwrap(),
                _ => label.push(ch),
            }
        }
        label.push_str("\")");
        Self::leaf(label)
    }
    pub(crate) fn list(entries: &[Cleanup]) -> Vec<Self> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                Cleanup::Listener(slot) => {
                    slot.available().then(|| Self::listener(slot.topic.name))
                }
                Cleanup::Group(entry) => entry.info(),
                #[cfg(feature = "scheduling")]
                Cleanup::Task(task) => task.live_label().map(Self::leaf),
                Cleanup::Sync(_) => Some(Self::leaf("defer")),
                Cleanup::Async(_) => Some(Self::leaf("defer_async")),
                Cleanup::Effect(entry) => entry
                    .state
                    .lock()
                    .expect("effect state")
                    .undo
                    .is_some()
                    .then(|| Self::leaf("effect")),
            })
            .collect()
    }
}
type Undo = Box<dyn FnOnce() -> ServiceFuture<'static, StartResult> + Send>;
type Disposal = ServiceFuture<'static, std::result::Result<(), String>>;
struct Step {
    label: String,
    undo: Undo,
}
#[derive(Default)]
struct GroupState {
    steps: Vec<Step>,
    paused: Option<Disposal>,
    busy: bool,
    result: Option<std::result::Result<(), String>>,
    waiters: BTreeMap<usize, Waker>,
}
pub(crate) struct Group {
    label: String,
    state: Mutex<GroupState>,
}
/// A non-owning disposition capability. Only holders of the actual registration
/// can add or withdraw cleanup actions. Disposal is idempotent and awaitable.
#[derive(Clone)]
pub struct EffectGroup(Weak<Group>);

/// An adapter may have to initialize an image before it can borrow the
/// activation's cleanup stack. It must either attach or roll back this owner.
#[doc(hidden)]
#[must_use]
pub struct PreparedEffects(Arc<Group>);
impl PreparedEffects {
    pub fn new(label: String) -> (Self, EffectGroup) {
        let group = Arc::new(Group {
            label,
            state: Mutex::default(),
        });
        let handle = EffectGroup(Arc::downgrade(&group));
        (Self(group), handle)
    }
    pub async fn rollback(self) -> std::result::Result<(), String> {
        self.0.dispose().await.map(|_| ())
    }
}

// Reserve the exact owner stack before yielding to the installer. If the
// future fails, panics or is cancelled, remove only its own reservation.
struct Installing<'a, 'call> {
    ctx: &'a CallContext<'call>,
    group: Option<EffectGroup>,
}
impl Drop for Installing<'_, '_> {
    fn drop(&mut self) {
        let (Some(group), ServiceAccess::Committed(view)) = (&self.group, &self.ctx.access) else {
            return;
        };
        let mut removed = None;
        view.edit_owner_stack(self.ctx.component(), self.ctx.fiber(), |stack| {
            if let Some(index) = stack.iter().rposition(|entry| {
                matches!(entry, Cleanup::Group(g) if std::ptr::eq(Arc::as_ptr(g), group.0.as_ptr()))
            }) {
                removed = Some(stack.remove(index));
            }
        });
        drop(removed);
    }
}

struct Waiting<'a> {
    group: &'a Group,
    tag: Box<u8>,
}
impl Waiting<'_> {
    fn key(&self) -> usize {
        std::ptr::from_ref(&*self.tag).addr()
    }
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let old = self
            .group
            .state
            .lock()
            .expect("effect group")
            .waiters
            .remove(&self.key());
        drop(old);
    }
}
struct Lease<'a> {
    group: &'a Group,
    job: Option<Disposal>,
}
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let waiting = {
            let mut state = self.group.state.lock().expect("effect group");
            state.paused = self.job.take();
            state.busy = false;
            std::mem::take(&mut state.waiters)
        };
        for waker in waiting.into_values() {
            let _ = run_component(|| {
                waker.wake();
                Ok(())
            });
        }
    }
}
async fn unwind(mut steps: Vec<Step>) -> std::result::Result<(), String> {
    let mut errors = Vec::new();
    while let Some(step) = steps.pop() {
        let mut future = match run_component(|| Ok((step.undo)())) {
            Ok(f) => f,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        let result =
            std::future::poll_fn(|cx| match run_component(|| Ok(future.as_mut().poll(cx))) {
                Ok(p) => p.map(|out| run_component(|| out)),
                Err(e) => Poll::Ready(Err(e)),
            })
            .await;
        if let Err(e) = result {
            errors.push(e)
        }
        if let Err(e) = run_component(|| {
            drop(future);
            Ok(())
        }) {
            errors.push(e)
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(", "))
    }
}
impl Group {
    fn pair(label: String) -> (Cleanup, EffectGroup) {
        let (owner, handle) = PreparedEffects::new(label);
        (Cleanup::Group(owner.0), handle)
    }
    fn info(&self) -> Option<EffectInfo> {
        let state = self.state.lock().expect("effect group");
        if state.result.is_some() {
            return None;
        }
        Some(EffectInfo {
            label: self.label.clone(),
            children: state
                .steps
                .iter()
                .map(|s| EffectInfo::leaf(&s.label))
                .collect(),
        })
    }
    pub(crate) async fn dispose(&self) -> std::result::Result<bool, String> {
        let waiting = Waiting {
            group: self,
            tag: Box::new(0),
        };
        let acquired = std::future::poll_fn(|cx| {
            let waker = cx.waker().clone();
            let mut state = self.state.lock().expect("effect group");
            if let Some(result) = &state.result {
                return Poll::Ready(result.clone().map(|_| None));
            }
            if state.busy {
                let prior = state.waiters.insert(waiting.key(), waker);
                drop(state);
                drop(prior);
                return Poll::Pending;
            }
            state.busy = true;
            let job = state
                .paused
                .take()
                .unwrap_or_else(|| Box::pin(unwind(std::mem::take(&mut state.steps))));
            Poll::Ready(Ok(Some(Lease {
                group: self,
                job: Some(job),
            })))
        })
        .await?;
        let Some(mut lease) = acquired else {
            return Ok(false);
        };
        let result = lease.job.as_mut().expect("effect cleanup").await;
        self.state.lock().expect("effect group").result = Some(result.clone());
        drop(lease.job.take());
        drop(lease);
        result.map(|_| true)
    }
}
impl EffectGroup {
    pub fn defer(
        &self,
        label: impl Into<String>,
        undo: impl FnOnce() -> StartResult + Send + 'static,
    ) -> StartResult {
        self.defer_async(label, move || async move { undo() })
    }
    pub fn defer_async<F>(
        &self,
        label: impl Into<String>,
        undo: impl FnOnce() -> F + Send + 'static,
    ) -> StartResult
    where
        F: Future<Output = StartResult> + Send + 'static,
    {
        let group = self.0.upgrade().ok_or("effect group released")?;
        let step = Step {
            label: label.into(),
            undo: Box::new(move || Box::pin(undo())),
        };
        let mut state = group.state.lock().expect("effect group");
        if state.result.is_some() || state.busy || state.paused.is_some() {
            return Err("effect group is closing".into());
        }
        state.steps.push(step);
        Ok(())
    }
    pub async fn dispose(&self) -> Result<bool, ComponentError> {
        let Some(group) = self.0.upgrade() else {
            return Ok(false);
        };
        Ok(group.dispose().await?)
    }
    pub fn info(&self) -> Option<EffectInfo> {
        self.0.upgrade()?.info()
    }
}
impl StartContext<'_> {
    #[doc(hidden)]
    pub fn attach_effects(&mut self, group: PreparedEffects) {
        self.component.cleanup.push(Cleanup::Group(group.0));
    }
    pub fn effect_group(&mut self, label: impl Into<String>) -> EffectGroup {
        let (entry, handle) = Group::pair(label.into());
        self.component.cleanup.push(entry);
        handle
    }
    pub fn get_effects(&self) -> Vec<EffectInfo> {
        EffectInfo::list(&self.component.cleanup)
    }
}

impl CallContext<'_> {
    /// Remove only an unused reservation of this admitted call's owner.
    #[doc(hidden)]
    pub fn discard_empty_group(&self, group: &EffectGroup) {
        if group.info().is_some_and(|info| info.children.is_empty()) {
            drop(Installing {
                ctx: self,
                group: Some(group.clone()),
            });
        }
    }
    fn attach_local(&self, entry: Cleanup) -> StartResult {
        let ServiceAccess::Committed(view) = self.access else {
            return Err("effect requires active call".into());
        };
        view.check_effect_registration(self.component())?;
        let mut entry = Some(entry);
        view.edit_owner_stack(self.component(), self.fiber(), |stack| {
            stack.push(entry.take().expect("new effect"));
        });
        if entry.is_some() {
            return Err("local owner is no longer active".into());
        }
        Ok(())
    }
    pub fn effect_group(&self, label: impl Into<String>) -> Result<EffectGroup, ComponentError> {
        let (entry, handle) = Group::pair(label.into());
        self.attach_local(entry)?;
        Ok(handle)
    }
    /// Only a successful installation leaves an async cleanup entry behind.
    pub async fn effect_async_owned<F, U, R>(
        &self,
        label: impl Into<String>,
        install: impl FnOnce() -> F,
    ) -> Result<EffectGroup, ComponentError>
    where
        F: Future<Output = Result<U, ComponentError>> + Send,
        U: FnOnce() -> R + Send + 'static,
        R: Future<Output = StartResult> + Send + 'static,
    {
        let group = self.effect_group(label)?;
        let mut pending = Installing {
            ctx: self,
            group: Some(group.clone()),
        };
        let undo = install().await?;
        group.defer_async("dispose", undo)?;
        pending.group = None;
        Ok(group)
    }
    pub fn get_effects(&self) -> Vec<EffectInfo> {
        let mut info = Vec::new();
        if let ServiceAccess::Committed(view) = self.access {
            view.edit_owner_stack(self.component(), self.fiber(), |stack| {
                info = EffectInfo::list(stack)
            })
        }
        info
    }
    pub fn effect_owned<U>(
        &self,
        install: impl FnOnce() -> Result<U, ComponentError>,
    ) -> Result<EffectDisposer, ComponentError>
    where
        U: FnOnce() -> StartResult + Send + 'static,
    {
        let ServiceAccess::Committed(view) = self.access else {
            return Err("effect requires an active call".into());
        };
        view.check_effect_registration(self.component())?;
        let (entry, token) = Effect::install(self.plugin(), install)?;
        let Cleanup::Effect(effect) = &entry else {
            unreachable!()
        };
        let undo = effect.clone();
        if let Err(error) = self.attach_local(entry) {
            undo.dispose()?;
            return Err(error);
        }
        Ok(token)
    }
}
