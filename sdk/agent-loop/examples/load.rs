//! All requests go through the SDK-generated host client. This driver starts
//! simulated users, not plugin workers. It does not schedule child tool calls.
use aios_ptc::{contracts::*, product::Product};
use plugin_sdk::{host::CallOptions, prelude::*};
use serde::{Deserialize, Serialize};
use serde_json::json;
mod common;
use common::*;
use std::{
    future::poll_fn,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{Barrier, watch},
    task::JoinSet,
};

#[derive(Deserialize, Serialize, Debug)]
#[serde(default, deny_unknown_fields)]
struct Case {
    sessions: usize,
    parts: u8,
    price: bool,
    parallel: usize,
    turns: usize,
    programs: usize,
    files: usize,
    queue: usize,
    model_ms: u64,
    storage_ms: u64,
    // Optional independent price queries arriving during the stock burst.
    probes: usize,
    arrive_ms: u64,
    separate_flow: bool,
}
impl Default for Case {
    fn default() -> Self {
        Self {
            sessions: 1000,
            parts: 10,
            price: false,
            parallel: 10,
            turns: 128,
            programs: 32,
            files: 32,
            queue: 4096,
            model_ms: 25,
            storage_ms: 0,
            probes: 0,
            arrive_ms: 100,
            separate_flow: false,
        }
    }
}

#[derive(Serialize)]
struct Sample {
    input: Order,
    session_id: u64,
    probe: bool,
    offered_us: u64,
    first_poll_us: u64,
    submitted_us: u64,
    entered_us: Option<u64>,
    queue_full: bool,
    end_us: u64,
    result: std::result::Result<Turn, String>,
}

async fn run(c: Case, root: String) -> Result<()> {
    if !(1..=10000).contains(&c.sessions) || c.probes > 1000 || c.arrive_ms > 10_000 {
        return Err("invalid test size".into());
    }
    let mut product = Product::new(root.into());
    product.model_delay = Duration::from_millis(c.model_ms);
    product.storage_delay = Duration::from_millis(c.storage_ms);
    product.policy.max_parallel_sub_calls = c.parallel.try_into()?;
    product.turns = c.turns;
    product.programs = c.programs;
    product.files = c.files;
    product.queued = c.queue;
    let k = product.mount().await?;
    let a = k.service::<AgentsService>("demo").ok_or("missing agents")?;
    let h = Arc::new(
        k.service::<AgentLoopService>("demo")
            .ok_or("missing agentLoop")?,
    );
    let n = c.sessions + c.probes;
    let sessions = (0..n)
        .map(|_| AgentsService::bind(&a).create())
        .collect::<Result<Vec<_>>>()?;
    let ready = Arc::new(Barrier::new(n + 1));
    let (start, trigger) = watch::channel(None::<Instant>);
    let mut tasks = JoinSet::new();
    for (id, session) in sessions.iter().enumerate() {
        let session_id = session.id();
        let session = session.clone();
        let probe = id >= c.sessions;
        let offered_us = if probe { 1000 * c.arrive_ms } else { 0 };
        let input = Order {
            ticket: id as u32,
            parts: if probe { 0 } else { c.parts },
            price: probe || c.price,
        }
        .validate()?;
        let group = if probe && c.separate_flow { 2 } else { 1 };
        let (mut go, ready, h) = (trigger.clone(), ready.clone(), h.clone());
        tasks.spawn(async move {
            ready.wait().await;
            let origin = (*go.wait_for(Option::is_some).await.unwrap()).unwrap();
            if probe {
                tokio::time::sleep_until((origin + Duration::from_micros(offered_us)).into()).await;
            }
            let first_poll_us = micros(origin);
            let client = AgentLoopService::bind_with(&h, CallOptions::default().with_flow(group));
            let mut future = std::pin::pin!(client.followup(session, input));
            let mut submitted = None;
            let reply = poll_fn(|cx| {
                let step = future.as_mut().poll(cx);
                submitted.get_or_insert_with(|| micros(origin));
                step
            })
            .await;
            let end_us = micros(origin);
            let entered_us = reply
                .as_ref()
                .ok()
                .map(|t| t.entered.duration_since(origin).as_micros() as u64);
            let queue_full = reply
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<CallError>())
                == Some(&CallError::Scheduling(ScheduleError::QueueFull));
            Sample {
                input,
                session_id,
                probe,
                offered_us,
                first_poll_us,
                submitted_us: submitted.unwrap(),
                entered_us,
                queue_full,
                end_us,
                result: reply.map_err(|e| e.to_string()),
            }
        });
    }
    ready.wait().await;
    let before_batch = process();
    let origin = Instant::now();
    start.send(Some(origin))?;
    let mut samples = Vec::with_capacity(n);
    while let Some(record) = tasks.join_next().await {
        samples.push(record?);
    }
    let after_batch = process();
    samples.sort_unstable_by_key(|s| s.input.ticket);
    for (i, sample) in samples.iter().enumerate() {
        let history = sessions[i].history();
        let valid = match &sample.result {
            Ok(turn) => history.as_slice() == [(sample.input, turn.clone())],
            Err(_) => history.is_empty(),
        };
        if !valid || sample.session_id != i as u64 || sample.input.ticket != i as u32 {
            return Err("session history mismatch".into());
        }
    }
    let load = loads(&k)?;
    let (entered, active, peak) = product.read_meter.snapshot();
    let (programs, reads, prices) = product.dispatch_meter.snapshot();
    let recovery = if let Some(i) = samples.iter().position(|s| s.result.is_err()) {
        let retry = AgentLoopService::bind(&h)
            .followup(sessions[i].clone(), samples[i].input)
            .await?;
        if sessions[i].history() != [(samples[i].input, retry.clone())] {
            return Err("recovery history mismatch".into());
        }
        Some(retry)
    } else {
        None
    };
    let retired = retire(&k)?;
    let result = json!({
        "case":c, "workers":2, "blocking_cap":4, "load":load,
        "opened":n, "histories_checked":samples.len(),
        "before_batch":before_batch, "after_batch":after_batch,
        "read_body":{"entered":entered, "active":active, "peak":peak},
        "tools_execute":{"run_code":programs, "read":reads, "price":prices},
        "samples":samples, "recovery":recovery, "retired":retired,
    });
    serde_json::to_writer(std::io::stdout(), &result)?;
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let root = args
        .next()
        .ok_or("expected inventory directory and optional JSON scenario")?;
    let case: Case = serde_json::from_str(&args.next().unwrap_or_else(|| "{}".into()))?;
    runtime()?
        .block_on(async { tokio::time::timeout(Duration::from_secs(180), run(case, root)).await? })
}
