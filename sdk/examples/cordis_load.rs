//! Counterpart to sdk/cordis/examples/burst.mjs. A finite, trusted pipe
//! transport holds completions until all calls reach the receiving channel.
use plugin_sdk::{
    channel::{AdmissionService, Endpoint, Exchange, Identity, Parent, Remote, WireService},
    envelope::{Body, Envelope, Outcome},
    host::{self, ChannelLimits, QueueLimits, Target},
    prelude::*,
};
use std::{
    collections::BTreeMap,
    io::{BufRead, Read, Write},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Semaphore, oneshot};

const REQUESTS: usize = 1000;
#[service(key = "skills", version = "1.0", wire)]
trait Skills {
    async fn get(&self, query: String) -> Result<serde_json::Value>;
}

struct Store(Arc<Semaphore>);
impl Skills for Store {
    async fn get(&self, query: String) -> Result<serde_json::Value> {
        // A test barrier, not a limit: nobody can finish until the snapshot.
        self.0.acquire().await?.forget();
        Ok(serde_json::json!({"name":query, "content":query}))
    }
}

// For a JS provider, forward only admitted calls. The transport correlates
// replies. It has neither a work queue nor its own concurrency settings.
#[derive(Clone, Default)]
struct Pipe(Arc<Mutex<BTreeMap<String, oneshot::Sender<Envelope>>>>);

impl Exchange for Pipe {
    fn exchange<'a>(
        &'a self,
        frame: Envelope,
        _: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        Box::pin(async move {
            let Body::Request { request_id, .. } = &frame.body else {
                return Err("request expected".into());
            };
            let (tx, rx) = oneshot::channel();
            assert!(
                self.0
                    .lock()
                    .unwrap()
                    .insert(request_id.clone(), tx)
                    .is_none()
            );
            send(frame)?;
            Ok(rx.await?)
        })
    }
}

impl Pipe {
    // The finite test starts a single pipe reader only after sampling the
    // queue. Production transports read continuously and bound all buffers.
    fn replies(&self, total: usize) -> tokio::task::JoinHandle<Result<()>> {
        let pending = self.0.clone();
        tokio::task::spawn_blocking(move || {
            for _ in 0..total {
                let frame = Envelope::decode(&read()?)?;
                let Body::Response(
                    Outcome::Ok { request_id, .. } | Outcome::Error { request_id, .. },
                ) = &frame.body
                else {
                    return Err("response expected".into());
                };
                let tx = pending
                    .lock()
                    .unwrap()
                    .remove(request_id)
                    .ok_or("unknown response")?;
                tx.send(frame).map_err(|_| "orphan response")?;
            }
            Ok(())
        })
    }
}

fn read() -> Result<Vec<u8>> {
    let mut frame = Vec::new();
    let n = std::io::stdin()
        .lock()
        .take(65537)
        .read_until(b'\n', &mut frame)?;
    if n == 0 || n > 65536 || frame.last() != Some(&b'\n') {
        return Err("expected a frame <= 64 KiB".into());
    }
    Ok(frame)
}
fn send(frame: Envelope) -> Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(&frame.encode()?)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let (budget, wait) = match std::env::args().nth(1).as_deref() {
        Some("burst") => (16usize, 992usize),
        Some("overload" | "strict") => (4, 16),
        _ => return Err("expected burst, overload or strict".into()),
    };
    let mode = std::env::args().nth(2);
    let delegated = mode.as_deref() == Some("delegated");
    let native = delegated || mode.as_deref() == Some("local");
    let remote = native || mode.as_deref() == Some("js");
    let pipe = Pipe::default();
    let gate = Arc::new(Semaphore::new(0));
    let release = gate.clone();
    let mut b = host::builder();
    let strict = std::env::args().nth(1).as_deref() == Some("strict");
    if strict {
        b.service_backpressure(false);
    }
    b.service_channel(
        "store",
        ChannelLimits::new(
            NonZeroUsize::new(budget).unwrap(),
            QueueLimits::new(wait, 1 << 20).unwrap(),
        ),
    );
    let plugin = Manifest::new("store").scheduling(Scheduling {
        concurrency: Concurrency::Limited(NonZeroUsize::new(8).unwrap()),
        execution: Execution::Async,
        ..Scheduling::default()
    });
    let local = Identity::new("rust", "app", 1)?;
    let consumer = Identity::new("cordis", "app", 2)?;
    if native {
        // Both plugin endpoints are in the same Cordis realm. The provider
        // receives a one-use callback with the original parentRequestId.
        let (host, peer, transport) = (local.clone(), consumer.clone(), pipe.clone());
        host::register(&mut b, plugin.provide::<AdmissionService>(0), move |ctx| {
            ctx.provide::<AdmissionService>(Remote::<AdmissionService>::new(
                host.clone(),
                peer.clone(),
                transport.clone(),
            ))
        })?;
    } else if remote {
        let peer = Identity::new("js-store", "app", 3)?;
        let (host, transport) = (local.clone(), pipe.clone());
        host::register(&mut b, plugin.provide::<SkillsService>(0), move |ctx| {
            ctx.provide::<SkillsService>(Remote::<SkillsService>::new(
                host.clone(),
                peer.clone(),
                transport.clone(),
            ))
        })?;
    } else {
        host::register(&mut b, plugin.provide::<SkillsService>(0), move |ctx| {
            ctx.provide::<SkillsService>(Store(gate.clone()))
        })?;
    }
    let k = b.build();
    k.set_target("app", Target::from_ids(&["store"]))?;
    let relay = remote.then_some(pipe);
    if native {
        let mut endpoint = Endpoint::bind(
            k.service::<AdmissionService>("app").ok_or("no admission")?,
            local,
            consumer,
            &["run"],
        )?;
        if delegated {
            // The finite worker's final report includes the recovery probe.
            let grant = endpoint.delegate_local("skills", "1.0", &["get"])?;
            println!("{}", grant.grant());
            std::io::stdout().flush()?;
            let load = grant.drained(&read()?)?;
            let slots = budget.min(8);
            assert_eq!((load.peak_running, load.peak_queued), (slots, wait));
            let excess = REQUESTS - slots - wait;
            assert_eq!(load.rejected as usize, if strict { excess } else { 0 });
            assert_eq!(load.peak_backpressured, if strict { 0 } else { excess });
            assert_eq!(
                load.admitted as usize,
                REQUESTS - load.rejected as usize + 1
            );
            assert_eq!(load.expired + load.cancelled, 0);
            assert_eq!(endpoint.load()?.unwrap().admitted, load.admitted);
            endpoint.close().await;
        } else {
            exercise(endpoint, relay, release, budget, wait, strict).await?;
        }
    } else {
        let endpoint = Endpoint::bind(
            k.service::<SkillsService>("app").ok_or("no store")?,
            local,
            consumer,
            &["get"],
        )?;
        exercise(endpoint, relay, release, budget, wait, strict).await?;
    }
    k.set_target("app", Target::default())?;
    Ok(())
}

async fn exercise<S: WireService>(
    endpoint: Endpoint<S>,
    relay: Option<Pipe>,
    release: Arc<Semaphore>,
    budget: usize,
    wait: usize,
    strict: bool,
) -> Result<()> {
    let slots = budget.min(8);
    let endpoint = Arc::new(endpoint);
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..REQUESTS {
        let frame = read()?;
        let bound = endpoint.clone();
        calls.spawn(async move { bound.receive(&frame).await });
    }
    let peak = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let load = endpoint.load()?.ok_or("missing channel")?;
            if load.running + load.pending() + load.rejected as usize == REQUESTS {
                break Ok::<_, plugin_sdk::ComponentError>(load);
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert_eq!((peak.running, peak.queued), (slots, wait));
    let excess = REQUESTS - slots - wait;
    assert_eq!(peak.rejected as usize, if strict { excess } else { 0 });
    assert_eq!(peak.backpressured, if strict { 0 } else { excess });
    assert!(peak.queued_bytes > 0);
    let accepted = REQUESTS - peak.rejected as usize;
    let reader = relay.as_ref().map(|pipe| pipe.replies(accepted));
    release.add_permits(REQUESTS + 1);
    while let Some(frame) = calls.join_next().await {
        send(frame??)?;
    }
    if let Some(reader) = reader {
        reader.await??;
    }
    let end = endpoint.load()?.ok_or("missing channel")?;
    assert_eq!((end.peak_running, end.peak_queued), (slots, wait));
    assert_eq!((end.running, end.pending(), end.queued_bytes), (0, 0, 0));
    let probe = read()?;
    let reader = relay.as_ref().map(|pipe| pipe.replies(1));
    send(endpoint.receive(&probe).await?)?;
    if let Some(reader) = reader {
        reader.await??;
    }
    if let Some(pipe) = relay {
        assert!(pipe.0.lock().unwrap().is_empty());
    }
    endpoint.close().await;
    eprintln!(
        "budget={budget} plugin=8 running={} queued={} waiting={} rejected={} residual=0",
        peak.running, peak.queued, peak.backpressured, peak.rejected
    );
    Ok(())
}
