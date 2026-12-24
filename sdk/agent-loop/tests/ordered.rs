//! A slow first read must not strand later work or let replies overtake it.
use aios_ptc::{contracts::*, engine, registry, stock};
use plugin_sdk::{
    host::{self, ChannelLimits, QueueLimits, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Notify, mpsc, oneshot};

#[derive(Default)]
struct Delayed {
    third_started: Notify,
    first_committed: Notify,
    completed: Mutex<Vec<String>>,
}

struct Reader(Arc<Delayed>);
impl Stock for Reader {
    async fn read(&self, _: &Ctx<'_, Call>, input: Read) -> Result<Value> {
        match input.file_path.as_str() {
            "stock-0-0.txt" => self.0.third_started.notified().await,
            "stock-0-2.txt" => self.0.third_started.notify_one(),
            "stock-2-1.txt" => self.0.first_committed.notified().await,
            _ => {}
        }
        self.0
            .completed
            .lock()
            .unwrap()
            .push(input.file_path.clone());
        Ok(json!(input.file_path))
    }
}

struct InspectVm(Arc<Delayed>);
impl PtcRuntime for InspectVm {
    async fn run(&self, order: Order, _: String, port: mpsc::Sender<Exchange>) -> Result<String> {
        let id = order.ticket;
        let mut calls = (0..3)
            .map(|seq| Binding {
                seq,
                name: "read".into(),
                args: json!({"file_path":format!("stock-{id}-{seq}.txt")}),
            })
            .collect::<Vec<_>>();
        let mut received = Vec::new();
        let mut first = true;
        while received.len() < 3 {
            let (reply, rx) = oneshot::channel();
            let mut batch = std::mem::take(&mut calls);
            if order.ticket == 1 && first {
                batch[0].seq = 1;
            }
            first = false;
            port.send(Exchange {
                calls: batch,
                reply,
            })
            .await
            .map_err(|_| "reply port dropped")?;
            for settlement in rx.await? {
                let i = settlement.seq;
                if settlement.result? != json!(format!("stock-{id}-{i}.txt")) {
                    return Err("wrong promise value".into());
                }
                received.push(i);
                if id == 2 && i == 0 {
                    self.0.first_committed.notify_one();
                }
            }
        }
        Ok(serde_json::to_string(&received)?)
    }
}

#[tokio::test]
async fn third_read_reuses_a_free_slot_before_first_finishes_but_commits_in_order() -> Result<()> {
    let mut b = host::builder();
    b.default_service_channel(ChannelLimits::new(
        4.try_into()?,
        QueueLimits::new(4, 4096)?,
    ));
    let delayed = Arc::<Delayed>::default();
    let stats = delayed.clone();
    host::register(&mut b, stock::manifest(), move |c| {
        c.provide::<StockService>(Reader(stats.clone()))
    })?;
    let signals = delayed.clone();
    host::register(&mut b, engine::manifest(), move |c| {
        c.provide::<PtcRuntimeService>(InspectVm(signals.clone()))
    })?;
    registry::register(
        &mut b,
        registry::Policy {
            max_parallel_sub_calls: 2.try_into()?,
            ..Default::default()
        },
    )?;
    let k = b.build();
    k.set_target_async(
        "x",
        Target::from_ids(&["tool-fs", "ptc-runtime", "tool-registry-ptc"]),
    )
    .await?;
    let h = k.service::<ToolsService>("x").unwrap();
    let client = ToolsService::bind(&h);
    let call = ToolCall {
        id: 0,
        name: "run_code".into(),
        code: String::new(),
    };
    let mut order = Order {
        ticket: 1,
        parts: 3,
        price: false,
    };
    let err = client.execute(order, call.clone()).await.unwrap_err();
    assert!(err.to_string().contains("non-contiguous"));
    assert!(delayed.completed.lock().unwrap().is_empty());
    order.ticket = 0;
    let result =
        tokio::time::timeout(Duration::from_secs(2), client.execute(order, call.clone())).await??;
    assert_eq!(result.text, "[0,1,2]");
    assert_eq!((result.peak, result.attempts), (2, 3));
    assert_eq!(
        delayed.completed.lock().unwrap().as_slice(),
        ["stock-0-1.txt", "stock-0-2.txt", "stock-0-0.txt"]
    );
    // Call 1 deliberately waits until the VM gets result 0. A scheduler
    // that waited for an entire batch would deadlock here.
    order.ticket = 2;
    let remaining =
        tokio::time::timeout(Duration::from_secs(2), client.execute(order, call)).await??;
    assert_eq!(remaining.text, "[0,1,2]");
    let _ = k.close_scope("x");
    Ok(())
}
