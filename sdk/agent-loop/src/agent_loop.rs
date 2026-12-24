//! Single writer per session. No global lock, private executor or per-session plugin.
use crate::contracts::*;
use crate::reentrant;
use plugin_sdk::prelude::*;
use std::{collections::BTreeSet, time::Instant};

pub fn manifest() -> Manifest {
    reentrant("agent-loop")
        .provide::<AgentLoopService>(0)
        .inject::<AgentsService>(0)
        .inject::<LlmService>(0)
        .inject::<ToolsService>(0)
}

pub struct Driver;
impl Plugin for Driver {
    type Config = ();
    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, _: &()) -> StartResult {
        ctx.provide::<AgentLoopService>(Driver)
    }
}
plugin_sdk::export_plugin!(manifest, || Driver);

impl AgentLoop for Driver {
    async fn followup(&self, ctx: &Ctx<'_, Call>, session: Session, order: Order) -> Result<Turn> {
        let entered = Instant::now();
        let writer = ctx.agents().enter(session)?;
        let turn = self.drive(ctx, order, entered).await?;
        writer.commit(order, &turn);
        Ok(turn)
    }
}

impl Driver {
    async fn drive(&self, ctx: &Ctx<'_, Call>, order: Order, entered: Instant) -> Result<Turn> {
        let (mut model_us, mut tools_us) = (0, 0);
        let order = order.validate()?;
        let mut last = None;
        let mut ids = BTreeSet::new();
        let (mut attempts, mut peak) = (0, 0);
        // A fixture safety limit. DSH applications choose their own turn policy.
        for steps in 1..=8 {
            if ctx.cancelled() {
                return Err("turn cancelled".into());
            }
            let bytes = last.as_ref().map_or(0, |m: &Observation| m.text.len());
            let start = Instant::now();
            let model_ctx = ctx.with_payload_bytes(bytes);
            let llm = model_ctx.llm();
            let (tx, rx) = tokio::sync::mpsc::channel(2);
            let (_, action) = tokio::try_join!(
                llm.stream(order, last.take(), tx),
                crate::model::assemble(rx),
            )?;
            model_us += start.elapsed().as_micros() as u64;
            match action {
                Action::Invoke(call) => {
                    if !ids.insert(call.id) {
                        return Err("duplicate tool call id".into());
                    }
                    let id = call.id;
                    let start = Instant::now();
                    let result = ctx
                        .with_payload_bytes(call.code.len())
                        .tools()
                        .execute(order, call)
                        .await?;
                    tools_us += start.elapsed().as_micros() as u64;
                    if result.id != id {
                        return Err("tool call id mismatch".into());
                    }
                    attempts += result.attempts;
                    peak = peak.max(result.peak);
                    last = Some(result);
                }
                Action::Finish(answer) => {
                    if answer.ticket != order.ticket {
                        return Err("answer belongs to a different order".into());
                    }
                    return Ok(Turn {
                        answer,
                        steps,
                        attempts,
                        peak,
                        entered,
                        model_us,
                        tools_us,
                    });
                }
            }
        }
        Err("step limit reached".into())
    }
}
