//! Submit concurrent calls from one independent image without any runtime internals.
include!("combined_api.rs");
use std::{future::poll_fn, task::Poll};

#[service(key = "fanout", version = "1.0")]
pub trait Fanout {
    async fn run(&self, ctx: &Ctx<'_, Call>, count: u64) -> Result<Vec<u64>>;
}
struct Caller;
impl Fanout for Caller {
    async fn run(&self, ctx: &Ctx<'_, Call>, count: u64) -> Result<Vec<u64>> {
        let has_service = ctx.get(MixedService)?.is_some();
        let kinds = if has_service { 4 } else { 3 };
        let mut calls = (0..count)
            .map(|id| {
                Some(Box::pin(async move {
                    let value = match id % kinds {
                        0 => {
                            ctx.parallel::<Notify>(&id).await?;
                            id
                        }
                        1 => ctx.serial::<Decide>(&id).await?.ok_or("missing decision")?,
                        2 => {
                            ctx.waterfall_async::<Around>(&id, || {
                                Box::pin(async move {
                                    if id == 2 {
                                        return Err("veto ignored".into());
                                    }
                                    Ok(id - 1)
                                })
                            })
                            .await?
                        }
                        _ => ctx.mixed().echo(id).await?,
                    };
                    if value != id {
                        return Err("response mismatch".to_owned());
                    }
                    StartResult::Ok(())
                }))
            })
            .collect::<Vec<_>>();
        poll_fn(|cx| -> Poll<StartResult> {
            let mut pending = false;
            for slot in &mut calls {
                let Some(call) = slot else {
                    continue;
                };
                match call.as_mut().poll(cx) {
                    Poll::Pending => pending = true,
                    Poll::Ready(result) => {
                        result?;
                        *slot = None;
                    }
                }
            }
            if pending {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
        .await?;
        let counts = ctx.bail::<Counts>(&0)?.ok_or("missing counters")?;
        if has_service && (ctx.mixed().read().await? != counts || ctx.snapshot().await? != counts) {
            return Err("mixed service and listener state differ".into());
        }
        Ok(counts)
    }
}

#[plugin(
    name = "caller",
    provide(FanoutService),
    optional(MixedService),
    emits(Notify, Decide, Around, Counts)
)]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<FanoutService>(Caller)
}
