//! A single-file Rust worker. Rebuild with AIOS_TOOL_VERSION set to change
//! the compiled code. An optional directory argument enables test barriers.
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let version = option_env!("AIOS_TOOL_VERSION").unwrap_or("local");
    let gate = std::env::args_os().nth(1).map(PathBuf::from);
    let mut calls = 0;
    let pid = std::process::id();
    for line in io::stdin().lock().lines() {
        let frame: Value = serde_json::from_str(&line?)?;
        let method = frame["method"].as_str().ok_or("missing method")?;
        let result = match method {
            "describe" => json!(["tool"]),
            "tool.list" => json!([{
                "name":"echo", "description":"Report the running code version",
                "input_schema":{"type":"object","properties":{"text":{"type":"string"}}}
            }]),
            "tool.execute" => {
                calls += 1;
                if let Some(dir) = &gate
                    && dir.join(format!("hold-{version}")).exists()
                {
                    let program = std::env::current_exe()?;
                    std::fs::write(dir.join("entered"), program.as_os_str().as_encoded_bytes())?;
                    for _ in 0..4000 {
                        if dir.join("release").exists() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    assert!(program.is_file(), "code was reclaimed during a call");
                }
                json!({"failed":false,"data":format!("{version} {pid} {calls}")})
            }
            "shutdown" => {
                if let Some(dir) = &gate {
                    std::fs::write(dir.join(format!("stopped-{pid}")), version)?;
                }
                Value::Null
            }
            _ => return Err(format!("unsupported method {method}").into()),
        };
        println!("{}", json!({"v":1,"id":frame["id"],"value":result}));
        io::stdout().flush()?;
        if method == "shutdown" {
            break;
        }
    }
    Ok(())
}
