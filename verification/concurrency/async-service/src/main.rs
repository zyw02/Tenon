//! A native async plugin reading a unique record over a real socket.
//! The workload and Tokio runtime are identical in both hosts. Only the
//! place enforcing the in-flight limit changes. No Agent loop in this test.
#![forbid(unsafe_code)]

use aios_kernel::{KernelBuilder, Manifest, Service, ServiceId};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Barrier;

struct Client;
impl Service for Client {
    const ID: ServiceId = ServiceId {
        name: "reader",
        major: 1,
    };
    type Api = ();
}

struct Lookup;
impl Service for Lookup {
    const ID: ServiceId = ServiceId {
        name: "lookup",
        major: 1,
    };
    type Api = Arc<Backend>;
}

struct Backend {
    address: SocketAddr,
    active: AtomicUsize,
    peak: AtomicUsize,
}

impl Backend {
    async fn lookup(&self, id: u64) -> u64 {
        self.peak
            .fetch_max(self.active.fetch_add(1, SeqCst) + 1, SeqCst);
        let mut socket = TcpStream::connect(self.address).await.unwrap();
        socket.write_u64(id).await.unwrap();
        let response = socket.read_u64().await.unwrap();
        self.active.fetch_sub(1, SeqCst);
        response
    }
}

fn field(name: &str) -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|s| s.strip_prefix(name))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

async fn run(n: usize, limit: usize, address: SocketAddr) {
    let mut builder = KernelBuilder::new();
    let backend = Arc::new(Backend {
        address,
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    let instance = backend.clone();
    let provider = Manifest::new("backend").provides::<Lookup>(0);
    #[cfg(feature = "scheduled")]
    let provider = {
        use aios_kernel::{Concurrency, QueueLimits, Replication, ServiceSchedule};
        let width = limit.try_into().unwrap();
        provider.scheduled(
            ServiceSchedule::new(
                Concurrency::Limited(width),
                Replication::Singleton,
                std::num::NonZeroUsize::MIN,
                width,
                QueueLimits::new(n, 8 * n).unwrap(),
            )
            .unwrap(),
        )
    };
    builder
        .register(provider, move |ctx| {
            ctx.publish::<Lookup>(Box::new(instance.clone()))
        })
        .unwrap();
    builder
        .register(
            Manifest::new("client")
                .provides::<Client>(0)
                .requires::<Lookup>(0),
            |ctx| ctx.publish::<Client>(Box::new(())),
        )
        .unwrap();
    let kernel = builder.build();
    kernel
        .commit(kernel.prepare("app", &["backend", "client"]).unwrap())
        .unwrap();
    let client = Arc::new(kernel.service::<Client>("app").unwrap());
    let idle = json!({"threads":field("Threads:")});
    let ready = Arc::new(Barrier::new(n + 1));
    let (go, start) = tokio::sync::watch::channel(None::<Instant>);
    #[cfg(not(feature = "scheduled"))]
    let caller = Arc::new(tokio::sync::Semaphore::new(limit));
    let mut tasks = vec![];
    for id in 0..n as u64 {
        let (handle, ready, mut start) = (client.clone(), ready.clone(), start.clone());
        #[cfg(not(feature = "scheduled"))]
        let caller = caller.clone();
        tasks.push(tokio::spawn(async move {
            ready.wait().await;
            start.changed().await.unwrap();
            let t0 = (*start.borrow()).unwrap();
            #[cfg(not(feature = "scheduled"))]
            let _permit = caller.acquire().await.unwrap();
            let answer = handle
                .call_async(move |_, ctx| {
                    Box::pin(async move {
                        #[cfg(feature = "scheduled")]
                        let ctx = ctx.with_payload_bytes(8);
                        ctx.with_dependency_async::<Lookup, _>(move |service, _| {
                            Box::pin(async move { service.lookup(id).await })
                        })
                        .await
                        .unwrap()
                    })
                })
                .await
                .unwrap();
            assert_eq!(answer, 100000 + id);
            (id, t0.elapsed().as_micros() as u64)
        }));
    }
    ready.wait().await;
    go.send(Some(Instant::now())).unwrap();
    let mut samples = vec![];
    for task in tasks {
        samples.push(task.await.unwrap());
    }
    assert_eq!(backend.active.load(SeqCst), 0);
    let peak = backend.peak.load(SeqCst);
    assert!(0 < peak && peak <= limit);
    #[cfg(feature = "scheduled")]
    let queued = {
        let load = kernel
            .service::<Lookup>("app")
            .unwrap()
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(load.ready_replicas, 1);
        assert_eq!(load.admitted, n as u64);
        assert_eq!(
            load.draining_replicas + load.running + load.queued + load.queued_bytes,
            0
        );
        assert_eq!(load.rejected, 0);
        assert!(load.peak_running <= limit);
        Some(load.peak_queued)
    };
    #[cfg(not(feature = "scheduled"))]
    let queued = None::<usize>;
    let after = json!({"hwm":field("VmHWM:")});
    println!(
        "{}",
        json!({"n":n, "limit":limit, "peak":peak, "queued":queued,
                         "samples":samples, "idle":idle, "after":after})
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    assert_eq!(args.next().as_deref(), Some("io"));
    let n = args.next().unwrap().parse().unwrap();
    let limit = args.next().unwrap().parse().unwrap();
    let addr: SocketAddr = args.next().unwrap().parse().unwrap();
    assert!((1..=4096).contains(&n) && (1..=n).contains(&limit) && addr.ip().is_loopback());
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run(n, limit, addr))
}
