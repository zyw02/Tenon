//! An ordinary image with neither event declarations nor a scheduling policy.
include!("pressure_api.rs");
use std::{future::poll_fn, task::Poll, time::Instant};

#[service(key = "fanout", version = "1.0", wire)]
pub trait Fanout {
    async fn run(&self, ctx: &Ctx<'_, Call>, count: u32) -> Result<Vec<u64>>;
}

struct Caller;
impl Fanout for Caller {
    async fn run(&self, ctx: &Ctx<'_, Call>, count: u32) -> Result<Vec<u64>> {
        let mut tasks = (0..u64::from(count))
            .map(|id| Some(Box::pin(async move { ctx.probe().echo(id).await })))
            .collect::<Vec<_>>();
        let mut results = vec![0; tasks.len()];
        let mut times = vec![0; tasks.len()];
        // All requests share this start. Include caller-side send waits.
        let start = Instant::now();
        poll_fn(|cx| -> Poll<Result<()>> {
            let mut waiting = false;
            for (i, task) in tasks.iter_mut().enumerate() {
                let Some(f) = task else { continue };
                match f.as_mut().poll(cx) {
                    Poll::Pending => waiting = true,
                    Poll::Ready(answer) => {
                        results[i] = answer?;
                        times[i] = start.elapsed().as_micros() as u64;
                        *task = None;
                    }
                }
            }
            if waiting {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
        .await?;
        results.extend(times);
        Ok(results)
    }
}

#[plugin(name = "caller", provide(FanoutService), inject(ProbeService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<FanoutService>(Caller)
}
