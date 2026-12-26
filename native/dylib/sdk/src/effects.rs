//! Handles refer to the resident kernel's group. No cleanup executor or
//! callback registry is owned by a guest. Staged groups belong to apply until
//! transferred to the host, including when its Future is cancelled.
use crate::{
    Call, Ctx, Result, ServiceFuture, Setup, StartResult,
    scope::{Action, Token},
    services::View,
};
use std::{
    future::Future,
    sync::{Arc, Mutex, OnceLock},
};

pub type Remove = Box<dyn FnOnce() -> ServiceFuture<'static, StartResult> + Send>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectInfo {
    pub label: String,
    pub children: Vec<EffectInfo>,
}
pub trait Group: Send + Sync {
    fn defer(&self, label: String, remove: Remove) -> StartResult;
    fn info(&self) -> Option<EffectInfo>;
    fn dispose(&self) -> ServiceFuture<'_, Result<bool>>;
}
#[derive(Clone)]
pub struct EffectGroup(pub Arc<dyn Group>);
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
        self.0
            .defer(label.into(), Box::new(move || Box::pin(undo())))
    }
    pub async fn dispose(&self) -> Result<bool> {
        self.0.dispose().await
    }
    pub fn info(&self) -> Option<EffectInfo> {
        self.0.info()
    }
}

pub type Prepare = fn(String, Arc<Cleanup>) -> (Token, EffectGroup);
pub struct Cleanup {
    pub(crate) discovered: Arc<[crate::services::Shape]>,
    pub(crate) config_format: crate::services::ConfigFormat,
    pub(crate) startup: Mutex<Option<Box<crate::services::ReturnPath>>>,
    pub(crate) identity: crate::InstanceId,
    pub(crate) replica: usize,
    failed: OnceLock<String>,
    prepare: Prepare,
    waiting: std::sync::atomic::AtomicBool,
    rollback: Mutex<std::collections::VecDeque<ServiceFuture<'static, StartResult>>>,
    notify: OnceLock<Box<dyn Fn() + Send + Sync>>,
}
impl Cleanup {
    pub fn new(
        prepare: Prepare,
        identity: crate::InstanceId,
        replica: usize,
        discovered: Arc<[crate::services::Shape]>,
        config_format: crate::services::ConfigFormat,
        startup: Option<Box<crate::services::ReturnPath>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            discovered,
            config_format,
            startup: Mutex::new(startup),
            failed: OnceLock::new(),
            identity,
            replica,
            prepare,
            waiting: Default::default(),
            rollback: Mutex::default(),
            notify: OnceLock::new(),
        })
    }
    pub fn set(&self, e: String) -> StartResult {
        self.failed.set(e)
    }
    pub fn get(&self) -> Option<&String> {
        self.failed.get()
    }
    pub fn on_rollback(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.notify.set(Box::new(f));
    }
    pub fn enqueue(&self, job: ServiceFuture<'static, StartResult>) {
        let signal = {
            let mut queue = self.rollback.lock().expect("pending cleanup");
            queue.push_back(job);
            self.waiting
                .store(true, std::sync::atomic::Ordering::Release);
            queue.len() == 1
        };
        if signal && let Some(notify) = self.notify.get() {
            notify();
        }
    }
    pub fn next_rollback(&self) -> Option<ServiceFuture<'static, StartResult>> {
        if !self.waiting.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let mut queue = self.rollback.lock().expect("pending cleanup");
        let next = queue.pop_front();
        self.waiting
            .store(!queue.is_empty(), std::sync::atomic::Ordering::Release);
        next
    }
}

impl Ctx<'_, Setup> {
    pub fn effect_group(&mut self, label: impl Into<String>) -> EffectGroup {
        let View::Setup(state, _) = &mut self.0 else {
            unreachable!()
        };
        let (plan, group) = (state.status.prepare)(label.into(), state.status.clone());
        state
            .batch
            .0
            .push_back((vec![], Action::Group(plan, group.clone())));
        group
    }
    pub fn get_effects(&self) -> Vec<EffectInfo> {
        let View::Setup(state, _) = &self.0 else {
            unreachable!()
        };
        state
            .batch
            .0
            .iter()
            .filter_map(|(_, action)| match action {
                Action::Group(_, g) => g.info(),
                Action::Listen(entry) if !entry.disposer.is_disposed() => Some(EffectInfo {
                    label: format!(
                        "ctx.on({})",
                        serde_json::to_string(&entry.event.topic).expect("string")
                    ),
                    children: vec![],
                }),
                Action::Alarm(plan) => plan.live_label().map(|label| EffectInfo {
                    label: label.into(),
                    children: vec![],
                }),
                Action::Effect(..) => Some(EffectInfo {
                    label: "effect".into(),
                    children: vec![],
                }),
                _ => None,
            })
            .collect()
    }
    pub async fn effect_async<F, U, R>(
        &mut self,
        label: impl Into<String>,
        install: impl FnOnce() -> F,
    ) -> Result<EffectGroup>
    where
        F: Future<Output = Result<U>> + Send,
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
    pub fn effect_group(&self, label: impl Into<String>) -> Result<EffectGroup> {
        Ok(self.control()?.reserve_group(label.into())?.0)
    }
    pub fn get_effects(&self) -> Vec<EffectInfo> {
        self.control().map(|c| c.effects()).unwrap_or_default()
    }
    pub async fn effect_async<F, U, R>(
        &self,
        label: impl Into<String>,
        install: impl FnOnce() -> F,
    ) -> Result<EffectGroup>
    where
        F: Future<Output = Result<U>> + Send,
        U: FnOnce() -> R + Send + 'static,
        R: Future<Output = StartResult> + Send + 'static,
    {
        // Reserve ownership before polling the installer. On cancellation
        // remove the exact empty reservation, not a sibling's cleanup.
        struct Pending<'a>(&'a dyn crate::scope::Control, Option<Token>);
        impl Drop for Pending<'_> {
            fn drop(&mut self) {
                if let Some(token) = self.1.take() {
                    self.0.discard_group(token.as_ref());
                }
            }
        }
        let owner = self.control()?;
        let (group, reservation) = owner.reserve_group(label.into())?;
        let mut pending = Pending(owner, Some(reservation));
        let undo = install().await?;
        group.defer_async("dispose", undo)?;
        pending.1 = None;
        Ok(group)
    }
}
