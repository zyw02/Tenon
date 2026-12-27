//! Read one complete Kubernetes EndpointSlice list in a kernel-owned task.
//! Neither a reactor nor a private thread can outlive the plugin activation.
use plugin_sdk::{
    prelude::*,
    routing::{NodeSnapshot, NodeSource, NodeSourceService},
};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

mod client;
mod selection;

struct Discovery {
    settings: Arc<selection::Settings>,
    cursor: Mutex<selection::Cursor>,
    busy: Arc<AtomicBool>,
    failed: AtomicBool,
}

struct Permit(Arc<AtomicBool>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl NodeSource for Discovery {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        let result = self.read(ctx, after).await;
        let previous = self.failed.swap(result.is_err(), Ordering::Relaxed);
        match &result {
            Err(reason) if !previous => ctx.logger().warn(reason),
            Ok(_) if previous => ctx.logger().info("EndpointSlice list recovered"),
            _ => {}
        }
        result
    }
}
impl Discovery {
    async fn read(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        if after != 0 {
            ctx.sleep(self.settings.poll()).await?;
        }
        let deadline = std::time::Instant::now() + self.settings.timeout();
        let deadline = ctx.deadline().map_or(deadline, |limit| limit.min(deadline));
        let tasks = ctx.task_scope()?;
        if self.busy.swap(true, Ordering::Acquire) {
            return Err("EndpointSlice read already in progress".into());
        }
        let permit = Arc::new(Permit(self.busy.clone()));
        self.cursor
            .lock()
            .expect("discovery cursor")
            .check_after(after)?;
        let output = Arc::new(OnceLock::new());
        let worker = output.clone();
        let settings = self.settings.clone();
        // Even if the caller disappears, keep the permit until the worker
        // finishes. Only the surviving caller may publish a new revision.
        let held = permit.clone();
        tasks.spawn_blocking("endpoint-slices", 1024, move |task| {
            let _busy = held;
            let result = client::list(&settings, deadline, &|| task.is_cancelled());
            let _ = worker.set(result);
            Ok(())
        })?;
        tasks.join().await;
        if ctx.cancelled() || std::time::Instant::now() >= deadline {
            return Err("EndpointSlice read cancelled or expired".into());
        }
        let nodes = Arc::into_inner(output)
            .and_then(OnceLock::into_inner)
            .ok_or("EndpointSlice read stopped")??;
        self.cursor
            .lock()
            .expect("discovery cursor")
            .publish(after, nodes)
    }
}

#[plugin(name = "discovery-kubernetes", provide(NodeSourceService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let settings: selection::Settings = serde_json::from_str(&ctx.config_text())
        .map_err(|_| "invalid discovery-kubernetes configuration")?;
    settings.validate()?;
    client::endpoint(&settings)?;
    ctx.provide::<NodeSourceService>(Discovery {
        settings: Arc::new(settings),
        cursor: Mutex::default(),
        busy: Arc::default(),
        failed: AtomicBool::new(false),
    })
}

#[cfg(test)]
mod tests;
