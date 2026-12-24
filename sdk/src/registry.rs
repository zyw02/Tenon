//! A registry view contains only direct local registrations of the current
//! activation. A stale admitted call cannot append to the next generation.
use crate::{
    Call, Ctx, Dependencies, Fiber, PluginConfig, Result, ServiceFuture, Setup, StartResult,
};
use std::sync::Arc;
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
        Registry(self.0.local_registry())
    }
}
impl Ctx<'_, Call> {
    pub fn registry(&self) -> Registry {
        Registry(self.0.local_registry())
    }
    /// Add a local registration without rebuilding the existing host instance.
    /// Call from a committed invocation. Group related edits in one body.
    pub async fn plugin(
        &self,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.plugin_configured(PluginConfig::new(()), move |ctx, _| apply(ctx))
            .await
    }
    pub async fn plugin_configured<C: Send + Sync + 'static>(
        &self,
        config: PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.0
            .mount_configured(Vec::new(), config, move |c, v| {
                apply(&mut Ctx(c.reborrow()), v)
            })
            .await
    }
    pub async fn inject<S: Dependencies>(
        &self,
        apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.inject_configured::<S, _>(PluginConfig::new(()), move |ctx, _| apply(ctx))
            .await
    }
    pub async fn inject_configured<S: Dependencies, C: Send + Sync + 'static>(
        &self,
        config: PluginConfig<C>,
        apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.0
            .mount_configured(S::requirements(), config, move |c, v| {
                apply(&mut Ctx(c.reborrow()), v)
            })
            .await
    }
    pub async fn plugin_async(
        &self,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.plugin_configured_async(PluginConfig::new(()), move |ctx, _| apply(ctx))
            .await
    }
    pub async fn plugin_configured_async<C: Send + Sync + 'static>(
        &self,
        config: PluginConfig<C>,
        apply: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber> {
        self.0
            .mount_configured_async(Vec::new(), config, move |c, v| apply(Ctx(c), v))
            .await
    }
    pub async fn inject_async<S: Dependencies>(
        &self,
        apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> + Send + Sync + 'static,
    ) -> Result<Fiber> {
        self.inject_configured_async::<S, _>(PluginConfig::new(()), move |ctx, _| apply(ctx))
            .await
    }
    pub async fn inject_configured_async<S: Dependencies, C: Send + Sync + 'static>(
        &self,
        config: PluginConfig<C>,
        apply: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
        + Send
        + Sync
        + 'static,
    ) -> Result<Fiber> {
        self.0
            .mount_configured_async(S::requirements(), config, move |c, v| apply(Ctx(c), v))
            .await
    }
}
