//! Closed clients immediately submit another request after the previous
//! response. No timers or artificial pauses between requests.
use super::*;
use host::ServiceHandle;

const WARMUP: usize = 4;
const REQUESTS: usize = 64_000;

pub(super) async fn run(
    mode: &str,
    clients: usize,
    handles: &[Arc<ServiceHandle<QueryService>>; 2],
    store: &ServiceHandle<DocumentsService>,
    hits: &[Count],
    limit: usize,
) -> Result<()> {
    assert!(REQUESTS.is_multiple_of(clients));
    let repeats = REQUESTS / clients;
    let keyed = mode == "keyed";
    let mut jobs = JoinSet::new();
    let ready = Arc::new(Semaphore::new(0));
    let (signal, rx) = watch::channel(None::<Instant>);
    let mut keys = Vec::new();
    for client in 0..clients {
        let plugin = client % 2;
        let handle = handles[plugin].clone();
        let mut options = CallOptions::default();
        if keyed {
            keys.push(store.open_route()?);
            options = options.with_route(keys.last().unwrap());
        }
        let ready = ready.clone();
        let mut rx = rx.clone();
        jobs.spawn(async move {
            let front = QueryService::bind_with(&handle, options);
            let mut owner = None;
            let mut samples = Vec::with_capacity(repeats);
            let mut epoch = None;
            for i in 0..WARMUP + repeats {
                if i == WARMUP {
                    ready.add_permits(1);
                    epoch = *rx.wait_for(Option::is_some).await.unwrap();
                }
                let id = client + i * clients;
                let start = Instant::now();
                let values = front.run(id).await.unwrap();
                if epoch.is_some() {
                    samples.push(start.elapsed().as_nanos());
                }
                assert_eq!(values.len(), 4);
                for (index, (slot, text)) in values.iter().enumerate() {
                    assert_eq!(*text, expected(id, index, plugin == 0));
                    if keyed {
                        assert_eq!(*owner.get_or_insert(*slot), *slot);
                    }
                }
            }
            (plugin, samples, epoch.unwrap().elapsed().as_nanos())
        });
    }
    ready.acquire_many(clients as u32).await?.forget();
    let before = store.load()?.unwrap();
    assert_eq!(
        (before.running, before.queued, before.queued_bytes),
        (0, 0, 0)
    );
    assert_eq!(before.admitted as usize, clients * WARMUP * 4);
    for counter in hits {
        counter.0.store(0, Relaxed);
    }
    let cpu = cpu_ns();
    signal.send_replace(Some(Instant::now()));
    let mut last = 0;
    let mut times = [Vec::new(), Vec::new()];
    while let Some(job) = jobs.join_next().await {
        let (plugin, mut samples, ended) = job?;
        last = last.max(ended);
        times[plugin].append(&mut samples);
    }
    let cpu = cpu_ns().saturating_sub(cpu);
    let peak = rss("VmHWM:");
    let load = store.load()?.unwrap();
    let counts = hits.iter().map(|h| h.0.load(Relaxed)).collect::<Vec<_>>();
    assert_eq!(counts.iter().sum::<usize>(), REQUESTS * 4);
    assert_eq!(load.admitted - before.admitted, (REQUESTS * 4) as u64);
    assert_eq!(
        (load.running, load.queued, load.queued_bytes, load.rejected),
        (0, 0, 0, 0)
    );
    assert!(load.peak_running <= limit);
    for h in handles {
        let l = h.load()?.unwrap();
        assert_eq!((l.running, l.queued, l.queued_bytes), (0, 0, 0));
    }
    let mut all = Vec::with_capacity(REQUESTS);
    for group in &mut times {
        group.sort_unstable();
        all.extend_from_slice(group);
    }
    all.sort_unstable();
    assert_eq!(all.len(), REQUESTS);
    println!(
        "{}",
        json!({
            "mode":mode,"clients":clients,"warmup_per_client":WARMUP,"ok":all.len(),
            "calls":counts.iter().sum::<usize>(),"workers":WORKERS,"blocking_limit":BLOCKING,
            "replicas":hits.len(),"slots":limit,"peak_running":load.peak_running,"peak_queued":load.peak_queued,
            "hits":counts,"remaining":load.running+load.queued,"wall_ns":last,"cpu_ns":cpu,
            "requests_per_second":REQUESTS as f64 *1e9 /last as f64,
            "p50_ns":percentile(&all,50),"p95_ns":percentile(&all,95),"p99_ns":percentile(&all,99),
            "titles_p95_ns":percentile(&times[0],95),"search_p95_ns":percentile(&times[1],95),
            "peak_rss_kib":peak,
        })
    );
    Ok(())
}
