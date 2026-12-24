//! Test-only loopback transport for the public SDK. The service, all Agent
//! Loops and both plugins live in DSH. No user arguments cross this boundary.
use plugin_sdk::{
    channel::{AdmissionService, Endpoint, Exchange, Identity, Parent, Remote},
    envelope::{Body, Envelope, Outcome},
    host::{self, ChannelLimits, QueueLimits, Target},
    prelude::*,
};
use std::{
    collections::BTreeMap,
    io::{self, BufRead, Read, Write},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};

fn send(message: Envelope) -> Result<()> {
    let mut writer = io::stdout().lock();
    writer.write_all(&message.encode()?)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
#[derive(Clone, Default)]
struct Pipe(Arc<Mutex<BTreeMap<String, oneshot::Sender<Envelope>>>>);
impl Exchange for Pipe {
    fn exchange<'a>(
        &'a self,
        request: Envelope,
        _: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        Box::pin(async move {
            let Body::Request {
                request_id,
                parent_request_id: Some(_),
                ..
            } = &request.body
            else {
                return Err("no matching parent".into());
            };
            let (tx, rx) = oneshot::channel();
            assert!(
                self.0
                    .lock()
                    .unwrap()
                    .insert(request_id.clone(), tx)
                    .is_none()
            );
            send(request)?;
            Ok(rx.await?)
        })
    }
    fn cancel(&self, message: Envelope) {
        let _ = send(message);
    }
}
fn read(tx: mpsc::Sender<Vec<u8>>) -> Result<()> {
    let input = io::stdin();
    let mut locked = input.lock();
    loop {
        let mut buf = Vec::new();
        let n = (&mut locked).take(4097).read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Ok(());
        }
        if n > 4096 || buf.last() != Some(&b'\n') {
            return Err("oversized control frame".into());
        }
        tx.blocking_send(buf)?;
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut builder = host::builder();
    // The negative capacity control withholds the first callbacks until
    // an exact number of queue_full replies arrive. Opt in explicitly.
    let strict = std::env::args().any(|arg| arg == "--strict-capacity");
    let automatic = std::env::args().any(|arg| arg == "--auto");
    assert!(!(automatic && strict));
    #[cfg(feature = "sender-wait")]
    if strict {
        builder.service_backpressure(false);
    }
    // The automatic arm must work with no declaration on the async
    // adapter and no product budget. Keep the fixed control unchanged.
    let provider = Manifest::new("skills").provide::<AdmissionService>(0);
    let provider = if automatic {
        provider
    } else {
        builder.service_channel(
            "skills",
            ChannelLimits::new(
                NonZeroUsize::new(16).unwrap(),
                QueueLimits::new(1024, 1 << 20)?,
            ),
        );
        provider.scheduling(Scheduling {
            concurrency: Concurrency::Limited(NonZeroUsize::new(8).unwrap()),
            execution: Execution::Async,
            ..Default::default()
        })
    };
    let concurrency = provider
        .scheduling_declaration()
        .ok_or("missing admission policy")?
        .concurrency;
    if automatic {
        assert_eq!(concurrency, Concurrency::Unlimited);
    }
    let local = Identity::new("kernel", "app", 1)?;
    let peer = Identity::new("dsh", "app", 1)?;
    let pipe = Pipe::default();
    let (active, client, wire) = (local.clone(), peer.clone(), pipe.clone());
    host::register(&mut builder, provider, move |c| {
        c.provide::<AdmissionService>(Remote::<AdmissionService>::new(
            active.clone(),
            client.clone(),
            wire.clone(),
        ))
    })?;
    let kernel = builder.build();
    kernel.set_target("app", Target::from_ids(&["skills"]))?;
    let endpoint = Endpoint::bind(
        kernel
            .service::<AdmissionService>("app")
            .ok_or("no service")?,
        local,
        peer,
        &["run"],
    )?;
    let mut tasks = JoinSet::new();
    // Bounded pipe reader only. All dispatch and call budgets belong to SDK.
    let (tx, mut rx) = mpsc::channel(32);
    let reader = tokio::task::spawn_blocking(move || read(tx));
    #[cfg(feature = "local-channel")]
    let mut endpoint = endpoint;
    #[cfg(feature = "local-channel")]
    if std::env::args().nth(1).as_deref() == Some("--local") {
        let mut grant = endpoint.delegate_local("skills", "1.0", &["list", "snapshot", "get"])?;
        println!("{}", grant.grant());
        io::stdout().flush()?;
        let receipt = tokio::select! {
            data = rx.recv() => data,
            _ = grant.revoked() => {
                println!(r#"{{"kind":"local-revoke"}}"#);
                io::stdout().flush()?;
                rx.recv().await
            }
        }
        .ok_or("worker stopped before drain")?;
        grant.drained(&receipt)?;
        assert!(rx.recv().await.is_none());
    }
    let endpoint = Arc::new(endpoint);
    while let Some(line) = rx.recv().await {
        #[cfg(feature = "decoded-ingress")]
        let frame = plugin_sdk::envelope::ReceivedEnvelope::decode(&line)?;
        #[cfg(feature = "decoded-ingress")]
        let message = frame.message();
        #[cfg(not(feature = "decoded-ingress"))]
        let frame = Envelope::decode(&line)?;
        #[cfg(not(feature = "decoded-ingress"))]
        let message = &frame;
        match &message.body {
            Body::Response(Outcome::Ok { request_id, .. } | Outcome::Error { request_id, .. }) => {
                let tx = pipe
                    .0
                    .lock()
                    .unwrap()
                    .remove(request_id)
                    .ok_or("orphan reply")?;
                #[cfg(feature = "decoded-ingress")]
                let frame = frame.into_message();
                tx.send(frame).map_err(|_| "abandoned callback")?;
            }
            Body::Request { payload, .. } => {
                if !matches!(payload.as_str(),Some(v) if v.len()==36) {
                    return Err("expected an opaque ticket only".into());
                }
                let gate = endpoint.clone();
                #[cfg(feature = "decoded-ingress")]
                tasks.spawn(
                    async move { send(gate.receive_decoded(frame, Default::default()).await?) },
                );
                #[cfg(not(feature = "decoded-ingress"))]
                tasks.spawn(async move { send(gate.receive(&line).await?) });
            }
            Body::Cancel { .. } => {
                #[cfg(feature = "decoded-ingress")]
                endpoint.cancel_decoded(frame)?;
                #[cfg(not(feature = "decoded-ingress"))]
                endpoint.cancel(&line)?;
            }
            _ => return Err("unexpected message".into()),
        }
        while let Some(result) = tasks.try_join_next() {
            result??;
        }
    }
    reader.await??;
    // Fail any unrelated requests rather than hanging on transport loss.
    pipe.0.lock().unwrap().clear();
    endpoint.shutdown();
    while let Some(result) = tasks.join_next().await {
        result??;
    }
    endpoint.close().await;
    let load = endpoint.load()?.ok_or("missing counters")?;
    assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
    if let Concurrency::Limited(cap) = concurrency {
        assert!(load.peak_running <= cap.get());
    }
    #[cfg(feature = "sender-wait")]
    {
        assert_eq!((load.backpressured, load.waiting_for_quota), (0, 0));
        if automatic {
            assert_eq!(
                load.concurrency_limit,
                std::thread::available_parallelism()?.get()
            );
            assert_eq!((load.peak_queued, load.peak_queued_bytes), (0, 0));
        }
    }
    let counters = serde_json::json!({"admitted":load.admitted,"peak":load.peak_running,"peakQueued":load.peak_queued,
        "rejected":load.rejected,"expired":load.expired,"cancelled":load.cancelled,
        "running":load.running,"queued":load.queued,"queuedBytes":load.queued_bytes});
    #[cfg(feature = "sender-wait")]
    let counters = if automatic {
        let mut auto = counters;
        auto["base"] = serde_json::json!(load.concurrency_limit);
        auto["peakBackpressured"] = serde_json::json!(load.peak_backpressured);
        auto
    } else {
        counters
    };
    eprintln!("{counters}");
    kernel.set_target("app", Target::default())?;
    Ok(())
}
