//! This file is built both as an independent plugin and by the resident SDK.
use plugin_sdk::{Value, prelude::*};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
};

#[path = "../basic/memory_api.rs"]
mod memory_api;
use memory_api::{MemoryExt, MemoryService};
#[service(key = "startup", version = "1.0", wire)]
pub trait Startup {
    async fn probe(&self, ctx: &Ctx<'_, Call>, action: String) -> Result<String>;
}

async fn suspend() {
    let mut waiting = true;
    std::future::poll_fn(|cx| {
        if std::mem::take(&mut waiting) {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}

struct State {
    config: Fiber,
    optional: Fiber,
    commits: Arc<AtomicUsize>,
    starts: Arc<AtomicUsize>,
}

impl Startup for State {
    async fn probe(&self, ctx: &Ctx<'_, Call>, action: String) -> Result<String> {
        let child = &self.config;
        match action.as_str() {
            "reject" => {
                assert!(child.update(0_u32).await.is_err());
                assert!(child.update("foreign").await.is_err());
            }
            "update" => child.update(2_u32).await?,
            "restart" => child.update_with(3_u32, true).await?,
            "resolve" => return Ok(child.resolve_config(6_u32)?.to_string()),
            "status" => (),
            "effects" => {
                let uid = self.config.uid().ok_or("missing child")?;
                assert!(ctx.registry().has(uid));
                let count = ctx.get_effects().len();
                let value = Arc::new(AtomicUsize::new(0));
                let other = value.clone();
                let g = ctx
                    .effect_async("temporary", || async move {
                        suspend().await;
                        Ok(move || async move {
                            suspend().await;
                            other.fetch_add(1, Ordering::AcqRel);
                            Ok(())
                        })
                    })
                    .await?;
                assert_eq!(ctx.get_effects().len(), count + 1);
                assert!(g.dispose().await?);
                assert!(!g.dispose().await?);
                assert_eq!(ctx.get_effects().len(), count);
                return Ok(value.load(Ordering::Acquire).to_string());
            }
            "mount" => {
                let live = ctx
                    .plugin_configured_async(PluginConfig::new(7_u32), |mut child, n| {
                        Box::pin(async move {
                            suspend().await;
                            assert_eq!(*n, 7);
                            child.plugin_async(|_| {
                                Box::pin(async {
                                    suspend().await;
                                    Ok(())
                                })
                            })?;
                            Ok(())
                        })
                    })
                    .await?;
                assert_eq!(live.state(), FiberState::Active);
                live.dispose_async().await?;
                return Ok(format!("{:?}", live.state()));
            }
            _ => return Err("unsupported action".into()),
        }
        Ok(format!(
            "{:?}/{}/{}/{}/{}",
            self.optional.state(),
            child.raw_config::<u32>().ok_or("raw config")?,
            child.effective_config::<u32>().ok_or("resolved config")?,
            self.starts.load(Ordering::Acquire),
            self.commits.load(Ordering::Acquire)
        ))
    }
}
#[plugin(name = "startup", provide(StartupService), optional(MemoryService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    suspend().await;
    let text = PluginConfig::new("raw".to_owned()).resolve(|_| Ok("123".to_owned()));
    ctx.plugin_configured(text, |child, resolved| {
        assert_eq!(resolved, "123");
        assert_eq!(child.config_as::<String>()?, *resolved);
        assert!(child.config_as::<u32>().is_err());
        Ok(())
    })?;
    for value in [Value::Null, Value::from(""), Value::from(123)] {
        ctx.plugin_configured_async(PluginConfig::new(value), |child, resolved| {
            Box::pin(async move {
                suspend().await;
                assert_eq!(child.config_as::<Value>()?, *resolved);
                Ok(())
            })
        })?;
    }
    let commits = Arc::new(AtomicUsize::new(0));
    let count = commits.clone();
    let config = PluginConfig::new(1_u32)
        .resolve(|raw| {
            if *raw == 0 {
                Err("zero".into())
            } else {
                Ok(raw * 10)
            }
        })
        .on_update(|_, v| {
            Ok(if *v == 20 {
                Update::Accept
            } else {
                Update::Restart
            })
        })
        .on_commit(move |_| {
            count.fetch_add(1, Ordering::AcqRel);
            Ok(())
        });
    let starts = Arc::new(AtomicUsize::new(0));
    let count = starts.clone();
    let config = ctx.plugin_configured_async(config, move |mut child, n| {
        let count = count.clone();
        Box::pin(async move {
            suspend().await;
            assert!(child.fiber().is_some());
            assert_eq!(*n % 10, 0);
            assert_eq!(child.config_snapshot::<u32>().as_deref(), Some(n.as_ref()));
            assert!(child.config_snapshot::<String>().is_none());
            assert_eq!(
                child.config_as::<Value>()?,
                Value::Object(Default::default())
            );
            child.defer(move |cleanup| {
                assert!(cleanup.fiber().is_some());
                assert_eq!(
                    cleanup.config_snapshot::<u32>().as_deref(),
                    Some(n.as_ref())
                );
                Ok(())
            });
            count.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
    })?;
    let optional = ctx.inject_async::<MemoryService>(|child| {
        Box::pin(async move {
            suspend().await;
            assert_eq!(child.memory().search("project".into()).await?, "AIOS");
            Ok(())
        })
    })?;
    ctx.provide::<StartupService>(State {
        config,
        optional,
        commits,
        starts,
    })
}
