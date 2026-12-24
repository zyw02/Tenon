//! Contract tests against a mounted product. No direct kernel imports.
use aios_ptc::{
    contracts::*,
    product::{COMPONENTS, Product, manifests},
    stock,
};
use plugin_sdk::{
    host::{Kernel, Target},
    prelude::*,
};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Barrier, task::JoinSet, time::timeout};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "aios-ptc-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let f = Self(root);
        for i in 0..10 {
            let name = format!("stock-0-{i}.txt");
            fs::write(f.0.join(&name), format!("{name}\n{}\n", i + 10)).unwrap();
        }
        fs::write(
            f.0.join("prices.json"),
            serde_json::to_vec(&(10_u32..1010).collect::<Vec<_>>()).unwrap(),
        )
        .unwrap();
        f
    }
    fn product(&self) -> Product {
        let mut p = Product::new(self.0.clone());
        p.model_delay = Duration::ZERO;
        p
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

const STOCK: Order = Order {
    ticket: 0,
    parts: 10,
    price: true,
};
fn price(ticket: u32) -> Order {
    Order {
        ticket,
        parts: 0,
        price: true,
    }
}
fn new_session(k: &Kernel) -> Result<Session> {
    let h = k.service::<AgentsService>("demo").unwrap();
    AgentsService::bind(&h).create()
}
fn idle(k: &Kernel) {
    macro_rules! check {
        ($($ty:ty),*)=>{$({
            let load=k.service::<$ty>("demo").unwrap().load().unwrap().unwrap();
            assert_eq!((load.running,load.queued,load.queued_bytes,load.ready_replicas),(0,0,0,1));
        })*}
    }
    check!(
        AgentsService,
        AgentLoopService,
        LlmService,
        ToolsService,
        PtcRuntimeService,
        StockService,
        PricesService
    );
}
fn close(k: &Kernel) {
    idle(k);
    let _ = k.close_scope("demo");
    let report = k
        .collect_scope_retired("demo", Duration::from_secs(1))
        .unwrap();
    assert_eq!(report.pending, 0);
    assert!(!report.cleaned.is_empty());
    assert!(
        report
            .cleaned
            .iter()
            .all(|r| r.failures.is_empty() && r.task_failures.is_empty())
    );
}

#[test]
fn plugin_contracts_are_generated_from_the_registration_code() {
    let all = manifests().unwrap();
    let ids: Vec<_> = all.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, COMPONENTS);
    for m in &all {
        assert_eq!(
            m["scheduling"],
            serde_json::json!({"execution":"async","replication":"singleton","concurrency":"unlimited"})
        );
    }
    assert_eq!(
        all[0]["contracts"]["provide"][0]["methods"],
        serde_json::json!(["followup"])
    );
    assert_eq!(
        all[1]["contracts"]["provide"][0]["methods"],
        serde_json::json!(["create", "enter"])
    );
    assert_eq!(
        all[0]["inject"],
        serde_json::json!(["agents", "llm", "tools"])
    );
}

#[tokio::test]
async fn rolling_ptc_window_and_global_channel_have_distinct_limits() -> Result<()> {
    let f = Fixture::new();
    for (width, global) in [(1, 4), (3, 2), (10, 4)] {
        let mut p = f.product();
        p.policy.max_parallel_sub_calls = width.try_into()?;
        p.files = global;
        p.storage_delay = Duration::from_millis(3);
        let k = p.mount().await?;
        let h = k.service::<AgentLoopService>("demo").unwrap();
        let a = AgentLoopService::bind(&h);
        let s = new_session(&k)?;
        let turn = a.followup(s.clone(), STOCK).await?;
        assert_eq!(
            turn.answer,
            Answer {
                ticket: 0,
                amounts: (10..20).collect(),
                total: 145,
                unit_price: Some(10),
                value: Some(1450)
            }
        );
        assert_eq!((turn.steps, turn.attempts, turn.peak), (2, 11, width));
        assert_eq!(s.history(), vec![(STOCK, turn)]);
        assert_eq!(p.read_meter.snapshot(), (10, 0, width.min(global)));
        assert_eq!(p.dispatch_meter.snapshot(), (1, 10, 1));
        let read = k.service::<StockService>("demo").unwrap().load()?.unwrap();
        assert_eq!(read.admitted, 10);
        assert_eq!(read.peak_running, width.min(global));
        assert_eq!(read.peak_queued, width.saturating_sub(global));
        close(&k);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thousand_live_sessions_keep_two_turns_each_with_one_set_of_plugins() -> Result<()> {
    let f = Fixture::new();
    let order = |ticket| Order {
        ticket,
        parts: 1,
        price: true,
    };
    for ticket in 1_u32..1000 {
        let name = format!("stock-{ticket}-0.txt");
        fs::write(f.0.join(&name), format!("{name}\n{}\n", ticket + 10))?;
    }
    let k = f.product().mount().await?;
    let h = Arc::new(k.service::<AgentLoopService>("demo").unwrap());
    let sessions = (0..1000)
        .map(|_| new_session(&k))
        .collect::<Result<Vec<_>>>()?;
    timeout(Duration::from_secs(90), async {
        for wave in 0..2 {
            let mut tasks = JoinSet::new();
            let barrier = Arc::new(Barrier::new(sessions.len()));
            for (i, s) in sessions.iter().enumerate() {
                let (handle, session, go) = (h.clone(), s.clone(), barrier.clone());
                let input = if wave == 0 {
                    order(i as u32)
                } else {
                    order(999 - i as u32)
                };
                tasks.spawn(async move {
                    go.wait().await;
                    let turn = AgentLoopService::bind(&handle)
                        .followup(session, input)
                        .await?;
                    assert_eq!(turn.answer.ticket, input.ticket);
                    assert_eq!(
                        turn.answer.value,
                        Some((u64::from(input.ticket) + 10).pow(2))
                    );
                    assert_eq!(turn.attempts, 2);
                    Ok::<_, plugin_sdk::ComponentError>(())
                });
            }
            while let Some(item) = tasks.join_next().await {
                item??;
            }
            idle(&k);
        }
        Ok::<_, plugin_sdk::ComponentError>(())
    })
    .await??;
    for (i, s) in sessions.iter().enumerate() {
        assert_eq!(s.id(), i as u64);
        let history = s.history();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].0, order(i as u32));
        assert_eq!(history[1].0, order(999 - i as u32));
        assert_eq!(history[0].1.answer.ticket, i as u32);
        assert_eq!(history[1].1.answer.ticket, 999 - i as u32);
    }
    assert_eq!(
        k.service::<PricesService>("demo")
            .unwrap()
            .load()?
            .unwrap()
            .admitted,
        2000
    );
    assert_eq!(
        k.service::<LlmService>("demo")
            .unwrap()
            .load()?
            .unwrap()
            .admitted,
        4000
    );
    close(&k);
    Ok(())
}

#[tokio::test]
async fn cancelling_a_running_program_drops_all_children_and_unlocks_just_that_session()
-> Result<()> {
    let f = Fixture::new();
    let mut p = f.product();
    p.files = 2;
    p.storage_delay = Duration::from_secs(60);
    let k = p.mount().await?;
    let h = k.service::<AgentLoopService>("demo").unwrap();
    let client = AgentLoopService::bind(&h);
    let session = new_session(&k)?;
    let other = new_session(&k)?;
    let read = k.service::<StockService>("demo").unwrap();
    let mut first = Box::pin(client.followup(session.clone(), STOCK));
    // The model may need several polls to send all argument deltas.
    // Drive the call until both the running and queued populations exist.
    tokio::select! {
        result=&mut first=>panic!("ended before cancellation: {result:?}"),
        r=timeout(Duration::from_secs(2),async{
            while read.load().unwrap().unwrap().queued!=8 {
                tokio::task::yield_now().await;
            }
        })=>r?,
    }
    assert_eq!(p.read_meter.snapshot(), (2, 2, 2));
    assert_eq!(read.load()?.unwrap().queued, 8);
    let e = client
        .followup(session.clone(), price(1))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("SESSION_BUSY"));
    assert_eq!(
        client
            .followup(other.clone(), price(7))
            .await?
            .answer
            .ticket,
        7
    );
    drop(first);
    idle(&k);
    assert!(session.history().is_empty());
    assert_eq!(p.read_meter.snapshot(), (2, 0, 2));
    assert_eq!(
        client
            .followup(session.clone(), price(4))
            .await?
            .answer
            .ticket,
        4
    );
    assert_eq!(session.history().len(), 1);
    assert_eq!(other.history()[0].0, price(7));
    close(&k);
    Ok(())
}

#[tokio::test]
async fn explicit_timeout_hook_cancels_reads_and_later_turn_is_usable() -> Result<()> {
    let f = Fixture::new();
    let mut p = f.product();
    p.files = 2;
    p.policy.tool_timeout_ms = Some(12);
    p.storage_delay = Duration::from_secs(20);
    let k = p.mount().await?;
    let h = k.service::<AgentLoopService>("demo").unwrap();
    let a = AgentLoopService::bind(&h);
    let s = new_session(&k)?;
    let err = timeout(Duration::from_secs(2), a.followup(s.clone(), STOCK))
        .await?
        .unwrap_err();
    assert!(err.to_string().contains("TOOL_TIMEOUT"), "{err}");
    assert!(s.history().is_empty());
    idle(&k);
    assert_eq!(p.read_meter.snapshot().1, 0);
    assert_eq!(a.followup(s, price(1)).await?.answer.ticket, 1);
    close(&k);
    Ok(())
}

#[tokio::test]
async fn call_allowance_and_queue_exhaustion_do_not_appear_as_partial_answers() -> Result<()> {
    let f = Fixture::new();
    for quota in [false, true] {
        let mut p = f.product();
        if quota {
            p.policy.max_sub_calls_per_minute = 2.try_into()?;
            p.policy.program_timeout_ms = 90_000;
            assert_eq!(p.policy.allowance(), 3);
        } else {
            p.files = 1;
            p.queued = 2;
            p.storage_delay = Duration::from_secs(20);
        }
        let k = p.mount().await?;
        let h = k.service::<AgentLoopService>("demo").unwrap();
        let client = AgentLoopService::bind(&h);
        let s = new_session(&k)?;
        let err = timeout(Duration::from_secs(2), client.followup(s.clone(), STOCK))
            .await?
            .unwrap_err();
        if quota {
            assert!(err.to_string().contains("call limit"), "{err}");
            assert_eq!(p.read_meter.snapshot().0, 0);
        } else {
            assert_eq!(
                err.downcast_ref::<CallError>(),
                Some(&CallError::Scheduling(ScheduleError::QueueFull))
            );
        }
        idle(&k);
        assert!(s.history().is_empty());
        client.followup(s, price(4)).await?;
        close(&k);
    }
    Ok(())
}

#[tokio::test]
async fn scope_restart_cannot_reuse_an_old_session_or_an_old_client() -> Result<()> {
    let f = Fixture::new();
    let k = f.product().mount().await?;
    let old = k.service::<AgentsService>("demo").unwrap();
    let s = AgentsService::bind(&old).create()?;
    AgentLoopService::bind(&k.service::<AgentLoopService>("demo").unwrap())
        .followup(s.clone(), STOCK)
        .await?;
    close(&k);
    k.set_target_async("demo", Target::from_ids(COMPONENTS))
        .await?;
    assert!(AgentsService::bind(&old).create().is_err());
    let now = k.service::<AgentLoopService>("demo").unwrap();
    let a = AgentLoopService::bind(&now);
    assert!(
        a.followup(s.clone(), price(2))
            .await
            .unwrap_err()
            .to_string()
            .contains("activation")
    );
    assert_eq!(s.history().len(), 1);
    assert_eq!(
        a.followup(new_session(&k)?, price(2)).await?.answer.ticket,
        2
    );
    close(&k);
    Ok(())
}

#[tokio::test]
async fn narrow_bindings_accept_only_the_shipped_program_and_scoped_read_files() -> Result<()> {
    let f = Fixture::new();
    let k = f.product().mount().await?;
    let h = k.service::<ToolsService>("demo").unwrap();
    let tools = ToolsService::bind(&h);
    for (name, code) in [
        ("read", STOCK.code()?),
        ("run_code", "inspect('not a trusted fixture')".into()),
    ] {
        let call = ToolCall {
            id: 0,
            name: name.into(),
            code,
        };
        assert!(tools.execute(STOCK, call).await.is_err());
    }
    let file = k.service::<StockService>("demo").unwrap();
    for name in [
        "../stock-0-0.txt",
        "stock-00-0.txt",
        "prices.json",
        "stock-0-+1.txt",
    ] {
        let arg = Read {
            file_path: name.into(),
            offset: 1,
            limit: 2,
        };
        assert!(StockService::bind(&file).read(arg).await.is_err());
    }
    assert!(!stock::belongs(STOCK, "stock-1-0.txt"));
    assert!(!stock::belongs(STOCK, "stock-0-10.txt"));
    assert!(stock::belongs(STOCK, "stock-0-9.txt"));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(f.0.join("stock-0-0.txt"), f.0.join("stock-1-0.txt"))?;
        let arg = Read {
            file_path: "stock-1-0.txt".into(),
            offset: 1,
            limit: 2,
        };
        assert!(StockService::bind(&file).read(arg).await.is_err());
    }
    fs::write(f.0.join("stock-0-0.txt"), vec![b'0'; 65537])?;
    let a = k.service::<AgentsService>("demo").unwrap();
    let s = AgentsService::bind(&a).create()?;
    assert!(
        AgentLoopService::bind(&k.service::<AgentLoopService>("demo").unwrap())
            .followup(s.clone(), STOCK)
            .await
            .is_err()
    );
    assert!(s.history().is_empty());
    close(&k);
    Ok(())
}

#[tokio::test]
async fn restarting_only_the_loop_preserves_the_session_and_discards_old_history_by_policy()
-> Result<()> {
    let f = Fixture::new();
    let k = f.product().mount().await?;
    let session = new_session(&k)?;
    let first = k.service::<AgentLoopService>("demo").unwrap();
    AgentLoopService::bind(&first)
        .followup(session.clone(), STOCK)
        .await?;
    let without = COMPONENTS
        .iter()
        .copied()
        .filter(|x| *x != "agent-loop")
        .collect::<Vec<_>>();
    k.set_target_async("demo", Target::from_ids(&without))
        .await?;
    assert!(k.service::<AgentLoopService>("demo").is_none());
    assert_eq!(session.history()[0].0, STOCK);
    k.set_target_async("demo", Target::from_ids(COMPONENTS))
        .await?;
    assert!(
        AgentLoopService::bind(&first)
            .followup(session.clone(), price(1))
            .await
            .is_err()
    );
    let handle = k.service::<AgentLoopService>("demo").unwrap();
    let client = AgentLoopService::bind(&handle);
    client.followup(session.clone(), price(1)).await?;
    let history = session.history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].0, STOCK);
    assert_eq!(history[1].0, price(1));
    for i in 2..=Session::HISTORY_LIMIT as u32 + 1 {
        client.followup(session.clone(), price(i)).await?;
    }
    let history = session.history();
    assert_eq!(history.len(), Session::HISTORY_LIMIT);
    assert_eq!(history[0].0, price(2));
    close(&k);
    Ok(())
}
