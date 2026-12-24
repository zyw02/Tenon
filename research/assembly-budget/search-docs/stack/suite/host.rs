//! Standalone local fixture for measuring the three tools sharing one runtime.
use aios_agent::{
    Tool, ToolCall, ToolCatalog,
    adapter::{self, Adapter, Capability, WorkerCommand},
};
use aios_kernel::{ComponentSelection, Kernel, KernelBuilder, Target};
use plugin_dylib_host::{Artifact, Host};
use ring::digest::{SHA256, digest};
use serde_json::json;
use std::{
    env, fs,
    io::{self, BufRead, Write},
    time::{Duration, Instant},
};

const TOOLS: [(&str, &str); 3] = [
    ("search_docs", env!("SEARCH_SHA")),
    ("match_skills", env!("MATCH_SHA")),
    ("tool_stats", env!("STATS_SHA")),
];
const SCOPE: &str = "tools";
const SHARED: &str = "shared-tools";
const WAIT: Duration = Duration::from_secs(5);

const SKILL: &str = "match_skills";

fn fixture(
    dir: &std::path::Path,
    name: &'static str,
    expected: &str,
    cfg: &str,
) -> ComponentSelection<'static> {
    let plugin = dir.join(format!("{name}.so"));
    let sha = digest(&SHA256, &fs::read(&plugin).unwrap());
    let actual: String = sha.as_ref().iter().map(|x| format!("{x:02x}")).collect();
    assert_eq!(actual, expected);
    // SAFETY: these pinned local fixtures use this build's SDK and std. They
    // read the supplied snapshots and leave no pending work or callbacks.
    let artifact =
        unsafe { Artifact::approved(plugin, sha.as_ref().try_into().unwrap(), cfg.to_owned()) };
    ComponentSelection::configured_value(name, artifact)
}

fn collect(k: &Kernel) {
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
}

fn main() {
    let path = env::current_dir().unwrap();
    let mode = env::args().nth(1).unwrap();
    let sources = env::args().skip(2).collect::<Vec<_>>();
    assert_eq!(sources.len(), TOOLS.len());
    let mut builder = KernelBuilder::new();
    let host = Host::new(4 << 20, 2, WAIT).unwrap();
    assert!(matches!(mode.as_str(), "dylib" | "ts-worker" | "mixed"));
    let mixed = mode == "mixed";
    let mut selections = Vec::new();
    let mut names = Vec::new();
    if mode != "ts-worker" {
        for ((name, expected), config) in TOOLS.into_iter().zip(&sources) {
            host.register_agent_text_tool(&mut builder, name, false)
                .unwrap();
            if mixed && name == SKILL {
                continue;
            }
            selections.push(fixture(&path, name, expected, config));
            names.push(name);
        }
    }
    if mode != "dylib" {
        let mut args = vec![path.join("worker.mjs").to_str().unwrap().to_owned()];
        if mixed {
            args.extend(["--catalog".to_owned(), sources[1].clone()]);
        } else {
            args.extend(sources.iter().cloned());
        }
        names.push(SHARED);
        adapter::register(
            &mut builder,
            Adapter {
                component: SHARED,
                binding: SHARED,
                capabilities: [Capability::Tool].into_iter().collect(),
                delegate_external_tools: Default::default(),
                command: WorkerCommand {
                    program: path.join("node"),
                    args,
                    env: vec![],
                    timeout: WAIT,
                },
            },
        )
        .unwrap();
        selections.push(ComponentSelection::new(SHARED));
    }
    let k = builder.build();
    k.set_target(SCOPE, Target::new(&selections)).unwrap();
    let mut tools = std::collections::BTreeMap::new();
    for selected in names {
        let catalog = k
            .service_named::<ToolCatalog>(SCOPE, selected)
            .unwrap()
            .call(|t, _| t.list())
            .unwrap()
            .unwrap();
        for spec in catalog {
            assert_eq!(spec.input_schema["required"], json!(["text"]));
            let service = k.service_named::<Tool>(SCOPE, selected).unwrap();
            assert!(tools.insert(spec.name, service).is_none());
        }
    }
    assert_eq!(tools.len(), TOOLS.len());
    for (name, _) in TOOLS {
        assert!(tools.contains_key(name));
    }

    let mut switched = false;
    let mut output = io::stdout().lock();
    for (index, line) in io::stdin().lock().lines().enumerate() {
        let mut args: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let name = args
            .as_object_mut()
            .unwrap()
            .remove("name")
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
        if name == "replace_skill" {
            assert!(mixed && !switched);
            let previous = host.report().live;
            assert_eq!(previous.len(), 2);
            // Simulate the delivery of the new library only when replacing the tool.
            // No version of the skill was loaded in Rust at startup in this profile.
            let replacement = path.parent().unwrap().join("dylib");
            selections.pop().unwrap();
            selections.push(fixture(&replacement, SKILL, env!("MATCH_SHA"), &sources[1]));
            k.set_target(SCOPE, Target::new(&selections)).unwrap();
            collect(&k);
            let old = tools.remove(SKILL).unwrap();
            assert!(old.call(|_, _| ()).is_err());
            assert!(k.service_named::<Tool>(SCOPE, SHARED).is_none());
            tools.insert(
                SKILL.to_owned(),
                k.service_named::<Tool>(SCOPE, SKILL).unwrap(),
            );
            let current = host.report().live;
            assert_eq!(current.len(), 3);
            for entry in previous {
                assert!(
                    current
                        .iter()
                        .any(|new| new.name == entry.name && new.serial == entry.serial)
                );
            }
            switched = true;
            writeln!(output, "\"replaced\"").unwrap();
            output.flush().unwrap();
            continue;
        }
        let tool = &tools[&name];
        let call = ToolCall {
            id: format!("call-{index}"),
            name,
            arguments: args,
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
    assert!(tools.values().all(|tool| tool.call(|_, _| ()).is_err()));
    collect(&k);
    assert!(host.report().live.is_empty());
    let expected = match mode.as_str() {
        "dylib" => 3,
        "mixed" if switched => 3,
        "mixed" => 2,
        _ => 0,
    };
    assert_eq!(host.report().unmapped, expected);
}
