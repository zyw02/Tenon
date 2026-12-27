extern crate plugin_abi as plugin_sdk;
include!("event_contracts.rs");

#[cfg(business_ctx)]
mod business {
    pub struct Ctx;
    impl Ctx {
        pub fn emit<E>(&self, _: &u64) {}
        pub fn on<E>(&self, handler: impl FnOnce(u64, u64)) {
            handler(1, 2);
        }
    }
}

#[plugin(name = "bridge", observes(Notify), hook_phase(Around, "around"))]
mod compact {
    use super::*;
    #[cfg(business_ctx)]
    use crate::business::Ctx;
    #[cfg(not(business_ctx))]
    use plugin_sdk::prelude::Ctx;
    use plugin_sdk::prelude::Ctx as CallCtx;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    struct Image(Arc<AtomicUsize>);

    #[cfg(business_ctx)]
    fn log(bus: &Ctx) {
        bus.emit::<Secret>(&0);
        bus.on::<Secret>(|_, _| {});
    }
    #[cfg(not(business_ctx))]
    fn listen(ctx: &mut Ctx<'_, Setup>) -> StartResult {
        ctx.on(Record, || Ok(()))?;
        Ok(())
    }
    impl Audit {
        fn send<'a>(ctx: &'a CallCtx<'_, Call>, id: &'a u64) -> ServiceFuture<'a, StartResult> {
            Box::pin(async move { ctx.emit(Self, id) })
        }
    }

    // Provider metadata must still use Option::None.
    enum Selection {
        None,
    }
    use Selection::None;

    struct Local;
    impl Local {
        fn on(&self, visit: impl FnOnce(u64, u64)) {
            visit(1, 2);
        }
    }

    async fn apply(ctx: _) {
        #[cfg(business_ctx)]
        log(&Ctx);
        // These items only exist during setup, outside plugin_manifest.
        enum State {
            Ready,
        }
        use {super::Around as LocalHook, State::Ready};
        type Shared = Arc<State>;
        let _ = (Shared::new(Ready), None);

        #[cfg(any())]
        for _ in 0..1 {
            ctx.on(NotCompiled, || Ok(()))?;
        }
        match () {
            #[cfg(any())]
            () => ctx.on::<NotCompiled>(|| Ok(()))?,
            () => (),
        }
        // Pattern bindings can reuse the name of the SDK context. These
        // calls must stay on Local, and the original ctx must be restored.
        let mut local = vec![Local];
        for ctx in &local {
            ctx.on(|_, _| {});
        }
        if let Some(ctx) = local.first() {
            ctx.on(|_, _| {});
        }
        match local.as_slice() {
            [ctx] => ctx.on(|_, _| {}),
            _ => unreachable!(),
        }
        while let Some(ctx) = local.pop() {
            ctx.on(|_, _| {});
        }
        {
            let (ctx, _) = (Local, ());
            ctx.on(|_, _| {});
        }
        let hits = Arc::new(AtomicUsize::new(0));
        let timer = ctx.throttle(|_: u64| Ok(()), std::time::Duration::from_secs(1))?;
        assert!(timer.dispose());
        #[cfg(business_ctx)]
        ctx.on::<Record>(|| Ok(()))?;
        #[cfg(not(business_ctx))]
        listen(ctx)?;
        ctx.plugin(|| Ok(()))?;
        ctx.inject([], PluginConfig::new(4usize), |child| {
            assert_eq!(*child.config_snapshot::<usize>().unwrap(), 4);
            Ok(())
        })?;
        let every = hits.clone();
        ctx.plugin(
            move |child, step| {
                // The outer Secret is an unapproved, different topic.
                type Topic = Secret;
                #[cfg(all())]
                use super::Audit as Secret;
                #[cfg(any())]
                use super::Secret;
                let step = *step;
                let every = every.clone();
                #[cfg(all())]
                child.on(
                    Topic,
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
        ctx.inject(
            [],
            move |mut child, step| {
                let once = once.clone();
                async move {
                    child.once(
                        Audit,
                        {
                            use super::Record as Topic;
                            let step = *step;
                            move |call, id| {
                                assert_eq!(call.receiver::<u64>(), Some(id));
                                once.fetch_add(step, SeqCst);
                                call.emit(Topic, id)
                            }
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
            type Layer = LocalHook;
            let mut extended = ctx.extend(42usize);
            extended.on(Layer, {
                let component = "bridge";
                async move |call, step| -> Result<String> {
                    assert_eq!(call.component(), component);
                    Ok(format!("wrapped:{}", step.next().await?))
                }
            })?;
        }
        ctx.provide(PortService, Image(hits), || true)?;
        #[cfg(all())]
        {
            if ctx.config() == "check" {
                ctx.once::<Audit>(|| Ok(()))?;
            }
        }
    }

    impl Port for Image {
        async fn attempt(&self, ctx: &CallCtx<'_, Call>, id: u64) -> Result<String> {
            let filtered = ctx.filter(|_| true);
            let view = filtered.with_receiver(id);
            let denied = view.events().dispatch(Secret).is_err();
            let listeners = view.events().dispatch(Audit)?.len();
            assert!(denied);
            assert!(listeners > 0);
            Audit::send(&view, &id).await?;
            let group = ctx.effect(|| async { Ok(|| async { Ok(()) }) }).await?;
            assert!(group.dispose().await?);
            let value = self.0.load(SeqCst);
            ctx.waterfall(Around, id, || async move { Ok(value.to_string()) })
                .await
        }
    }
}
