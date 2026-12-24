use aios_bridge::{Connection, Limits, Node, NodeBuilder, Result};
use plugin_sdk::{
    channel::RemoteError,
    host::{self, QueueLimits, ServiceSchedule, Target},
    prelude::*,
};
use std::{num::NonZeroUsize, sync::Arc, time::Duration};
use tokio::{sync::Semaphore, task::JoinSet, time::timeout};

#[service(key = "work", version = "1.0", wire)]
trait Work {
    async fn invoke(&self, ctx: &Ctx<'_, Call>, id: u32) -> Result<u32>;
    async fn wait(&self, ctx: &Ctx<'_, Call>) -> Result<()>;
    async fn large(&self, id: usize) -> Result<String>;
}
struct Worker(Arc<Semaphore>);
impl Work for Worker {
    async fn invoke(&self, _: &Ctx<'_, Call>, id: u32) -> Result<u32> {
        self.0.acquire().await?.forget();
        Ok(id)
    }
    async fn wait(&self, c: &Ctx<'_, Call>) -> Result<()> {
        std::future::poll_fn(|_| {
            if c.cancelled() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        Ok(())
    }
    async fn large(&self, id: usize) -> Result<String> {
        Ok("x".repeat(id))
    }
}
async fn pair(
    width: usize,
    queue: usize,
    limit: Limits,
    strict: bool,
) -> Result<(Node, Node, Connection, Connection, Arc<Semaphore>)> {
    let gate = Arc::new(Semaphore::new(0));
    let mut a = NodeBuilder::new("A", "a");
    let mut b = NodeBuilder::new("B", "b");
    b.limits(limit);
    if strict {
        b.kernel().service_backpressure(false);
    }
    a.peer("B").import::<WorkService>("proxy")?;
    b.peer("A").export::<WorkService>()?;
    let policy = ServiceSchedule::new(
        Concurrency::Unlimited,
        Replication::Singleton,
        NonZeroUsize::MIN,
        NonZeroUsize::new(width).unwrap(),
        QueueLimits::new(queue, 1 << 20)?,
    )?;
    let copy = gate.clone();
    host::register(
        b.kernel(),
        Manifest::new("handler")
            .provide::<WorkService>(0)
            .scheduled(policy),
        move |ctx| ctx.provide::<WorkService>(Worker(copy.clone())),
    )?;
    let a = a.start(Target::default()).await?;
    let b = b.start(Target::from_ids(&["handler"])).await?;
    #[cfg(unix)]
    let (x, y) = {
        let (r, w) = tokio::net::UnixStream::pair()?;
        let uid = r.peer_cred()?.uid();
        tokio::try_join!(a.attach_local("B", r, uid), b.attach_local("A", w, uid))?
    };
    #[cfg(not(unix))]
    let (x, y) = {
        let (r, w) = tokio::io::duplex(4096);
        tokio::try_join!(
            a.attach_authenticated("B", r),
            b.attach_authenticated("A", w)
        )?
    };
    tokio::try_join!(x.ready(), y.ready())?;
    Ok((a, b, x, y, gate))
}

async fn until(mut check: impl FnMut() -> bool) {
    timeout(Duration::from_secs(12), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(1)).await
        }
    })
    .await
    .expect("condition did not converge");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thousand_inflight_calls_obey_provider_admission_and_recover_after_overload() -> Result<()>
{
    for strict in [false, true] {
        timeout(Duration::from_secs(20), saturation(strict)).await??;
    }
    Ok(())
}

async fn saturation(strict: bool) -> Result<()> {
    let (a, b, x, y, gate) = pair(4, 996, Limits::default(), strict).await?;
    let h = b.kernel().service::<WorkService>("b").unwrap();
    let proxy = Arc::new(a.kernel().service::<WorkService>("a").unwrap());
    let mut tasks = JoinSet::new();
    for id in 0..1000 {
        let proxy = proxy.clone();
        tasks.spawn(async move {
            let result = WorkService::bind(&proxy).invoke(id).await?;
            assert_eq!(result, id, "reply routed to the wrong caller");
            Result::<()>::Ok(())
        });
    }
    until(|| h.load().unwrap().unwrap().queued == 996).await;
    let stats = h.load()?.unwrap();
    assert_eq!((stats.running, stats.queued), (4, 996));
    assert_eq!(a.link_load("B")?.unwrap().outgoing, 1000);
    assert_eq!(b.link_load("A")?.unwrap().incoming, 1000);
    // The transport still has capacity, but the provider has no buffer
    // credits left. A managed async invocation must keep the same request.
    let extra = if strict {
        let failure = WorkService::bind(&proxy).invoke(1001).await.unwrap_err();
        let remote = failure
            .downcast_ref::<RemoteError>()
            .expect("provider error");
        assert_eq!(remote.0.started, Some(false));
        assert_eq!(remote.0.code, "queue_full");
        0
    } else {
        let p = proxy.clone();
        tasks.spawn(async move {
            assert_eq!(WorkService::bind(&p).invoke(1001).await?, 1001);
            Ok(())
        });
        until(|| h.load().unwrap().unwrap().backpressured == 1).await;
        let load = h.load()?.unwrap();
        assert_eq!((load.running, load.queued, load.rejected), (4, 996, 0));
        assert_eq!(load.queued_bytes, stats.queued_bytes);
        1
    };
    gate.add_permits(1001 + extra);
    while let Some(done) = tasks.join_next().await {
        done??
    }
    assert_eq!(WorkService::bind(&proxy).invoke(1002).await?, 1002);
    let stats = h.load()?.unwrap();
    assert_eq!(
        (stats.running, stats.pending(), stats.queued_bytes),
        (0, 0, 0)
    );
    assert_eq!((stats.peak_queued, stats.peak_backpressured), (996, extra));
    assert_eq!(
        (stats.peak_running, stats.admitted, stats.rejected),
        (4, 1001 + extra as u64, u64::from(strict))
    );
    until(|| {
        [
            a.link_load("B").unwrap().unwrap(),
            b.link_load("A").unwrap().unwrap(),
        ]
        .iter()
        .all(|load| load.incoming + load.outgoing + load.inbound_bytes + load.outbound_bytes == 0)
    })
    .await;
    eprintln!(
        "strict={strict}, 1001 calls, {} running, {} queued, {} waiting to send, {} rejected, {} matching replies, 1 recovery call, zero remaining charges",
        stats.peak_running,
        stats.peak_queued,
        stats.peak_backpressured,
        stats.rejected,
        1000 + extra
    );
    x.close().await?;
    y.wait().await?;
    Ok(())
}

#[tokio::test]
async fn dropping_both_a_queued_future_and_an_active_future_releases_the_right_permits()
-> Result<()> {
    let (a, b, _x, _y, gate) = pair(1, 1, Limits::default(), false).await?;
    let h = b.kernel().service::<WorkService>("b").unwrap();
    let p = a.kernel().service::<WorkService>("a").unwrap();
    let init = a.clone();
    let run = tokio::spawn(async move {
        let service = init.kernel().service::<WorkService>("a").unwrap();
        WorkService::bind(&service).wait().await
    });
    until(|| h.load().unwrap().unwrap().running == 1).await;
    let next = a.clone();
    let queued = tokio::spawn(async move {
        let service = next.kernel().service::<WorkService>("a").unwrap();
        WorkService::bind(&service).invoke(2).await
    });
    until(|| h.load().unwrap().unwrap().queued == 1).await;
    let sender = a.clone();
    let suspended = tokio::spawn(async move {
        let service = sender.kernel().service::<WorkService>("a").unwrap();
        WorkService::bind(&service).invoke(4).await
    });
    until(|| h.load().unwrap().unwrap().backpressured == 1).await;
    suspended.abort();
    assert!(suspended.await.unwrap_err().is_cancelled());
    until(|| h.load().unwrap().unwrap().backpressured == 0).await;
    assert_eq!(h.load()?.unwrap().queued, 1);
    queued.abort();
    assert!(queued.await.unwrap_err().is_cancelled());
    until(|| h.load().unwrap().unwrap().queued == 0).await;
    assert_eq!(h.load()?.unwrap().running, 1);
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    until(|| h.load().unwrap().unwrap().running == 0).await;
    gate.add_permits(1);
    assert_eq!(WorkService::bind(&p).invoke(3).await?, 3);
    assert!(a.status("B")?.ready);
    Ok(())
}

#[tokio::test]
async fn bounded_input_and_oversized_results_never_break_the_next_request() -> Result<()> {
    let limits = Limits {
        max_frame: 1024,
        buffered_bytes: 2048,
        pending: 1,
        ..Limits::default()
    };
    let (a, b, _x, _y, gate) = pair(1, 2, limits, false).await?;
    let h = b.kernel().service::<WorkService>("b").unwrap();
    let p = a.kernel().service::<WorkService>("a").unwrap();
    let call = a.clone();
    let first = tokio::spawn(async move {
        let service = call.kernel().service::<WorkService>("a").unwrap();
        WorkService::bind(&service).invoke(7).await
    });
    until(|| h.load().unwrap().unwrap().running == 1).await;
    let client = WorkService::bind(&p);
    let busy = client.invoke(8).await.unwrap_err();
    assert_eq!(
        busy.downcast_ref::<RemoteError>().unwrap().0.started,
        Some(false)
    );
    gate.add_permits(1);
    assert_eq!(first.await??, 7);
    let large = client.large(2000).await.unwrap_err();
    let failure = large.downcast_ref::<RemoteError>().unwrap();
    assert_eq!(failure.0.code, "result_too_large");
    assert_eq!(failure.0.started, None);
    assert_eq!(client.large(4).await?, "xxxx");
    Ok(())
}
