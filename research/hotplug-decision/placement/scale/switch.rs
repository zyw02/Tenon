//! Research-only worker. A trusted test publisher owns the private manifest.
//! One thread processes IPC. Each prepared turn holds its own library selection.
mod catalog;
use aios_native::{Instance, Loader};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

type Snapshot = Vec<(String, Rc<Instance>)>;
type Error = Box<dyn std::error::Error>;
type Plan = Vec<(String, String)>;

fn dispatch(instance: &Instance, method: &str, args: &Value) -> Result<Value, Error> {
    let data = instance.call(method, serde_json::to_vec(args)?, &|| false)?;
    Ok(serde_json::from_slice(&data)?)
}

fn prepare(
    root: &Path,
    loader: &Loader,
    pins: &Value,
    current: &Snapshot,
) -> Result<Snapshot, Error> {
    let plan: Plan = serde_json::from_reader(File::open(root.join("selection.json"))?)?;
    if plan.len() != 32 {
        return Err("unexpected number of library entries".into());
    }
    let mut next = Vec::new();
    for (n, (name, hash)) in plan.into_iter().enumerate() {
        let id = if n == 0 {
            "counter".to_string()
        } else {
            format!("counter{}", n + 1)
        };
        if name != id
            || !pins[&id]
                .as_array()
                .is_some_and(|set| set.contains(&json!(hash)))
        {
            return Err("unknown test ID or hash".into());
        }
        if let Some((old, lib)) = current.get(n)
            && old == &hash
        {
            next.push((hash, lib.clone()));
            continue;
        }
        let file = File::open(root.join(format!("{name}.so")))?;
        // SAFETY: build.py pins only these locally built, reviewed SDK functions.
        // Loader verifies the actual file hash before running the module.
        let candidate = unsafe { loader.load(&id, file, &hash, b"null".to_vec())? };
        if dispatch(&candidate, "describe", &Value::Null)? != json!(["tool"])
            || dispatch(&candidate, "tool.list", &Value::Null)? != json!(catalog::tools(4 * n + 1))
        {
            return Err("changed tool contract".into());
        }
        next.push((hash, Rc::new(candidate)));
    }
    Ok(next)
}

fn main() -> Result<(), Error> {
    let root = PathBuf::from(std::env::args().nth(1).unwrap());
    let approved: Value = serde_json::from_str(include_str!(env!("PL_PINS")))?;
    let loader = Loader::new(32 << 20, 3, Duration::from_secs(4))?;
    let mut active = Rc::new(prepare(&root, &loader, &approved, &vec![])?);
    let mut turns = BTreeMap::<String, Rc<Snapshot>>::new();
    let specs: Vec<Value> = (0..32).flat_map(|n| catalog::tools(4 * n + 1)).collect();
    let routes: BTreeMap<String, usize> = specs
        .iter()
        .enumerate()
        .map(|(n, spec)| (spec["name"].as_str().unwrap().to_string(), n / 4))
        .collect();
    for line in io::stdin().lock().lines() {
        let req: Value = serde_json::from_str(&line?)?;
        let method = req["method"].as_str().unwrap();
        let args = &req["args"];
        let value = match method {
            "describe" => json!(["tool", "turn_tools"]),
            "tool.names" => json!(routes.keys().collect::<Vec<_>>()),
            "tool.list" => json!(specs),
            "tool.prepare" => {
                match prepare(&root, &loader, &approved, &active) {
                    Ok(next) => active = Rc::new(next),
                    Err(err) => std::fs::write(root.join("rejected"), err.to_string())?,
                }
                assert!(turns.insert(args.to_string(), active.clone()).is_none());
                json!(specs)
            }
            "tool.execute_turn" => {
                let selection = turns
                    .get(&args["identity"].to_string())
                    .ok_or("unknown turn")?;
                let call = &args["call"];
                let idx = routes[call["name"].as_str().ok_or("invalid name")?];
                dispatch(&selection[idx].1, "tool.execute", call)?
            }
            "tool.release" => {
                assert!(turns.remove(&args.to_string()).is_some());
                Value::Null
            }
            "shutdown" => {
                assert!(turns.is_empty());
                active = Rc::new(Vec::new());
                assert!(loader.report().live.is_empty());
                Value::Null
            }
            _ => return Err("unexpected request".into()),
        };
        println!("{}", json!({"v":1,"id":req["id"],"value":value}));
        io::stdout().flush()?;
        if method == "shutdown" {
            break;
        }
    }
    Ok(())
}
