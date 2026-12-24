//! A real multithreaded SDK call chain. Synchronize the *outer* calls only.
//! Every nested call goes through the unmodified generated service proxy.
#![forbid(unsafe_code)]
use plugin_sdk::{
    host::{self, ChannelLimits, QueueLimits, Target},
    prelude::*,
};
use std::{num::NonZeroUsize, sync::Arc, time::Duration};
use tokio::{sync::Barrier, task::JoinSet};

const NAMES: [&str; 3] = ["first", "second", "third"];
const WIDTH: [usize; 3] = [500, 300, 200];
const N: usize = 1000;
const REPLICAS: usize = 4;

fn n(i: usize) -> NonZeroUsize {
    NonZeroUsize::new(i).unwrap()
}

#[service(key = "relay", version = "1.0")]
trait Relay {
    async fn send(&self, ctx: &Ctx<'_, Call>, id: usize, nested: bool) -> Result<(String, usize)>;
}
struct Peer {
    barrier: Arc<Barrier>,
    next: &'static str,
}
impl Relay for Peer {
    async fn send(&self, ctx: &Ctx<'_, Call>, id: usize, nested: bool) -> Result<(String, usize)> {
        if nested {
            return Ok((ctx.component().to_owned(), id));
        }
        self.barrier.wait().await;
        ctx.get_named::<RelayService>(self.next)?
            .unwrap()
            .send(id, true)
            .await
    }
}

async fn exercise() -> Result<()> {
    assert_eq!(WIDTH.iter().sum::<usize>(), N);
    let barrier = Arc::new(Barrier::new(N));
    let mut b = host::builder();
    for (index, name) in NAMES.into_iter().enumerate() {
        let next = NAMES[(index + 1) % NAMES.len()];
        let gate = barrier.clone();
        host::register(
            &mut b,
            Manifest::new(name)
                .provide_named::<RelayService>(name, 0)
                .uses_optional_named::<RelayService>(next, 0)
                .scheduling(Scheduling {
                    concurrency: Concurrency::Limited(n(WIDTH[index] / REPLICAS)),
                    replication: Replication::Stateless,
                    execution: Execution::Async,
                }),
            move |ctx| {
                let barrier = gate.clone();
                ctx.provide_factory::<RelayService>(Some(name), move |_| {
                    Ok(Peer {
                        barrier: barrier.clone(),
                        next,
                    }
                    .into())
                })
            },
        )?;
        b.service_channel(
            name,
            ChannelLimits::new(n(WIDTH[index]), QueueLimits::new(N, 64 * N)?)
                .with_replicas(n(REPLICAS), n(REPLICAS))?,
        );
    }
    let kernel = b.build();
    kernel.set_target("app", Target::from_ids(&NAMES))?;
    let endpoints =
        NAMES.map(|name| Arc::new(kernel.service_named::<RelayService>("app", name).unwrap()));
    for round in 1u64..=4 {
        let mut tasks = JoinSet::new();
        let mut first = 0;
        for (index, width) in WIDTH.into_iter().enumerate() {
            for id in first..first + width {
                let entry = endpoints[index].clone();
                tasks.spawn(async move {
                    (index, id, RelayService::bind(&entry).send(id, false).await)
                });
            }
            first += width;
        }
        let mut closed = 0;
        let mut seen = [false; N];
        while let Some(row) = tasks.join_next().await {
            let (index, id, result) = row?;
            assert!(!std::mem::replace(&mut seen[id], true));
            match result {
                Ok((owner, returned)) => {
                    assert_eq!(owner, NAMES[(index + 1) % NAMES.len()]);
                    assert_eq!(returned, id);
                }
                Err(error) => {
                    assert_eq!(
                        error.downcast_ref::<CallError>(),
                        Some(&CallError::Scheduling(ScheduleError::WouldDeadlock))
                    );
                    closed += 1;
                }
            }
        }
        assert!(seen.into_iter().all(|b| b));
        assert_eq!(closed, 1);
        let (mut rejected, mut admitted) = (0, 0);
        for (index, h) in endpoints.iter().enumerate() {
            let load = h.load()?.unwrap();
            assert_eq!((load.running, load.queued, load.queued_bytes), (0, 0, 0));
            assert_eq!(load.peak_running, WIDTH[index]);
            assert_eq!(load.ready_replicas, REPLICAS);
            rejected += load.rejected;
            admitted += load.admitted;
            let check = RelayService::bind(h).send(N, true).await?;
            assert_eq!(check, (NAMES[index].into(), N));
        }
        assert_eq!(rejected, round);
        // N outer + N-1 nested calls per wave, plus the previous recovery probes.
        assert_eq!(
            admitted,
            round * (2 * N - 1) as u64 + (round - 1) * NAMES.len() as u64
        );
        eprintln!(
            "round {round}: {} replies, {closed} would_deadlock, all three providers available",
            N - 1
        );
    }
    Ok(())
}
#[test]
fn three_providers_break_one_wait_then_reuse_every_slot() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(2)
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), exercise())
            .await
            .expect("cross-provider wait did not drain")
            .unwrap();
    });
}
