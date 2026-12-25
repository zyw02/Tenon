//! Compile this exact source for both lifecycle paths. The contract is
//! unknown to the product host and the caller is loaded before its providers.
use plugin_sdk::prelude::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[path = "../basic/memory_api.rs"]
mod memory_api;
use memory_api::{Memory, MemoryExt, MemoryService};
#[path = "../basic/api.rs"]
mod api;
use api::EchoService;

#[service(key = "feature", version = "1.0", wire)]
pub trait Feature {
    async fn run(&self, ctx: &Ctx<'_, Call>, action: String) -> Result<String>;
}

#[cfg(with_events)]
#[event(topic="feature/tick",version="1.0",dispatch="emit",payload=u64,wire)]
pub struct Tick;

#[derive(Default)]
struct Counts {
    started: AtomicUsize,
    stopped: AtomicUsize,
    pair: AtomicUsize,
    private: AtomicUsize,
    live: AtomicUsize,
    sibling: AtomicUsize,
    tick: AtomicUsize,
    released: AtomicUsize,
}
struct Private(&'static str);
impl Memory for Private {
    async fn search(&self, _: String) -> Result<String> {
        Ok(self.0.into())
    }
}
struct State {
    counts: Arc<Counts>,
    memory: Fiber,
    label: ScopeLabel,
    runtime: Mutex<Option<Fiber>>,
}
struct Probe(Arc<State>, u32);
impl Drop for Probe {
    fn drop(&mut self) {
        if self.1 == 1 {
            self.0.counts.released.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Feature for Probe {
    async fn run(&self, ctx: &Ctx<'_, Call>, action: String) -> Result<String> {
        let state = &self.0;
        let count = &state.counts;
        match action.as_str() {
            "read" => {
                let scoped = ctx.isolate::<MemoryService>(Some(state.label));
                let empty = scoped.isolate::<MemoryService>(None);
                assert!(empty.get(MemoryService)?.is_none());
                assert!(empty.get("memory")?.is_none());
                assert!(empty.memory().search("project".into()).await.is_err());
                let named = scoped.get("memory")?.ok_or("missing named client")?;
                let name = named.call("search", "project".into()).await?;
                let value = scoped.memory().search("project".into()).await?;
                assert_eq!(name, value);
                let public = match ctx.get(MemoryService)? {
                    Some(client) => client.search("project".into()).await?,
                    None => "absent".into(),
                };
                Ok(format!("{public}/{value}/{}", self.1))
            }
            "trace" => {
                #[cfg(with_events)]
                ctx.emit::<Tick>(&1)?;
                Ok(format!(
                    "{:?}/{}/{}/{}/{}/{}/{}/{}",
                    state.memory.state(),
                    count.started.load(Ordering::SeqCst),
                    count.stopped.load(Ordering::SeqCst),
                    count.pair.load(Ordering::SeqCst),
                    count.private.load(Ordering::SeqCst),
                    count.live.load(Ordering::SeqCst),
                    count.sibling.load(Ordering::SeqCst),
                    count.tick.load(Ordering::SeqCst)
                ))
            }
            "swap" => {
                let scoped = ctx.isolate::<MemoryService>(Some(state.label));
                scoped.set::<MemoryService>(Private("second"))?;
                ctx.set::<FeatureService>(Probe(state.clone(), self.1 + 1))?;
                assert_eq!(count.released.load(Ordering::SeqCst), 0);
                Ok(format!("old-{}", self.1))
            }
            "released" => Ok(count.released.load(Ordering::SeqCst).to_string()),
            "forbidden" => {
                assert!(ctx.set::<MemoryService>(Private("public")).is_err());
                Ok("denied".into())
            }
            "effect" => {
                let counts = count.clone();
                let disposer = ctx.effect(|| {
                    counts.live.fetch_add(1, Ordering::SeqCst);
                    Ok(move || {
                        counts.live.fetch_sub(1, Ordering::SeqCst);
                        Ok(())
                    })
                })?;
                assert!(disposer.dispose(ctx)?);
                assert!(!disposer.dispose(ctx)?);
                Ok("once".into())
            }
            "mount" | "watch" => {
                let counts = count.clone();
                let mount = move |c: &mut Ctx<'_, Setup>| {
                    let counts = counts.clone();
                    c.effect(|| {
                        counts.live.fetch_add(1, Ordering::SeqCst);
                        Ok(move || {
                            counts.live.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        })
                    })?;
                    Ok(())
                };
                let handle = if action == "mount" {
                    ctx.plugin(mount).await?
                } else {
                    ctx.inject::<MemoryService>(mount).await?
                };
                let status = format!("{:?}", handle.settled().await?);
                *state.runtime.lock().unwrap() = Some(handle);
                Ok(status)
            }
            "unmount" => {
                let handle = state
                    .runtime
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or("no live registration")?;
                assert!(handle.dispose_async().await?);
                assert!(!handle.dispose_async().await?);
                Ok("disposed".into())
            }
            "dispose" => {
                assert_eq!(state.memory.uid().is_none(), state.memory.is_disposed());
                Ok(state.memory.dispose_async().await?.to_string())
            }
            "restart" => {
                state.memory.restart().await?;
                Ok(format!("{:?}", state.memory.settled().await?))
            }
            _ => Err("unknown test case".into()),
        }
    }
}
#[cfg_attr(
    with_events,
    plugin(
        name = "probe",
        provide(FeatureService),
        optional(MemoryService, EchoService),
        emits(Tick),
        observes(Tick)
    )
)]
#[cfg_attr(
    not(with_events),
    plugin(
        name = "probe",
        provide(FeatureService),
        optional(MemoryService, EchoService)
    )
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let counts = Arc::new(Counts::default());
    let sibling = counts.clone();
    ctx.inject::<()>(move |child| {
        sibling.sibling.fetch_add(1, Ordering::SeqCst);
        let cancelled = child.plugin(|_| Err("cancelled child activated".into()))?;
        assert!(cancelled.dispose()?);
        Ok(())
    })?;
    let label = ScopeLabel::new();
    {
        let mut private = ctx.isolate::<MemoryService>(Some(label));
        private.provide::<MemoryService>(Private("first"))?;
        assert!(
            private
                .provide::<MemoryService>(Private("duplicate"))
                .is_err()
        );
        private.set::<MemoryService>(Private("private"))?;
        let counter = counts.clone();
        private.inject::<(MemoryService,)>(move |_| {
            counter.private.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })?;
    }
    let active = counts.clone();
    let memory = ctx.inject::<MemoryService>(move |child| {
        let counters = active.clone();
        child.effect(|| {
            counters.started.fetch_add(1, Ordering::SeqCst);
            Ok(move || {
                counters.stopped.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })?;
        #[cfg(with_events)]
        {
            let counters = active.clone();
            child.on::<Tick>(move |_| {
                counters.tick.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })?;
        }
        Ok(())
    })?;
    let pair = counts.clone();
    ctx.inject::<(MemoryService, EchoService)>(move |_| {
        pair.pair.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })?;
    let state = Arc::new(State {
        counts,
        memory,
        label,
        runtime: Mutex::new(None),
    });
    ctx.provide::<FeatureService>(Probe(state.clone(), 0))?;
    ctx.set::<FeatureService>(Probe(state, 1))
}
