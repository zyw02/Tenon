// Research-only host. Each .so is a locally built instance of the same
// reviewed Counter fixture, identified by ID and a pinned SHA-256 digest.
use aios_native::{Instance, Loader};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

fn dispatch(plugin: &Instance, method: &str, input: &Value) -> Value {
    let bytes = serde_json::to_vec(input).unwrap();
    let out = plugin.call(method, bytes, &|| false).unwrap();
    serde_json::from_slice(&out).unwrap()
}

fn main() -> io::Result<()> {
    let path = PathBuf::from(std::env::args().nth(1).unwrap());
    let approved: Value = serde_json::from_str(include_str!(env!("PL_PINS"))).unwrap();
    let members: Vec<(String, String)> = serde_json::from_reader(File::open(&path)?)?;
    assert!((1..=8).contains(&members.len()));
    let loader = Loader::new(16 << 20, 1, Duration::from_secs(4)).unwrap();
    let mut services = Vec::new();
    let mut tools = Vec::new();
    for (id, digest) in members {
        assert!(
            approved[&id]
                .as_array()
                .unwrap()
                .contains(&Value::String(digest.clone()))
        );
        let file = File::open(path.with_file_name(format!("{id}.so")))?;
        // SAFETY: these locally generated SDK fixtures alone are permitted.
        // The loader verifies the actual bytes before running any initializer.
        let plugin = unsafe { loader.load(&id, file, &digest, b"null".to_vec()) }.unwrap();
        assert_eq!(
            dispatch(&plugin, "describe", &Value::Null),
            json!(["tool", "guard_tool"])
        );
        let mut spec = dispatch(&plugin, "tool.list", &Value::Null);
        assert_eq!(spec.as_array().unwrap().len(), 1);
        // The synchronous test bridge does not relay live cancellation.
        spec[0]["cooperative_cancel"] = false.into();
        let name = spec[0]["name"].as_str().unwrap().to_owned();
        tools.push(spec[0].take());
        services.push((name, plugin));
    }
    for line in io::stdin().lock().lines() {
        let f: Value = serde_json::from_str(&line?)?;
        let method = f["method"].as_str().unwrap();
        let input = &f["args"];
        let result = match method {
            "describe" => json!(["tool", "guard_tool"]),
            "tool.list" => json!(tools),
            "tool.execute" => {
                let (_, svc) = services
                    .iter()
                    .find(|(n, _)| input["name"] == n.as_str())
                    .unwrap();
                dispatch(svc, method, input)
            }
            "hook.guard_tool" => {
                let mut answer = Value::Null;
                for (_, svc) in &services {
                    answer = dispatch(svc, method, input);
                    if !answer.is_null() {
                        break;
                    }
                }
                answer
            }
            "shutdown" => {
                for (_, svc) in services.drain(..).rev() {
                    svc.shutdown().unwrap();
                }
                assert!(loader.report().live.is_empty());
                Value::Null
            }
            _ => panic!("unexpected request"),
        };
        println!("{}", json!({"v":1,"id":f["id"],"value":result}));
        io::stdout().flush()?;
        if method == "shutdown" {
            break;
        }
    }
    Ok(())
}
