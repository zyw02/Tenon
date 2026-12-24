#![cfg(all(feature = "agent", feature = "shared-runtime"))]
#![recursion_limit = "256"]
//! Identical plugin image and caller pool for both owner models. This exercises
//! the RPC handoff and service channels, not an Agent or a remote model.
mod support;
use aios_kernel::{ChannelLimits, ComponentSelection, KernelBuilder, QueueLimits, Target};
use plugin_dylib_host::{After, Host, Request, Tool};
use std::{num::NonZeroUsize, sync::Arc, time::Instant};
use support::*;
use tokio::{sync::Barrier, task::JoinSet};

const PLUGINS: usize = 32;
const CALLS: usize = 1024;

#[test]
fn concurrent_calls_and_hooks_keep_their_instance_and_reply() {
    let lab = Lab::new();
    let file = lab.build("echo.rs", "r1");
    let lanes = std::env::var("AIOS_DYLIB_LANES")
        .map(|v| v.parse::<usize>().unwrap())
        .unwrap_or(2);
    let rounds = std::env::var("AIOS_DYLIB_BURSTS")
        .map(|v| v.parse::<usize>().unwrap())
        .unwrap_or(1);
    assert!(rounds > 0);
    let mut host = Host::new(BUDGET, 2, WAIT).unwrap();
    if let Some(width) = NonZeroUsize::new(lanes) {
        host = host.with_shared_runtime(width);
    }
    let mut b = KernelBuilder::with_service_channels();
    let ids: [&'static str; PLUGINS] =
        std::array::from_fn(|i| &*Box::leak(format!("tool-{i}").into_boxed_str()));
    let items: Vec<_> = ids
        .iter()
        .map(|&id| {
            host.register(&mut b, id, true).unwrap();
            b.service_channel(
                id,
                ChannelLimits::new(
                    NonZeroUsize::MIN,
                    QueueLimits::new(CALLS, 1024 * 1024).unwrap(),
                ),
            );
            let mut image = artifact(&file, &format!("{id}/"));
            if lanes > 0 {
                // SAFETY: echo.rs has no blocking calls, private jobs or TLS.
                image = unsafe { image.allow_shared() };
            }
            ComponentSelection::configured_value(id, image)
        })
        .collect();
    let k = b.build();
    k.set_target(SCOPE, Target::new(&items)).unwrap();
    let io = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_time()
        .build()
        .unwrap();
    let mut latencies = Vec::with_capacity(CALLS * rounds);
    io.block_on(async {
        for epoch in 0..rounds {
            let barrier = Arc::new(Barrier::new(CALLS + 1));
            let start = Arc::new(std::sync::OnceLock::<Instant>::new());
            let ready = Arc::new(Barrier::new(CALLS + 1));
            let mut results = JoinSet::new();
            for index in 0..CALLS {
                let id = ids[index % PLUGINS];
                let tool = k.service_named::<Tool>(SCOPE, id).unwrap();
                let hook = k.service_named::<After>(SCOPE, id).unwrap();
                let ready = ready.clone();
                let barrier = barrier.clone();
                let start = start.clone();
                results.spawn(async move {
                    let key = format!("{epoch}-{index}");
                    let request = Request {
                        text: key.clone(),
                        call_id: key.clone(),
                    };
                    ready.wait().await;
                    barrier.wait().await;
                    let answer = tool
                        .call_async(move |t, _| Box::pin(t.call_async(request)))
                        .await
                        .unwrap()
                        .unwrap();
                    let reply = hook
                        .call_async(move |h, _| Box::pin(h.after_async(answer)))
                        .await
                        .unwrap()
                        .unwrap();
                    let elapsed = start.get().unwrap().elapsed().as_micros();
                    assert_eq!(reply.call_id, key);
                    assert_eq!(reply.text, format!("{id}/r1:{key}/r1"));
                    elapsed
                });
            }
            ready.wait().await;
            start.set(Instant::now()).unwrap();
            barrier.wait().await;
            tokio::time::timeout(WAIT, async {
                while let Some(result) = results.join_next().await {
                    latencies.push(result.unwrap());
                }
            })
            .await
            .unwrap();
        }
    });
    assert_eq!(latencies.len(), CALLS * rounds);
    for id in ids {
        let load = k
            .service_named::<Tool>(SCOPE, id)
            .unwrap()
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(load.peak_running, 1);
        assert_eq!(load.admitted as usize, rounds * 2 * CALLS / PLUGINS);
        assert_eq!((load.running, load.queued, load.rejected), (0, 0, 0));
    }
    latencies.sort_unstable();
    let p = |q: usize| latencies[(latencies.len() * q).div_ceil(100) - 1];
    println!(
        "owners={lanes} instances={PLUGINS} calls_per_wave={CALLS} waves={rounds} p50_us={} p95_us={} p99_us={} max_us={}",
        p(50),
        p(95),
        p(99),
        p(100)
    );
    unload(&k, &host);
    assert_eq!(host.report().unmapped, PLUGINS as u64);
}
