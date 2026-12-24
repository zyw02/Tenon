//! A staged group has one owner. It is either transferred to the kernel's
//! cleanup stack or unwound on the image owner before the image is released.
use super::*;
use plugin_abi::{
    effects::{Cleanup, EffectGroup, EffectInfo, Group, Remove},
    scope::{CleanupStatus, Token},
};
use std::sync::OnceLock;
type Guest<T> = plugin_abi::Result<T>;

/// The activation's private dependency view is lent only while its callback
/// is polled. It has no discovery grant, editing port or persistent client.
pub(super) fn defer(ctx: &mut Ctx<'_, Setup>, plan: plugin_abi::Deferred, proxy: &Proxy) {
    struct Owner {
        plan: plugin_abi::Deferred,
        imports: Arc<Imports>,
        image: Arc<Instance>,
    }
    impl Owner {
        async fn run(self, view: Ctx<'_, Call>) -> StartResult {
            let mut guard = Check(Arc::downgrade(&self.plan.status));
            let _pin = self.image.enter_image(true)?;
            let (path, server) = startup::Bootstrap::build(view, &self.imports)?;
            let result = startup::Bootstrap::drive(server, self.plan.start(path)).await;
            if let Err(message) = &result
                && let Some(status) = guard.0.upgrade()
            {
                let _ = status.set(message.clone());
            }
            guard.0 = Weak::new();
            Ok(result?)
        }
    }
    let owner = Owner {
        plan,
        imports: proxy.imports.clone(),
        image: proxy.instance.clone(),
    };
    ctx.defer_imports(move |view| Box::pin(owner.run(view)));
}

pub(super) fn describe(info: plugin_sdk::EffectInfo) -> EffectInfo {
    EffectInfo {
        label: info.label,
        children: info.children.into_iter().map(describe).collect(),
    }
}
pub(super) fn fiber(value: plugin_sdk::Fiber) -> plugin_abi::Fiber {
    let token = plugin_abi::Fiber::default();
    token.bind(events::Local(value)).expect("new fiber");
    token
}

struct Handle {
    group: plugin_sdk::EffectGroup,
    status: Weak<Cleanup>,
    image: OnceLock<Weak<Instance>>,
}
impl Handle {
    fn new(group: plugin_sdk::EffectGroup, status: &CleanupStatus) -> Arc<Self> {
        Arc::new(Self {
            group,
            status: Arc::downgrade(status),
            image: OnceLock::new(),
        })
    }
    fn attach(&self, image: &Arc<Instance>) {
        self.image
            .set(Arc::downgrade(image))
            .expect("one activation per cleanup group");
    }
}
pub(super) fn live(
    group: plugin_sdk::EffectGroup,
    status: &CleanupStatus,
    image: &Arc<Instance>,
) -> (EffectGroup, Token) {
    let h = Handle::new(group.clone(), status);
    h.attach(image);
    (EffectGroup(h), Box::new(group))
}

struct Step {
    remove: Remove,
    // Never let a guest destructor run after its image has been released.
    pin: Option<Arc<Instance>>,
}
impl Step {
    async fn execute(self, status: Weak<Cleanup>) -> StartResult {
        let _pin = self
            .pin
            .as_ref()
            .map(|image| image.enter_image(true))
            .transpose()?;
        let mut guard = Check(status);
        let result = (self.remove)().await;
        if let Err(message) = &result
            && let Some(status) = guard.0.upgrade()
        {
            let _ = status.set(message.clone());
        }
        guard.0 = Weak::new();
        Ok(result?)
    }
}
struct Check(Weak<Cleanup>);
impl Drop for Check {
    fn drop(&mut self) {
        if let Some(status) = self.0.upgrade() {
            let _ = status.set("async cleanup did not finish".into());
        }
    }
}
impl Group for Handle {
    fn defer(&self, label: String, remove: Remove) -> Guest<()> {
        let pin = self
            .image
            .get()
            .map(|image| image.upgrade().ok_or("retired plugin"))
            .transpose()?;
        let step = Step { remove, pin };
        let status = self.status.clone();
        self.group
            .defer_async(label, move || step.execute(status))
            .map_err(|e| e.to_string())
    }
    fn info(&self) -> Option<EffectInfo> {
        self.group.info().map(describe)
    }
    fn dispose(&self) -> ServiceFuture<'_, Guest<bool>> {
        Box::pin(async move { self.group.dispose().await.map_err(|e| e.to_string()) })
    }
}
struct Plan {
    prepared: Option<aios_kernel::PreparedEffects>,
    api: Arc<Handle>,
    status: CleanupStatus,
}
impl Drop for Plan {
    fn drop(&mut self) {
        if let Some(owner) = self.prepared.take() {
            self.status.enqueue(Box::pin(owner.rollback()));
        }
    }
}
pub(crate) fn prepare_group(label: String, status: CleanupStatus) -> (Token, EffectGroup) {
    let (owner, group) = aios_kernel::PreparedEffects::new(label);
    let api = Handle::new(group, &status);
    let plan = Plan {
        prepared: Some(owner),
        api: api.clone(),
        status,
    };
    (Box::new(plan), EffectGroup(api))
}
pub(super) fn attach(ctx: &mut Ctx<'_, Setup>, token: Token, image: Arc<Instance>) -> StartResult {
    let mut plan = token
        .downcast::<Plan>()
        .map_err(|_| "unexpected effect registration")?;
    plan.api.attach(&image);
    // Cleanup is LIFO. Keep the image pinned until all staged steps and any
    // paused manual disposal have actually finished.
    ctx.defer(move |_| {
        drop(image);
        Ok(())
    });
    ctx.attach_effects(plan.prepared.take().expect("single owner"));
    Ok(())
}
