//! Closed-loop load. Each live session issues its next task only after its
//! previous result. Record every admitted turn, including warm-up and drain.
mod common;
use aios_ptc::{contracts::*, product::Product};
use common::*;
use plugin_sdk::{host::CallOptions, prelude::*};
use serde::Serialize;
use serde_json::json;
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{Barrier, watch},
    task::JoinSet,
};

#[derive(Serialize)]
struct Row {
    session: u64,
    start_us: u64,
    entered_us: u64,
    end_us: u64,
    ticket: u32,
    unit_price: u32,
    total: u64,
    value: u64,
}

async fn run(root: PathBuf, count: usize, seconds: u64, width: usize, model_ms: u64) -> Result<()> {
    if model_ms > 500 || !(1..=2000).contains(&count) || !(1..=120).contains(&seconds) {
        return Err(
            "expected 1..=2000 sessions, 1..=120 measurement seconds and 0..=500 ms model delay"
                .into(),
        );
    }
    let amounts: Vec<Vec<u32>> =
        serde_json::from_slice(&tokio::fs::read(root.join("expected.json")).await?)?;
    let prices: Vec<u32> =
        serde_json::from_slice(&tokio::fs::read(root.join("prices.json")).await?)?;
    if amounts.len() < 1000 || prices.len() < 1000 || amounts[..1000].iter().any(|r| r.len() < 10) {
        return Err("prepare at least 1000 orders of 10 parts".into());
    }
    let expected = Arc::new(
        (0..1000)
            .map(|i| {
                let total: u64 = amounts[i][..10].iter().map(|x| u64::from(*x)).sum();
                Answer {
                    ticket: i as u32,
                    amounts: amounts[i][..10].to_vec(),
                    total,
                    unit_price: Some(prices[i]),
                    value: Some(total * u64::from(prices[i])),
                }
            })
            .collect::<Vec<_>>(),
    );
    drop((amounts, prices));
    let mut product = Product::new(root);
    product.model_delay = Duration::from_millis(model_ms);
    product.policy.max_parallel_sub_calls = width.try_into()?;
    let k = product.mount().await?;
    let a = k.service::<AgentsService>("demo").ok_or("missing agents")?;
    let h = Arc::new(
        k.service::<AgentLoopService>("demo")
            .ok_or("missing agentLoop")?,
    );
    let mut tasks = JoinSet::new();
    let warm_us = 2_000_000;
    let stop_us = warm_us + seconds * 1_000_000;
    let ready = Arc::new(Barrier::new(count + 1));
    let (start, trigger) = watch::channel(None::<Instant>);
    for id in 0..count {
        let session = AgentsService::bind(&a).create()?;
        if session.id() != id as u64 {
            return Err("duplicate session".into());
        }
        let (mut go, r, h, key) = (trigger.clone(), ready.clone(), h.clone(), expected.clone());
        tasks.spawn(async move {
            let client = AgentLoopService::bind_with(&h, CallOptions::default().with_flow(1));
            let mut samples = Vec::new();
            r.wait().await;
            let origin = (*go.wait_for(Option::is_some).await.unwrap()).unwrap();
            loop {
                let ticket = (id + samples.len() * 37) % 1000;
                let order = Order {
                    ticket: ticket as u32,
                    parts: 10,
                    price: true,
                };
                let start_us = micros(origin);
                if start_us >= stop_us {
                    break;
                }
                let turn = client.followup(session.clone(), order).await?;
                let end_us = micros(origin);
                if turn.answer != key[ticket]
                    || turn.attempts != 11
                    || turn.steps != 2
                    || turn.peak != width.min(11)
                {
                    return Err("wrong answer or dispatch count".into());
                }
                samples.push(Row {
                    session: session.id(),
                    start_us,
                    entered_us: turn.entered.duration_since(origin).as_micros() as u64,
                    end_us,
                    ticket: turn.answer.ticket,
                    total: turn.answer.total,
                    unit_price: turn.answer.unit_price.unwrap(),
                    value: turn.answer.value.unwrap(),
                });
            }
            let history = session.history();
            if samples.is_empty()
                || history.len() != samples.len().min(Session::HISTORY_LIMIT)
                || history
                    .iter()
                    .rev()
                    .zip(samples.iter().rev())
                    .any(|((order, t), r)| {
                        order.ticket != r.ticket || t.answer != key[r.ticket as usize]
                    })
            {
                return Err("wrong session history".into());
            }
            Ok::<_, plugin_sdk::ComponentError>(samples)
        });
    }
    ready.wait().await;
    let before = process();
    start.send(Some(Instant::now()))?;
    let mut rows = Vec::new();
    while let Some(v) = tasks.join_next().await {
        rows.extend(v??);
    }
    let after = process();
    let load = loads(&k)?;
    let (runs, reads, lookups) = product.dispatch_meter.snapshot();
    let (entered, active, peak) = product.read_meter.snapshot();
    if (runs, reads, lookups) != (rows.len(), 10 * rows.len(), rows.len())
        || entered != reads
        || active != 0
        || peak > product.files
    {
        return Err("unexpected actual execution counts".into());
    }
    let retired = retire(&k)?;
    let summary = json!({"sessions":count,"model_ms":model_ms,"parallel":width,"workers":2,"blocking_cap":4,
        "warm_us":warm_us,"stop_us":stop_us,"turns":runs,"load":load,"before":before,"after":after,
        "file_peak":peak,"retired":retired,"executed":[runs,reads,lookups],"rows":rows});
    serde_json::to_writer(std::io::stdout(), &summary)?;
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let data = PathBuf::from(args.next().ok_or("inventory directory required")?);
    let count = args.next().as_deref().unwrap_or("1000").parse()?;
    let seconds = args.next().as_deref().unwrap_or("8").parse::<u64>()?;
    let width = args.next().as_deref().unwrap_or("10").parse()?;
    let model_ms = args.next().as_deref().unwrap_or("25").parse()?;
    runtime()?.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(seconds.saturating_add(60).min(180)),
            run(data, count, seconds, width, model_ms),
        )
        .await?
    })
}
