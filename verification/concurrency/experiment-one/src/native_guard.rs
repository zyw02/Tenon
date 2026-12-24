//! Run the stock DSH session driver in Node, with no Rust implementation of
//! its tools. This test transport only carries permission/release messages.
//! One reader per pipe, bounded transport inbox, one Tokio task per waiter.
use super::{cpu, inspect, now, policy};
use aios_agent::adapter::dsh::admission::{self, InFlight, NativeExecution};
use aios_kernel::{CallError, CallOptions, KernelBuilder};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Frame {
    Take {
        v: u8,
        id: u64,
        provider: String,
        bytes: u32,
    },
    Release {
        v: u8,
        id: u64,
    },
    Cancel {
        v: u8,
        id: u64,
    },
}

enum Event {
    Line(String),
    Decision(u64, Result<InFlight, CallError>),
    Done,
}

pub fn run(argv: &[String]) {
    let mode = argv[7].as_str();
    let output = &argv[8];
    let (entry, files) = match mode {
        "rustRead4" => (0, 4),
        "rustEntry4" | "rustLateFifo" | "rustLateFair" => (4, 0),
        "rustBoth4" => (4, 4),
        "rust16Read4" => (16, 4),
        _ => panic!("unknown policy"),
    };
    let mut b = KernelBuilder::new();
    let mut selected = vec![];
    for (name, max) in [("entry", entry), ("files", files)] {
        if let Some(rule) = policy(max) {
            admission::register(&mut b, name, rule).unwrap();
            selected.push(name);
        }
    }
    let k = b.build();
    k.commit(k.prepare("dsh", &selected).unwrap()).unwrap();
    let handles: HashMap<_, _> = selected
        .into_iter()
        .map(|name| {
            (
                name,
                Arc::new(k.service_named::<NativeExecution>("dsh", name).unwrap()),
            )
        })
        .collect();
    let mut node = Command::new(&argv[2])
        .args(&argv[3..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut writer = node.stdin.take().unwrap();
    let mut reader = BufReader::new(node.stdout.take().unwrap());
    let mut ready = String::new();
    reader.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), format!("READY {} 0", node.id()));
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let (tx, mut rx) = mpsc::channel(4096);
    let input = tx.clone();
    let thread = std::thread::spawn(move || {
        loop {
            let mut line = String::new();
            let n = reader.by_ref().take(1025).read_line(&mut line).unwrap();
            if n == 0 {
                break;
            }
            assert!(n <= 1024 && line.ends_with('\n'));
            if input.blocking_send(Event::Line(line)).is_err() {
                return;
            }
        }
        let _ = input.blocking_send(Event::Done);
    });
    println!("READY {} {}", std::process::id(), node.id());
    let start = cpu(libc::CLOCK_PROCESS_CPUTIME_ID);
    let mut trace = Vec::new();
    let mut waiting = HashMap::<u64, JoinHandle<()>>::new();
    let mut active = HashMap::new();
    let mut last = 0;
    rt.block_on(async {
        let mut reply = |id, status: &str| {
            writeln!(writer, "{}", json!({"v":1,"id":id,"status":status})).unwrap();
        };
        while let Some(event) = rx.recv().await {
            match event {
                Event::Done => panic!("worker exited before completion"),
                Event::Line(line) if line.trim() == "COMPLETE" => {
                    assert!(waiting.is_empty() && active.is_empty());
                    return;
                }
                Event::Line(line) => match serde_json::from_str(&line).unwrap() {
                    Frame::Take {
                        v: 1,
                        id,
                        provider,
                        bytes,
                    } => {
                        assert!(id == last + 1 && id < 1 << 53);
                        last = id;
                        // Two trusted entry bindings. Their names never come from
                        // model arguments. Both resolve to the very same budget.
                        let (endpoint, group) = match (mode, provider.as_str()) {
                            ("rustLateFair", "entry.a") => ("entry", 1),
                            ("rustLateFair", "entry.b") => ("entry", 2),
                            ("rustLateFifo", "entry.a" | "entry.b") => ("entry", 0),
                            ("rustLateFifo" | "rustLateFair", _) => panic!("unbound source"),
                            (_, name) => (name, 0),
                        };
                        let handle = handles[endpoint].clone();
                        if waiting.len() + active.len() >= 4096 {
                            reply(id, "queue_full");
                            continue;
                        }
                        trace.push((now(), id, endpoint.to_owned()));
                        let options = CallOptions::default()
                            .with_payload_bytes(bytes as usize)
                            .with_flow(group);
                        let tx = tx.clone();
                        let task = tokio::spawn(async move {
                            let result = admission::acquire(handle, options).await;
                            let _ = tx.send(Event::Decision(id, result)).await;
                        });
                        waiting.insert(id, task);
                    }
                    Frame::Release { v: 1, id } => {
                        drop(active.remove(&id).expect("unmatched release"));
                        trace.push((now(), id, "released".to_string()));
                    }
                    Frame::Cancel { v: 1, id } => {
                        if let Some(task) = waiting.remove(&id) {
                            task.abort();
                            reply(id, "cancelled");
                        } else {
                            // The grant is in transit. Node must acknowledge quiescence.
                            assert!(active.contains_key(&id));
                        }
                    }
                    _ => panic!("unknown protocol version"),
                },
                Event::Decision(id, outcome) => {
                    if waiting.remove(&id).is_none() {
                        continue;
                    }
                    match outcome {
                        Ok(guard) => {
                            trace.push((now(), id, "granted".to_string()));
                            assert!(active.insert(id, guard).is_none());
                            reply(id, "granted");
                        }
                        Err(CallError::Scheduling(err)) => reply(id, &err.to_string()),
                        Err(_) => reply(id, "unavailable"),
                    }
                }
            }
        }
    });
    let cpu_ns = cpu(libc::CLOCK_PROCESS_CPUTIME_ID) - start;
    drop(writer);
    drop(rx);
    assert!(node.wait().unwrap().success());
    thread.join().unwrap();
    let state = json!({"entry":inspect(handles.get("entry").map(Arc::as_ref)),
        "files":inspect(handles.get("files").map(Arc::as_ref)),"cpu_ns":cpu_ns,
        "events":trace,"entry_cap":entry,"files_cap":files});
    std::fs::write(
        format!("{output}.guard"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    k.close_scope("dsh");
    assert_eq!(
        k.collect_scope_retired("dsh", Duration::from_secs(5))
            .unwrap()
            .pending,
        0
    );
}
