//! One counter measures simultaneously active bodies across *all* entry types.
include!("combined_api.rs");
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::SeqCst},
};
use std::time::Duration;

#[derive(Default)]
struct State {
    running: AtomicU64,
    peak: AtomicU64,
    done: [AtomicU64; 4],
    once: AtomicU64,
}

struct Active<'a>(&'a AtomicU64);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

impl State {
    async fn work(&self, ctx: &Ctx<'_, Call>, kind: usize) -> StartResult {
        let active = self.running.fetch_add(1, SeqCst) + 1;
        let _guard = Active(&self.running);
        self.peak.fetch_max(active, SeqCst);
        ctx.sleep(Duration::from_millis(6)).await?;
        self.done[kind].fetch_add(1, SeqCst);
        Ok(())
    }
    fn snapshot(&self) -> Vec<u64> {
        self.done
            .iter()
            .chain([&self.running, &self.peak, &self.once])
            .map(|n| n.load(SeqCst))
            .collect()
    }
}
struct Provider(Arc<State>);
impl Mixed for Provider {
    async fn echo(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<u64> {
        self.0.work(ctx, 3).await?;
        Ok(id)
    }
    fn read(&self) -> Result<Vec<u64>> {
        Ok(self.0.snapshot())
    }
}

#[plugin(
    name = "provider",
    provide(MixedService),
    observes(Notify),
    hooks(Counts, Decide),
    hook_phase(Around, "around")
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let state = Arc::new(State::default());
    let view = state.clone();
    ctx.on::<Counts>(move |_| Ok(Some(view.snapshot())))?;
    let view = state.clone();
    ctx.once::<Notify>(move |_| {
        view.once.fetch_add(1, SeqCst);
        Box::pin(async { Ok(()) })
    })?;
    let view = state.clone();
    ctx.on_with_ctx::<Notify>(move |ctx, _| {
        let view = view.clone();
        Box::pin(async move { view.work(ctx, 0).await })
    })?;
    let view = state.clone();
    ctx.on_with_ctx::<Decide>(move |ctx, id| {
        let view = view.clone();
        Box::pin(async move {
            view.work(ctx, 1).await?;
            Ok(Some(*id))
        })
    })?;
    ctx.on::<Decide>(|_| Box::pin(async { Err("serial continued after a decision".into()) }))?;
    let view = state.clone();
    ctx.on_with_ctx::<Around>(move |ctx, step| {
        let view = view.clone();
        Box::pin(async move {
            view.work(ctx, 2).await?;
            if *step.payload == 2 {
                return Ok(2);
            }
            Ok(step.next().await? + 1)
        })
    })?;
    ctx.provide::<MixedService>(Provider(state))
}
