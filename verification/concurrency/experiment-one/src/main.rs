//! Reuse the original Experiment 1 AgentCore, input, tool, synchronous callers,
//! and monotonic deadline. Never perform host-side polling or move the start time.
mod fixture;
mod native_guard;
mod tokio_entry;
use agentcore::{
    AgentError, Tool, ToolResult,
    tools::{ToolContext, ToolUpdate},
};
use aios_agent::{Tool as External, ToolCall};
use aios_kernel::{CallOptions, KernelBuilder, Service, ServiceHandle};
use fixture::*;
use instance_check::*;
use serde_json::{Value, json};
use std::fs;
use std::sync::{
    Arc, Barrier, OnceLock,
    atomic::{AtomicBool, Ordering::SeqCst},
};
use std::thread;
use std::time::Duration;

fn wait_until(t: u64) {
    let dt = libc::timespec {
        tv_sec: (t / 1_000_000_000) as _,
        tv_nsec: (t % 1_000_000_000) as _,
    };
    loop {
        // SAFETY: the absolute monotonic deadline is a valid local timespec.
        let rc = unsafe {
            libc::clock_nanosleep(
                libc::CLOCK_MONOTONIC,
                libc::TIMER_ABSTIME,
                &dt,
                std::ptr::null_mut(),
            )
        };
        if rc == 0 {
            break;
        }
        assert_eq!(rc, libc::EINTR);
    }
}

// The benchmark caller awaits the admission Future on its original thread.
// The gate is inside aios-kernel and does not add a thread per plugin.
fn on_caller<T>(job: impl Future<Output = T>) -> T {
    struct Signal(thread::Thread);
    impl std::task::Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Signal(thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut job = std::pin::pin!(job);
    loop {
        if let std::task::Poll::Ready(v) = job.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park();
    }
}

fn admit<S: Service, R: Send + 'static>(
    h: &ServiceHandle<S>,
    flow: u64,
    bytes: usize,
    run: impl FnOnce(&S::Api) -> Result<R, AgentError>,
) -> Result<R, AgentError> {
    on_caller(
        h.call_async_with(
            CallOptions::default()
                .with_payload_bytes(bytes)
                .with_flow(flow),
            |provider, _| Box::pin(std::future::ready(run(provider))),
        ),
    )
    .map_err(|e| AgentError::new("channel", e.to_string()))?
}

#[derive(Default)]
struct Marks {
    submitted: OnceLock<u64>,
    delivered: OnceLock<u64>,
    ended: OnceLock<u64>,
    tid: OnceLock<i32>,
}

struct Bridge {
    kind: Kind,
    marks: Vec<Marks>,
    rust: Option<ServiceHandle<StatPort>>,
    origins: Vec<ServiceHandle<External>>,
    neighbor: Option<ServiceHandle<External>>,
    file: String,
}
impl Bridge {
    fn external(&self, i: usize, cancel: &AtomicBool) -> Result<Value, AgentError> {
        let (name, arguments) = match self.kind {
            Kind::Read => (
                "read",
                json!({"file_path":self.file,"offset":i+1,"limit":1}),
            ),
            Kind::Ts => ("trace_stats", json!({"request":i})),
            Kind::Dsh => ("run_session", json!({"request":i})),
            _ => unreachable!(),
        };
        let call = ToolCall {
            id: format!("c-{i}"),
            name: name.to_owned(),
            arguments,
        };
        let bytes = serde_json::to_vec(&call).unwrap().len();
        let m = &self.marks[i];
        m.submitted.set(now()).unwrap();
        let origin = i % self.origins.len();
        let target = self
            .neighbor
            .as_ref()
            .filter(|_| i >= self.marks.len() - LATE_COUNT)
            .unwrap_or(&self.origins[origin]);
        let flow = if self.origins.len() == 1 {
            0
        } else {
            origin as u64 + 1
        };
        admit(target, flow, bytes, |p| {
            m.delivered.set(now()).unwrap();
            let out = p
                .execute(call, &|| cancel.load(SeqCst))
                .map_err(|e| AgentError::new("ipc", e.to_string()))?;
            // Mark the reply while the caller still holds the channel permit.
            // One or more other requests may start before admit() returns.
            m.ended.set(now()).unwrap();
            if out.failed {
                return Err(AgentError::new("tool_failure", out.data.to_string()));
            }
            Ok(out.data)
        })
    }
}
impl Tool for Bridge {
    fn name(&self) -> &str {
        if self.kind == Kind::Read {
            "trace_read"
        } else {
            "trace_stats"
        }
    }
    fn description(&self) -> &str {
        "Read the archived JSON workload and count steps, tools and failed calls."
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn execute(&self, _: &Value) -> Result<Value, AgentError> {
        Err(AgentError::new("context", "missing experiment session"))
    }
    fn execute_with_context(
        &self,
        a: &Value,
        c: &ToolContext<'_>,
        sink: &mut dyn FnMut(ToolUpdate),
    ) -> Result<ToolResult, AgentError> {
        let i = a["request"].as_u64().unwrap() as usize;
        if c.session_id != sid(i) {
            return Err(AgentError::new("wrong_route", c.session_id));
        }
        let m = &self.marks[i];
        m.tid.set(tid()).unwrap();
        if let Some(h) = &self.rust {
            let bytes = serde_json::to_vec(a).unwrap().len();
            m.submitted.set(now()).unwrap();
            let result = admit(h, 0, bytes, |stats| {
                m.delivered.set(now()).unwrap();
                stats.execute_with_context(a, c, sink)
            });
            m.ended.set(now()).unwrap();
            result
        } else {
            self.external(i, c.cancel).map(ToolResult::from_value)
        }
    }
}

fn inspect<S: Service>(h: Option<&ServiceHandle<S>>) -> Value {
    let Some(v) = h.and_then(|s| s.load().unwrap()) else {
        return Value::Null;
    };
    json!({"admitted":v.admitted,"peak_running":v.peak_running,"peak_queued":v.peak_queued,
        "peak_bytes":v.peak_queued_bytes,"running":v.running,"queued":v.queued,
        "queued_bytes":v.queued_bytes,"expired":v.expired,"cancelled":v.cancelled,"rejected":v.rejected})
}
fn child_clock() -> (u32, Option<libc::clockid_t>) {
    let children = fs::read_to_string("/proc/thread-self/children").unwrap();
    let mut it = children.split_whitespace();
    let Some(child) = it.next() else {
        return (0, None);
    };
    let pid = child.parse::<i32>().unwrap();
    assert!(it.next().is_none());
    let mut clock = 0;
    // SAFETY: obtain the clock of this process's single worker, never a handle to its memory.
    assert_eq!(unsafe { libc::clock_getcpuclockid(pid, &mut clock) }, 0);
    (pid as u32, Some(clock))
}

fn main() {
    let argv: Vec<_> = std::env::args().collect();
    if argv[1] == "guard" {
        return native_guard::run(&argv);
    }
    let kind = Kind::parse(&argv[1]);
    let n: usize = argv[2].parse().unwrap();
    let entry_cap = argv[3].parse::<usize>().unwrap();
    let tool_cap = argv[4].parse::<usize>().unwrap();
    let transport_cap = argv[5].parse::<usize>().unwrap();
    let raw = &argv[6] == "direct";
    let layout = Layout {
        kind,
        mode: &argv[6],
        count: n,
    };
    let output = &argv[7];
    assert!(n > 0 && n <= 2000 && !std::path::Path::new(output).exists());
    assert!(!raw || (kind == Kind::Rust && entry_cap == 0 && tool_cap == 0));
    assert!(kind != Kind::Dsh || tool_cap == 0);
    assert!(!layout.neighbors() || (kind == Kind::Read && n > LATE_COUNT));
    assert!(layout.origins() == 1 || kind == Kind::Dsh);
    let stats = (kind == Kind::Rust).then(|| Arc::new(StatsTool::new(n, false)));
    let ac = (kind != Kind::Dsh).then(|| boot(if raw { stats.clone() } else { None }));
    let mut builder = KernelBuilder::new();
    let mut selected = vec![];
    if !raw {
        if let Some(env) = &ac {
            register_local::<Entry>(&mut builder, ENTRY, env.agent.clone(), entry_cap).unwrap();
            selected.push(ENTRY);
        }
        if let Some(tool) = &stats {
            register_local::<StatPort>(&mut builder, NAME, tool.clone(), tool_cap).unwrap();
        } else {
            register_node(
                &mut builder,
                layout,
                if kind == Kind::Dsh {
                    entry_cap
                } else {
                    tool_cap
                },
                transport_cap,
                output,
            )
            .unwrap();
            if kind != Kind::Dsh {
                selected.push(WORKER);
            }
            if layout.neighbors() {
                selected.push(NEIGHBOR);
            }
        }
        selected.push(NAME);
    }
    let k = builder.build();
    if !raw {
        k.commit(k.prepare(SCOPE, &selected).unwrap()).unwrap();
    }
    let entry = k.service::<Entry>(SCOPE).map(Arc::new);
    let provider = (!raw).then(|| {
        Arc::new(Bridge {
            kind,
            marks: (0..n).map(|_| Marks::default()).collect(),
            file: readfile(),
            rust: k.service::<StatPort>(SCOPE),
            origins: if kind == Kind::Rust {
                vec![]
            } else {
                (0..layout.origins())
                    .map(|_| k.service_named::<External>(SCOPE, NAME).unwrap())
                    .collect()
            },
            neighbor: layout
                .neighbors()
                .then(|| k.service_named::<External>(SCOPE, NEIGHBOR).unwrap()),
        })
    });
    if let (Some(env), Some(p)) = (&ac, &provider) {
        env.reg.register(p.clone());
    }
    let (child, clock) = child_clock();
    assert_eq!(child == 0, kind == Kind::Rust);
    let idle = snapshot();
    let start = &Barrier::new(n + 1);
    let all = &Barrier::new(n + 1);
    let signal = &OnceLock::new();
    let async_entry = layout.mode == "tokio4";
    let (at, before, child_cpu, batch) = if async_entry {
        tokio_entry::run(n, kind, entry.clone().unwrap(), stats.clone(), child, clock)
    } else {
        thread::scope(|s| {
            let mut threads = Vec::with_capacity(n);
            for i in 0..n {
                let core = ac.as_ref().map(|v| &v.agent);
                let entry = entry.as_ref();
                let record = stats.as_ref().map(|v| &v.rows[i]);
                let provider = provider.as_deref();
                threads.push(
                    thread::Builder::new()
                        .name("inbound".into())
                        .spawn_scoped(s, move || {
                            let id = sid(i);
                            let tool = if kind == Kind::Read {
                                "trace_read"
                            } else {
                                "trace_stats"
                            };
                            let request = format!(r#"tool:{tool} {{"request":{i}}}"#);
                            let cancel = AtomicBool::new(false);
                            let caller = tid();
                            if let Some(r) = record {
                                r.caller.set(caller).unwrap();
                            }
                            let mut stamps = [0; 5];
                            all.wait();
                            start.wait();
                            let t = *signal.get().unwrap();
                            let armed = now();
                            wait_until(t + if layout.late(i) { LATE_NS } else { 0 });
                            let arrived = now();
                            let mut begin = 0;
                            let result = if let Some(core) = core {
                                let mut run = |api: &Arc<agentcore::AgentCore>| {
                                    begin = now();
                                    api.run_turn_with_sink(&id, &request, &cancel, |e| {
                                        let j = match e.kind.as_str() {
                                            "turn/start" => 0,
                                            "user/message" => 1,
                                            "tool/start" => 2,
                                            "tool/result" => 3,
                                            "turn/end" => 4,
                                            _ => return,
                                        };
                                        stamps[j] = now();
                                    })
                                };
                                if let Some(handle) = entry {
                                    admit(handle, layout.entry_flow(i), request.len(), run)
                                } else {
                                    run(core)
                                }
                                .map(Some)
                            } else {
                                let p = provider.unwrap();
                                let out = p.external(i, &cancel);
                                begin = p.marks[i].delivered.get().copied().unwrap_or_default();
                                out.and_then(|v| {
                                    if v == expected(kind, i) {
                                        Ok(None)
                                    } else {
                                        Err(AgentError::new("wrong_dsh_reply", v.to_string()))
                                    }
                                })
                            };
                            let end = now();
                            (i, caller, armed, arrived, begin, end, stamps, result)
                        })
                        .unwrap(),
                );
            }
            all.wait();
            println!("READY {} {child}", std::process::id());
            let at = now() + 200_000_000;
            signal.set(at).unwrap();
            start.wait();
            wait_until(at - 10_000_000);
            let before = snapshot();
            let child_cpu = clock.map(cpu).unwrap_or(0);
            let batch = threads
                .into_iter()
                .map(|j| j.join().unwrap())
                .collect::<Vec<_>>();
            (at, before, child_cpu, batch)
        })
    };
    let retired = snapshot();
    let child_cpu = clock.map(cpu).unwrap_or(0) - child_cpu;
    let last = batch.iter().map(|r| r.5).max().unwrap();
    let mut good = 0;
    let mut rows = Vec::with_capacity(n);
    for (i, caller, armed, arrived, begin, end, stamps, result) in batch {
        let mark = provider.as_ref().map(|p| &p.marks[i]);
        let row = stats.as_ref().map(|v| &v.rows[i]);
        let id = sid(i);
        let expected = expected(kind, i);
        let valid = match (&result, &ac) {
            (Ok(Some(v)), Some(env)) => {
                let ev = env.sessions.events(&id);
                let vals = ev
                    .iter()
                    .filter(|x| x.kind == "tool/result")
                    .collect::<Vec<_>>();
                v.steps == 2
                    && v.session_id == id
                    && ev.ends_with(&v.events)
                    && v.reply.contains(&expected.to_string())
                    && ev.iter().filter(|e| e.kind == "turn/end").count() == 1
                    && ev.iter().filter(|e| e.kind == "tool/start").count() == 1
                    && row.is_none_or(|r| r.calls.load(SeqCst) == 1)
                    && vals.len() == 1
                    && vals[0].payload["content"] == expected
                    && vals[0].payload["ok"] == true
            }
            (Ok(None), None) => true,
            _ => false,
        };
        if !valid && i < 2 {
            eprintln!(
                "id={i} result={:?}",
                result.as_ref().map(|a| a.as_ref().map(|v| &v.reply))
            );
        }
        good += usize::from(valid);
        rows.push(json!({"i":i,"caller":caller,"armed":armed,"arrived":arrived,"start":begin,"events":stamps,
                "submitted":mark.and_then(|m|m.submitted.get()).or_else(||row?.enter.get()),
                "delivered":mark.and_then(|m|m.delivered.get()).or_else(||row?.enter.get()),
                "finished":mark.and_then(|m|m.ended.get()).or_else(||row?.finish.get()),
                "tid":mark.and_then(|m|m.tid.get()).or_else(||row?.thread.get()),
                "work":row.and_then(|r|r.work.get()),"finish":row.and_then(|r|r.finish.get()),
                "end":end,"valid":valid,"error":result.err().map(|e|e.to_string())}));
    }
    let cpu_ns = retired["cpu"].as_u64().unwrap() - before["cpu"].as_u64().unwrap();
    let tool_load = provider.as_ref().map(|p| {
        if kind == Kind::Rust {
            inspect(p.rust.as_ref())
        } else {
            inspect(p.origins.first())
        }
    });
    let info = json!({"async_entry":async_entry,"kind":argv[1],"ipc_reply_inside_permit":true,"n":n,"correct":good,"at":at,"last":last,"before":before,"idle":idle,"retired":retired,
            "cpu_ns":cpu_ns,"child_cpu_ns":child_cpu,"hwm_kib":retired["VmHWM"],"rows":rows,"entry":inspect(entry.as_deref()),
            "origins":layout.origins(),"second":provider.as_ref().map(|p|inspect(p.neighbor.as_ref())),
            "late_count":if layout.neighbors(){LATE_COUNT}else{0},"late_ns":if layout.neighbors(){LATE_NS}else{0},
            "tool":tool_load,"peak_stats":stats.as_ref().map(|t|t.peak.load(SeqCst)),
            "entry_cap":entry_cap,"tool_cap":tool_cap,"transport_cap":transport_cap});
    if !raw {
        k.close_scope(SCOPE);
        let report = k
            .collect_scope_retired(SCOPE, Duration::from_secs(12))
            .unwrap();
        assert_eq!(report.pending, 0);
    }
    fs::write(output, serde_json::to_vec(&info).unwrap()).unwrap();
    assert_eq!(info["correct"], n);
}
