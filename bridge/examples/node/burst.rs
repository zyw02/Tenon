//! Optional acceptance workload. Hold all callbacks before returning any
//! answer, then check every id. This measures occupancy, not throughput.
use super::*;
use plugin_sdk::host::{QueueLimits, ServiceSchedule};
use std::{num::NonZeroUsize, sync::Arc};
use tokio::{sync::Semaphore, task::JoinSet};

const N: usize = 1000;
const FIRST: u64 = 100_000;
static RELEASE: Semaphore = Semaphore::const_new(0);
static ARRIVED: Semaphore = Semaphore::const_new(0);

fn enabled() -> bool {
    std::env::var_os("AIOS_BRIDGE_BURST").is_some()
}

pub fn manifest(m: Manifest) -> Result<Manifest> {
    if !enabled() {
        return Ok(m);
    }
    Ok(m.scheduled(ServiceSchedule::new(
        Concurrency::Unlimited,
        Replication::Singleton,
        NonZeroUsize::MIN,
        NonZeroUsize::new(1024).unwrap(),
        QueueLimits::NONE,
    )?))
}

pub async fn rendezvous(id: u64) -> Result<()> {
    if id >= FIRST && enabled() {
        ARRIVED.add_permits(1);
        RELEASE.acquire().await?.forget();
    }
    Ok(())
}

pub async fn check(node: &Node) -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let handle = Arc::new(
        node.kernel()
            .service::<ReportService>(node.scope())
            .ok_or("missing report")?,
    );
    let mut calls = JoinSet::new();
    for seq in 0..N {
        let handle = handle.clone();
        calls.spawn(async move {
            let id = FIRST + seq as u64;
            let text = ReportService::bind(&handle).read(id).await?;
            assert_eq!(text, format!("green/item-{id}"));
            Result::<()>::Ok(())
        });
    }
    tokio::select! {
        permit = ARRIVED.acquire_many(N as u32) => permit?.forget(),
        early = calls.join_next() => return Err(format!("request finished before all callbacks arrived: {early:?}").into()),
        _ = tokio::time::sleep(Duration::from_secs(25)) => return Err(format!("incomplete callback set: {:?}",node.link_load("edge")?).into()),
    }
    let peak = node.link_load("edge")?.ok_or("disconnected")?;
    assert_eq!((peak.outgoing, peak.incoming), (N, N));
    RELEASE.add_permits(N);
    while let Some(job) = calls.join_next().await {
        job??
    }
    println!(
        "PASS duplex: {} outstanding requests, {} live callbacks, {N} matched responses",
        peak.outgoing, peak.incoming
    );
    Ok(())
}
