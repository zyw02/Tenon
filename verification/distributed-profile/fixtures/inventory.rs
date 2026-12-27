//! Sample discovery plugin. Its private lease protocol can be replaced
//! without rebuilding either the host or the business plugins.
mod beacon;
use beacon::*;
use plugin_sdk::{
    prelude::*,
    routing::{NodeRecord, NodeSnapshot, NodeSource, NodeSourceService},
    serde::Deserialize,
};
use std::{
    future::{Future, poll_fn},
    io::ErrorKind,
    net::UdpSocket,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::Poll,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(crate = "plugin_sdk::serde", deny_unknown_fields)]
struct Config {
    registry: String,
    id: String,
    role: String,
    incarnation: String,
    address: Option<String>,
}

#[event(topic="fixture/inventory/changed", version="1.0", dispatch="emit", payload=u64, wire)]
struct Changed;

#[service(
    key = "fixture.source",
    accessor = "source_control",
    version = "1.0",
    wire
)]
trait SourceControl {
    async fn set(&self, ctx: &Ctx<'_, Call>, mode: String) -> Result<u64>;
    async fn stats(&self) -> Result<(u64, u64, u64)>;
    async fn pending(&self) -> Result<Option<u64>>;
}

struct State {
    view: Option<NodeSnapshot>,
    mode: String,
    first: u64,
    events: u64,
    wakeups: u64,
    polls: u64,
    pending: Option<u64>,
}

#[derive(Clone)]
struct Inventory {
    state: Arc<Mutex<State>>,
    socket: Arc<UdpSocket>,
    sequence: Arc<AtomicU64>,
    notice: Beacon,
}

impl SourceControl for Inventory {
    async fn set(&self, ctx: &Ctx<'_, Call>, mode: String) -> Result<u64> {
        let sequence = {
            let mut state = self.state.lock().unwrap();
            state.mode = mode;
            state.events += 1;
            state.events
        };
        ctx.publish::<Changed>(sequence)
    }
    async fn pending(&self) -> Result<Option<u64>> {
        Ok(self.state.lock().unwrap().pending)
    }
    async fn stats(&self) -> Result<(u64, u64, u64)> {
        let state = self.state.lock().unwrap();
        Ok((state.first, state.events, state.wakeups))
    }
}

impl Inventory {
    async fn refresh(&self, ctx: &Ctx<'_, Call>) -> Result<Vec<NodeRecord>> {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let mut notice = self.notice.clone();
        notice.record.draining = self.state.lock().unwrap().mode == "drain";
        // Only the private, idempotent lease advertisement may be repeated.
        // Share a single nonce and absolute budget across attempts. Reserve
        // part of the lease for the next poll and never extend a caller's limit.
        let packet = bytes((sequence, notice))?;
        let start = Instant::now();
        let end = start + LEASE * 2 / 3;
        let deadline = ctx.deadline().map_or(end, |due| due.min(end));
        let mut retry = start;
        let mut backoff = LEASE / 6;
        let mut wait = Duration::from_millis(5);
        let mut buf = vec![0; 65536];
        while Instant::now() < deadline {
            let now = Instant::now();
            if now >= retry {
                self.socket.send(&packet).map_err(|e| e.to_string())?;
                retry = now + backoff;
                backoff *= 2;
            }
            match self.socket.recv(&mut buf) {
                Ok(n) => {
                    let (nonce, nodes) = parse::<(u64, Vec<NodeRecord>)>(&buf[..n])?;
                    if sequence == nonce {
                        return Ok(nodes);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    ctx.timeout(wait.min(left)).await?;
                    wait = (wait * 2).min(Duration::from_millis(40));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("registry offline".into())
    }
}

impl NodeSource for Inventory {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        // Subscribe first. An event only tells the reader to re-check state.
        // A cold subscriber and a recovering subscriber read a full snapshot.
        let mut changed = ctx.subscribe::<Changed>()?;
        let poll = {
            let mut state = self.state.lock().unwrap();
            state.polls += 1;
            state.pending = None;
            if after == 0 {
                state.first += 1;
            }
            state.polls
        };
        loop {
            let mut nodes = self.refresh(ctx).await?;
            let update = {
                let mut state = self.state.lock().unwrap();
                if state.mode == "offline" {
                    return Err("source suspended".into());
                }
                if state.mode == "bad" {
                    nodes.push(NodeRecord::new("unknown", "unapproved"));
                }
                if let Some(excluded) = state.mode.strip_prefix("omit:") {
                    nodes.retain(|n| n.id != excluded);
                }
                if state.view.as_ref().is_none_or(|v| v.nodes != nodes) {
                    let revision = state.view.as_ref().map_or(1, |v| v.revision + 1);
                    state.view = Some(NodeSnapshot { revision, nodes });
                    state.events += 1;
                    Some(state.events)
                } else {
                    None
                }
            };
            if let Some(sequence) = update {
                ctx.publish::<Changed>(sequence)?;
            }
            if let Some(view) = self
                .state
                .lock()
                .unwrap()
                .view
                .as_ref()
                .filter(|v| v.revision > after)
            {
                return Ok(Some(view.clone()));
            }
            let mut event = std::pin::pin!(changed.wait_async());
            let mut timer = std::pin::pin!(ctx.timeout(Duration::from_millis(110)));
            if !poll_fn(|cx| {
                if let Poll::Ready(batch) = event.as_mut().poll(cx) {
                    return Poll::Ready(batch.map(|_| true));
                }
                timer.as_mut().poll(cx).map(|result| result.map(|_| false))
            })
            .await?
            {
                let mut state = self.state.lock().unwrap();
                if state.mode == "long-poll" {
                    // The lease stays live, but next() does not return. The
                    // independent trust mount must still be observed.
                    state.pending = Some(poll);
                    continue;
                }
                return Ok(None);
            }
            self.state.lock().unwrap().wakeups += 1;
        }
    }
}

#[plugin(
    name = "inventory",
    provide(NodeSourceService, SourceControlService),
    observes(Changed),
    emits(Changed)
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let cfg = ctx.config_as::<Config>()?;
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    socket.connect(cfg.registry).map_err(|e| e.to_string())?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut record = NodeRecord::new(cfg.id, cfg.incarnation);
    record.address = cfg.address;
    let inventory = Inventory {
        state: Arc::new(Mutex::new(State {
            view: None,
            mode: String::new(),
            first: 0,
            events: 0,
            wakeups: 0,
            polls: 0,
            pending: None,
        })),
        socket: Arc::new(socket),
        sequence: Arc::new(AtomicU64::new(0)),
        notice: Beacon {
            role: cfg.role,
            record,
        },
    };
    ctx.provide::<SourceControlService>(inventory.clone())?;
    ctx.provide::<NodeSourceService>(inventory)
}
