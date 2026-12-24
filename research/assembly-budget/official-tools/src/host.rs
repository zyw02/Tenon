//! Run one tool on the same AIOS kernel, using a Rust dylib or an official TS plugin.
use aios_agent::{
    Tool, ToolCall, ToolCatalog,
    adapter::{self, Adapter, Capability, WorkerCommand},
};
use aios_kernel::{ComponentSelection, KernelBuilder, Target};
use plugin_dylib_host::{Artifact, Host};
use ring::digest::{SHA256, digest};
use serde_json::json;
use std::{
    env, fs,
    io::{self, BufRead, Write},
    time::{Duration, Instant},
};

const SCOPE: &str = "documents";
const WAIT: Duration = Duration::from_secs(5);

fn main() {
    let path = env::current_dir().unwrap();
    let mode = env::args().nth(1).unwrap();
    let name = match env::args().nth(2).as_deref() {
        Some("read") => "read",
        Some("grep") => "grep",
        Some("skill") => "skill",
        _ => panic!("unknown tool"),
    };
    let docs = env::args().nth(3).unwrap();
    let mut builder = KernelBuilder::new();
    let host = Host::new(4 << 20, 2, WAIT).unwrap();
    let selection = if mode == "rust" {
        let plugin = path.join(format!("{name}.so"));
        let sha = digest(&SHA256, &fs::read(&plugin).unwrap());
        let actual: String = sha.as_ref().iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(
            actual,
            match name {
                "read" => env!("READ_SHA"),
                "skill" => env!("SKILL_SHA"),
                _ => env!("GREP_SHA"),
            }
        );
        // SAFETY: pinned local fixtures using this SDK and std. Each returns owned data,
        // joins any synchronous helpers, and leaves no outstanding work.
        let file = unsafe { Artifact::approved(plugin, sha.as_ref().try_into().unwrap(), docs) };
        host.register_agent_text_tool(&mut builder, name, false)
            .unwrap();
        ComponentSelection::configured_value(name, file)
    } else {
        assert_eq!(mode, "ts");
        let program = path.join("node");
        let args = vec![
            path.join("bridge.mjs").to_str().unwrap().into(),
            name.into(),
            docs,
        ];
        adapter::register(
            &mut builder,
            Adapter {
                component: name,
                binding: name,
                capabilities: [Capability::Tool].into_iter().collect(),
                delegate_external_tools: Default::default(),
                command: WorkerCommand {
                    program,
                    args,
                    env: vec![],
                    timeout: WAIT,
                },
            },
        )
        .unwrap();
        ComponentSelection::new(name)
    };
    let k = builder.build();
    // Take a PSS sample from this same process before activation.
    println!("base");
    io::stdout().flush().unwrap();
    let mut start = String::new();
    io::stdin().read_line(&mut start).unwrap();
    assert_eq!(start.trim(), "start");
    k.set_target(SCOPE, Target::new(&[selection])).unwrap();
    let catalog = k
        .service_named::<ToolCatalog>(SCOPE, name)
        .unwrap()
        .call(|t, _| t.list())
        .unwrap()
        .unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].name, name);
    assert_eq!(catalog[0].input_schema["required"], json!(["text"]));
    let tool = k.service_named::<Tool>(SCOPE, name).unwrap();
    let mut output = io::stdout().lock();
    writeln!(output, "ready").unwrap();
    output.flush().unwrap();
    for (index, line) in io::stdin().lock().lines().enumerate() {
        let call = ToolCall {
            id: format!("call-{index}"),
            name: name.to_owned(),
            arguments: serde_json::from_str(&line.unwrap()).unwrap(),
        };
        let result = tool
            .call(|t, _| t.execute(call, &|| false))
            .unwrap()
            .unwrap();
        assert!(!result.failed && result.code.is_none() && result.data.is_string());
        writeln!(output, "{}", result.data).unwrap();
        output.flush().unwrap();
    }
    k.set_target(SCOPE, Target::from_ids(&[])).unwrap();
    assert!(tool.call(|_, _| ()).is_err());
    // The activation monitor can already be finishing retirement on another
    // thread. Do not count any trial without confirmation that it has ended.
    let deadline = Instant::now() + WAIT;
    loop {
        let removed = k.collect_retired(deadline.saturating_duration_since(Instant::now()));
        assert!(
            removed
                .cleaned
                .iter()
                .all(|c| c.failures.is_empty() && c.task_failures.is_empty())
        );
        if removed.pending == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{:?}",
            removed.pending_retirements
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(host.report().live.is_empty());
    assert_eq!(host.report().unmapped, u64::from(mode == "rust"));
}
