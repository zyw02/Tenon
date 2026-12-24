//! Invoke the real AIOS named tool service. No model, CLI or network in the clock.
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
    time::{Duration, Instant},
};

const NAME: &str = "search_docs";
const SCOPE: &str = "documents";
const WAIT: Duration = Duration::from_secs(5);

fn main() {
    let path = env::current_dir().unwrap();
    let docs = path.join("docs").to_str().unwrap().to_owned();
    let mode = env::args().nth(1).unwrap();
    let count: usize = env::args().nth(2).unwrap().parse().unwrap();
    let queries: Vec<(String, String)> =
        serde_json::from_slice(&fs::read("queries.json").unwrap()).unwrap();
    let mut builder = KernelBuilder::new();
    let host = Host::new(4 << 20, 2, WAIT).unwrap();
    let selection = if mode == "dylib" {
        let plugin = path.join("search_docs.so");
        let sha = digest(&SHA256, &fs::read(&plugin).unwrap());
        let actual: String = sha.as_ref().iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(actual, env!("SEARCH_SHA"));
        // SAFETY: pinned local fixture linked to this exact SDK and std. Search
        // reads only an isolated document snapshot and leaves no pending work.
        let file = unsafe { Artifact::approved(plugin, sha.as_ref().try_into().unwrap(), docs) };
        host.register_agent_text_tool(&mut builder, NAME, false)
            .unwrap();
        ComponentSelection::configured_value(NAME, file)
    } else {
        let (program, args) = match mode.as_str() {
            "rust-worker" => (path.join("doc-search-worker"), vec![docs]),
            "ts-worker" => (
                env::var_os("NODE").unwrap().into(),
                vec![path.join("worker.js").to_str().unwrap().into(), docs],
            ),
            _ => panic!("unknown mode"),
        };
        adapter::register(
            &mut builder,
            Adapter {
                component: NAME,
                binding: NAME,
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
        ComponentSelection::new(NAME)
    };
    let k = builder.build();
    k.set_target(SCOPE, Target::new(&[selection])).unwrap();
    let catalog = k
        .service_named::<ToolCatalog>(SCOPE, NAME)
        .unwrap()
        .call(|t, _| t.list())
        .unwrap()
        .unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].name, NAME);
    assert_eq!(catalog[0].input_schema["required"], json!(["text"]));
    let tool = k.service_named::<Tool>(SCOPE, NAME).unwrap();
    let invoke = |index: usize, text: &str, expected: &str| {
        let call = ToolCall {
            id: format!("call-{index}"),
            name: NAME.to_owned(),
            arguments: json!({"text":text}),
        };
        let begin = Instant::now();
        let result = tool
            .call(|t, _| t.execute(call, &|| false))
            .unwrap()
            .unwrap();
        let elapsed = begin.elapsed().as_nanos();
        assert!(!result.failed && result.code.is_none());
        assert_eq!(result.data.as_str(), Some(expected));
        elapsed
    };
    for (i, (q, result)) in queries.iter().enumerate() {
        invoke(i, q, result);
    }
    let bad_call = ToolCall {
        id: "bad".into(),
        name: NAME.into(),
        arguments: json!({"text":""}),
    };
    assert!(
        tool.call(|t, _| t.execute(bad_call, &|| false))
            .unwrap()
            .is_err()
    );
    let (q, expected) = &queries[0];
    let warm = 48;
    let mut times = Vec::with_capacity(count);
    for i in 0..warm + count {
        let elapsed = invoke(queries.len() + i, q, expected);
        if i >= warm {
            times.push(elapsed);
        }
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
    assert_eq!(host.report().unmapped, u64::from(mode == "dylib"));
    println!("{}", serde_json::to_string(&times).unwrap());
}
