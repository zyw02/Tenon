extern crate plugin_abi as plugin_sdk;
include!("event_contracts.rs");

#[plugin(name = "bridge", hook_phase(Around, "around"))]
mod compact {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    struct Image(Arc<AtomicUsize>);

    async fn apply(ctx: _) {
        let hits = Arc::new(AtomicUsize::new(0));
        ctx.plugin(|| Ok(()))?;
        ctx.inject::<()>(PluginConfig::new(4usize), |child| {
            assert_eq!(*child.config_snapshot::<usize>().unwrap(), 4);
            Ok(())
        })?;
        let every = hits.clone();
        ctx.plugin(
            move |child, step| {
                let step = *step;
                let every = every.clone();
                child.on::<Audit>(
                    move || {
                        every.fetch_add(step, SeqCst);
                        Ok(())
                    },
                    EventOptions {
                        global: true,
                        ..Default::default()
                    },
                )?;
                Ok(())
            },
            1usize,
        )?;
        let once = hits.clone();
        ctx.inject::<()>(
            move |mut child, step| {
                let once = once.clone();
                async move {
                    child.once::<Audit>(
                        move |call, id| {
                            assert_eq!(call.receiver::<u64>(), Some(id));
                            once.fetch_add(*step, SeqCst);
                            Ok(())
                        },
                        EventOptions {
                            prepend: true,
                            once: false,
                            global: false,
                        },
                    )?;
                    child.defer(|| async { Ok(()) });
                    Ok(())
                }
            },
            10usize,
        )?;
        {
            let mut extended = ctx.extend(42usize);
            extended.on::<Around>(|call, step| async move {
                assert_eq!(call.component(), "bridge");
                Ok(format!("wrapped:{}", step.next().await?))
            })?;
        }
        ctx.provide::<PortService>(Image(hits), || true)?;
    }

    impl Port for Image {
        async fn attempt(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String> {
            let filtered = ctx.filter(|_| true);
            let view = filtered.with_receiver(id);
            view.emit::<Audit>(&id)?;
            let group = ctx.effect(|| async { Ok(|| async { Ok(()) }) }).await?;
            assert!(group.dispose().await?);
            let value = self.0.load(SeqCst);
            ctx.waterfall::<Around>(&id, || async move { Ok(value.to_string()) })
                .await
        }
    }
}
