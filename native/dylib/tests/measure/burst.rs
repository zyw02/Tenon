//! Same fixture, channel limits, queue and worker count for both builds.
//! Run explicitly in release mode. Results are diagnostic, never test thresholds.
use super::*;
use tokio::sync::watch;

fn cpu_us() -> u64 {
    let mut ru = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes all fields on success.
    let ru = unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr()), 0);
        ru.assume_init()
    };
    let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    micros(ru.ru_utime) + micros(ru.ru_stime)
}

fn memory(key: &str) -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| {
            line.strip_prefix(key)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "explicit measurement, use release mode without other load"]
async fn simultaneous_requests() {
    let lab = Lab::new();
    let file = image(&lab, "concurrency", None);
    let read = |key: &str, default: usize| {
        std::env::var(key)
            .ok()
            .map(|x| x.parse().unwrap())
            .unwrap_or(default)
    };
    let count = read("AIOS_REQUESTS", 1000);
    let limit = read("AIOS_ADMITTED", 8);
    let rounds = read("AIOS_ROUNDS", 5);
    let ready = read("AIOS_READY", 0) != 0;
    assert!(count > 0 && count <= 2000);
    let (k, h, plugin) = setup(
        Replication::Singleton,
        ready.then(|| Arc::new(Semaphore::new(32 + rounds * count))),
        limit,
        (1, 1),
        2000,
    );
    let selected = plugin.select(SCOPE, approved(&file, ""));
    k.set_target(SCOPE, target(&selected)).unwrap();
    let service = Arc::new(k.service::<SlotsService>(SCOPE).unwrap());
    let expected = StatusService::bind(&k.service::<StatusService>(SCOPE).unwrap())
        .instance()
        .await
        .unwrap();
    for i in 0..16 {
        assert_eq!(
            SlotsService::bind(&service).run(i).await.unwrap(),
            format!("{i}:{expected}")
        );
    }
    let idle = memory("VmRSS:");
    for round in 0..rounds {
        let (tx, rx) = watch::channel(None::<Instant>);
        let arrived = Arc::new(Semaphore::new(0));
        let mut jobs = JoinSet::new();
        for i in 0..count as u64 {
            let svc = service.clone();
            let mut gate = rx.clone();
            let at = arrived.clone();
            jobs.spawn(async move {
                at.add_permits(1);
                gate.changed().await.unwrap();
                let start = gate.borrow().unwrap();
                let response = SlotsService::bind(&svc).run(i).await;
                (i, start.elapsed(), response)
            });
        }
        arrived.acquire_many(count as u32).await.unwrap().forget();
        let cpu = cpu_us();
        let start = Instant::now();
        tx.send(Some(start)).unwrap();
        let mut times = Vec::with_capacity(count);
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(result) = jobs.join_next().await {
                let (i, elapsed, result) = result.unwrap();
                assert_eq!(result.unwrap(), format!("{i}:{expected}"));
                times.push(elapsed.as_secs_f64() * 1000.);
            }
        })
        .await
        .unwrap();
        let consumed = cpu_us() - cpu;
        times.sort_by(f64::total_cmp);
        let pct = |x: usize| times[(x * count).div_ceil(100) - 1];
        let load = service.load().unwrap().unwrap();
        assert_eq!(times.len(), count);
        assert_eq!((load.running, load.queued), (0, 0));
        assert!(load.peak_running <= limit);
        if !ready && count >= limit {
            assert_eq!(load.peak_running, limit);
        }
        assert_eq!(h.report().live.len(), 1);
        println!(
            "METRIC {}",
            serde_json::json!({
                "kind":if ready {"ready"} else {"wait"},"round":round,"n":count,"limit":limit,
                "p50":pct(50),"p95":pct(95),"p99":pct(99),"last":pct(100),
                "rps":count as f64*1000./pct(100),"peak":load.peak_running,
                "idle_kib":idle,"rss_kib":memory("VmHWM:"),"cpu_ms":consumed as f64/1000.,
                "threads":memory("Threads:"),"ok":times.len()
            })
        );
    }
    unload(&k, &h);
}
