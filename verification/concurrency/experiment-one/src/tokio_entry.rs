//! Independent comparison with the synchronous clients. Only the waiting
//! strategy changes. Admission remains in the same kernel service handle.
use super::*;
type Row = (
    usize,
    i32,
    u64,
    u64,
    u64,
    u64,
    [u64; 5],
    Result<Option<agentcore::TurnOutcome>, AgentError>,
);

pub fn run(
    n: usize,
    kind: Kind,
    entry: Arc<ServiceHandle<Entry>>,
    stats: Option<Arc<StatsTool>>,
    child: u32,
    clock: Option<libc::clockid_t>,
) -> (u64, Value, u64, Vec<Row>) {
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    rt.block_on(async {
        let ready = Arc::new(tokio::sync::Barrier::new(n + 1));
        let (release, gate) = tokio::sync::watch::channel(());
        let mut tasks = Vec::with_capacity(n);
        for i in 0..n {
            let ready = ready.clone();
            let mut receiver = gate.clone();
            let stats = stats.clone();
            let entry = entry.clone();
            tasks.push(tokio::spawn(async move {
                let id = sid(i);
                let tool = if kind == Kind::Read {
                    "trace_read"
                } else {
                    "trace_stats"
                };
                let request = format!(r#"tool:{tool} {{"request":{i}}}"#);
                let armed = now();
                ready.wait().await;
                receiver.changed().await.unwrap();
                let arrived = now();
                let opt = CallOptions::default().with_payload_bytes(request.len());
                // The permit covers the blocking operation through the join.
                // These benchmark tasks are never aborted or detached.
                let (caller, begin, stamps, result) = entry
                    .call_async_with(opt, |api, _| {
                        let core = api.clone();
                        Box::pin(async move {
                            tokio::task::spawn_blocking(move || {
                                let caller = tid();
                                if let Some(s) = stats {
                                    s.rows[i].caller.set(caller).unwrap();
                                }
                                let mut stamps = [0; 5];
                                let begin = now();
                                let result = core
                                    .run_turn_with_sink(
                                        &id,
                                        &request,
                                        &AtomicBool::new(false),
                                        |e| {
                                            let j = match e.kind.as_str() {
                                                "turn/start" => 0,
                                                "user/message" => 1,
                                                "tool/start" => 2,
                                                "tool/result" => 3,
                                                "turn/end" => 4,
                                                _ => return,
                                            };
                                            stamps[j] = now();
                                        },
                                    )
                                    .map(Some);
                                (caller, begin, stamps, result)
                            })
                            .await
                            .unwrap()
                        })
                    })
                    .await
                    .unwrap();
                (i, caller, armed, arrived, begin, now(), stamps, result)
            }));
        }
        ready.wait().await;
        println!("READY {} {child}", std::process::id());
        let at = now() + 200_000_000;
        wait_until(at - 10_000_000);
        let before = snapshot();
        let child_cpu = clock.map(cpu).unwrap_or(0);
        wait_until(at);
        release.send(()).unwrap();
        let mut batch = Vec::with_capacity(n);
        for task in tasks {
            batch.push(task.await.unwrap());
        }
        (at, before, child_cpu, batch)
    })
}
