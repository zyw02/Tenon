extern crate plugin_abi as plugin_sdk;
include!("text_service_ctx.rs");
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

struct Store;
impl Text for Store {
    async fn read_value(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<String> {
        let group = ctx.task_scope()?;
        let done = Arc::new(AtomicU64::new(0));
        let out = done.clone();
        group.spawn_blocking("work", 8, move |task| {
            if task.is_cancelled() {
                return Err("unexpected early cancellation".into());
            }
            out.store(n + 1, Ordering::Release);
            Ok(())
        })?;
        group.join().await;
        assert_eq!(group.status().outstanding, 0);
        assert_eq!(group.status().peak_outstanding, 1);
        assert!(group.spawn_blocking("late", 8, |_| Ok(())).is_err());
        Ok(done.load(Ordering::Acquire).to_string())
    }
}

#[plugin(name = "text-provider", provide(TextService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<TextService>(Store)
}
