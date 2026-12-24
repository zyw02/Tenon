//! PTC is a program-level scheduling policy, not a second kernel scheduler.
//! Requests from separate programs share the file and pricing service channels.
use crate::{contracts::*, reentrant, stock};
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use plugin_sdk::prelude::*;
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::{collections::VecDeque, num::NonZeroUsize, time::Duration};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub max_parallel_sub_calls: NonZeroUsize,
    pub max_sub_calls_per_minute: NonZeroUsize,
    pub program_timeout_ms: u64,
    pub tool_timeout_ms: Option<u64>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_parallel_sub_calls: NonZeroUsize::new(10).unwrap(),
            max_sub_calls_per_minute: NonZeroUsize::new(1024).unwrap(),
            program_timeout_ms: 120_000,
            tool_timeout_ms: None,
        }
    }
}

impl Policy {
    pub fn allowance(&self) -> usize {
        ((self.program_timeout_ms as u128 * self.max_sub_calls_per_minute.get() as u128) / 60_000)
            .min(usize::MAX as u128) as usize
    }
}

pub fn manifest() -> Manifest {
    reentrant("tool-registry-ptc")
        .provide::<ToolsService>(0)
        .inject::<PtcRuntimeService>(0)
        .inject::<StockService>(0)
        .uses_optional::<PricesService>(0)
        .emits::<Execute>()
}

pub struct Registry;
impl Plugin for Registry {
    type Config = Policy;
    fn validate(p: &Policy) -> StartResult {
        if !(1..=600_000).contains(&p.program_timeout_ms) || p.tool_timeout_ms == Some(0) {
            return Err("invalid tool or program deadline".into());
        }
        Ok(())
    }
    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, config: &Policy) -> StartResult {
        ctx.provide::<ToolsService>(*config)
    }
}
plugin_sdk::export_plugin!(manifest, || Registry, config = Policy);

/// This profile deliberately exposes one model-facing entry only.
impl Tools for Policy {
    async fn execute(
        &self,
        ctx: &Ctx<'_, Call>,
        order: Order,
        call: ToolCall,
    ) -> Result<Observation> {
        if call.name != "run_code" {
            return Err("UNKNOWN_TOOL: call run_code".into());
        }
        let mut usage = (0, 0);
        let info = ExecutionInfo {
            name: "run_code",
            seq: None,
            timeout_ms: None,
        };
        let result = ctx
            .waterfall_async::<Execute>(&info, || {
                Box::pin(async {
                    let (text, counts) = self.run_program(ctx, order, call.code).await?;
                    usage = counts;
                    Ok(Value::String(text))
                })
            })
            .await?;
        let Value::String(text) = result else {
            return Err("run_code must return text".into());
        };
        Ok(Observation {
            id: call.id,
            text,
            attempts: usage.0,
            peak: usage.1,
        })
    }
}

impl Policy {
    async fn run_program(
        &self,
        ctx: &Ctx<'_, Call>,
        order: Order,
        code: String,
    ) -> Result<(String, (usize, usize))> {
        let (port, requests) = mpsc::channel(1);
        let runtime = ctx.ptc_runtime();
        let program = runtime.run(order, code, port);
        let bindings = self.drive(ctx, order, requests);
        // Both branches run inside this SDK call. Cancelling it drops all
        // outstanding child futures. No Ctx is retained by the engine.
        tokio::time::timeout(Duration::from_millis(self.program_timeout_ms), async {
            tokio::try_join!(program, bindings)
        })
        .await
        .map_err(|_| "CODE_RUN_FAILED: program deadline")?
    }
}

/// The safe list is fixed for the lifetime of a program. Never trust a
/// concurrency flag supplied in the arguments of a model-generated call.
fn parallel(name: &str) -> bool {
    matches!(name, "read" | "price")
}

impl Policy {
    async fn invoke(&self, ctx: &Ctx<'_, Call>, order: Order, binding: Binding) -> Result<Value> {
        if ctx.cancelled() {
            return Err("turn cancelled".into());
        }
        let payload_bytes = binding.args.to_string().len();
        let child = ctx.with_payload_bytes(payload_bytes);
        let timeout_ms = self.tool_timeout_ms;
        let seq = Some(binding.seq);
        match binding.name.as_str() {
            "read" => {
                let arg: Read = serde_json::from_value(binding.args)?;
                if !stock::belongs(order, &arg.file_path) {
                    return Err("stock file outside this order".into());
                }
                child
                    .waterfall_async::<Execute>(
                        &ExecutionInfo {
                            name: "read",
                            seq,
                            timeout_ms,
                        },
                        || Box::pin(async { child.stock().read(arg).await }),
                    )
                    .await
            }
            "price" if order.price => {
                let request: Price = serde_json::from_value(binding.args)?;
                if request.sku != order.ticket {
                    return Err("price outside this order".into());
                }
                child
                    .waterfall_async::<Execute>(
                        &ExecutionInfo {
                            name: "price",
                            seq,
                            timeout_ms,
                        },
                        || Box::pin(async { child.prices().lookup(request).await }),
                    )
                    .await
            }
            _ => Err("UNKNOWN_TOOL: binding not granted".into()),
        }
    }

    async fn drive(
        &self,
        ctx: &Ctx<'_, Call>,
        order: Order,
        mut requests: mpsc::Receiver<Exchange>,
    ) -> Result<(usize, usize)> {
        let width = self.max_parallel_sub_calls.get();
        let mut queue = VecDeque::<Binding>::new();
        let mut active = FuturesUnordered::new();
        // Index by submission order, not by completion time. Settled entries
        // behind a slow head free execution capacity immediately.
        let mut done = VecDeque::<Option<Settlement>>::new();
        let (mut attempts, mut cursor, mut peak) = (0, 0, 0);
        let mut exclusive = false;
        while let Some(step) = requests.recv().await {
            for request in step.calls {
                if request.seq != attempts {
                    return Err("non-contiguous binding sequence".into());
                }
                // Count attempts before lookup, validation and dispatch.
                if attempts >= self.allowance() {
                    return Err("CODE_RUN_FAILED: call limit".into());
                }
                attempts += 1;
                queue.push_back(request);
            }

            let mut ready = Vec::new();
            while ready.is_empty() {
                while !exclusive && active.len() < width && !queue.is_empty() {
                    let safe = parallel(&queue[0].name);
                    if !safe && !active.is_empty() {
                        break;
                    }
                    exclusive = !safe;
                    let request = queue.pop_front().unwrap();
                    done.push_back(None);
                    active
                        .push(async move { (request.seq, self.invoke(ctx, order, request).await) });
                    peak = peak.max(active.len());
                }
                // Wait for one result, then pick up other already-ready replies
                // without waiting for a batch. Never delay a ready prefix for I/O.
                let first = active.next().await.ok_or("program cannot progress")?;
                exclusive = false;
                let mut batch = Some(first);
                while let Some((seq, result)) = batch {
                    let result = match result {
                        // Surface host admission failures without recoding them as model output.
                        Err(e)
                            if e.is::<CallError>()
                                || e.is::<ScheduleError>()
                                || matches!(
                                    e.downcast_ref::<EmitError>(),
                                    Some(EmitError::Admission(_))
                                ) =>
                        {
                            return Err(e);
                        }
                        Err(e) => Err(e.to_string()),
                        Ok(value) => Ok(value),
                    };
                    done[seq - cursor] = Some(Settlement { seq, result });
                    batch = active.next().now_or_never().flatten();
                }
                while let Some(Some(_)) = done.front() {
                    ready.push(done.pop_front().unwrap().unwrap());
                    cursor += 1;
                }
            }
            step.reply
                .send(ready)
                .map_err(|_| "program retired before settlement")?;
        }
        if cursor != attempts || !active.is_empty() || !queue.is_empty() {
            return Err("program left unresolved bindings".into());
        }
        Ok((attempts, peak))
    }
}

pub fn timeout_manifest() -> Manifest {
    reentrant("tool-call-timeout-policy").hooks::<Execute>()
}

#[derive(Debug, Default)]
pub struct DispatchMeter {
    programs: AtomicUsize,
    reads: AtomicUsize,
    prices: AtomicUsize,
}

impl DispatchMeter {
    pub fn snapshot(&self) -> (usize, usize, usize) {
        (
            self.programs.load(Relaxed),
            self.reads.load(Relaxed),
            self.prices.load(Relaxed),
        )
    }
}

pub fn timeout_apply(ctx: &mut Ctx<'_, Setup>, meter: Arc<DispatchMeter>) -> StartResult {
    ctx.on::<Execute>(move |hook| {
        match hook.payload.name {
            "run_code" => &meter.programs,
            "read" => &meter.reads,
            "price" => &meter.prices,
            _ => return Box::pin(async { Err("unexpected tool".into()) }),
        }
        .fetch_add(1, Relaxed);
        Box::pin(async move {
            if let Some(ms) = hook.payload.timeout_ms {
                tokio::time::timeout(Duration::from_millis(ms), hook.next())
                    .await
                    .map_err(|_| "TOOL_TIMEOUT")?
            } else {
                hook.next().await
            }
        })
    })?;
    Ok(())
}
