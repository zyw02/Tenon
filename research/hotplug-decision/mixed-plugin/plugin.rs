//! One build artifact owns a business rule, a tool and its result check.
//! Only the private test workspace, its sample file and a fixed command are used.
use plugin_native_abi::{Cancellation, Plugin, Tasks};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, thread};

const VERSION: &str = if cfg!(feature = "v2") { "v2" } else { "v1" };
struct Mixed(PathBuf);

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Plugin for Mixed {
    const ID: &'static str = "mixed";

    fn start(config: &[u8], tasks: &mut Tasks) -> Result<Self, String> {
        let root: PathBuf = serde_json::from_slice(config).map_err(err)?;
        let marker = root.join(format!("stopped-{VERSION}"));
        tasks
            .spawn(move |stop| {
                while !stop.cancelled() {
                    thread::sleep(Duration::from_millis(2));
                }
                fs::write(marker, b"done").unwrap();
            })
            .map_err(err)?;
        Ok(Self(root))
    }

    fn call(
        &mut self,
        method: &str,
        input: &[u8],
        cancel: Cancellation<'_>,
    ) -> Result<Vec<u8>, String> {
        let file = self.0.join("sample.txt");
        let reply = match method {
            "describe" => json!(["tool", "guard_tool", "after_tool"]),
            "tool.list" => json!([{"name":"echo","description":"Count lines in the local sample",
                "input_schema":{"type":"object","properties":{"text":{"type":"string"}}}}]),
            "hook.guard_tool" => {
                let limit = if VERSION == "v1" { 16 } else { 8 };
                let size = fs::metadata(&file).map_err(err)?.len();
                if size > limit {
                    json!({"failed":true,"data":{"rule":VERSION,"limit":limit}})
                } else {
                    Value::Null
                }
            }
            "tool.execute" => {
                let input_file = fs::File::open(file).map_err(err)?;
                if VERSION == "v1" && self.0.join("hold").exists() {
                    fs::write(self.0.join("entered"), b"v1").map_err(err)?;
                    let deadline = Instant::now() + Duration::from_secs(12);
                    while !self.0.join("resume").exists() {
                        if cancel.cancelled() || Instant::now() > deadline {
                            return Err("cancelled".into());
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                }
                fs::write(self.0.join(format!("invoked-{VERSION}")), b"called").map_err(err)?;
                let out = Command::new("/usr/bin/wc")
                    .arg("-l")
                    .stdin(input_file)
                    .output()
                    .map_err(err)?;
                if !out.status.success() {
                    return Err("line count failed".into());
                }
                let count = std::str::from_utf8(&out.stdout)
                    .map_err(err)?
                    .trim()
                    .parse::<u64>()
                    .map_err(err)?;
                let score = count * if VERSION == "v1" { 2 } else { 3 };
                json!({"failed":false,"data":{"tool":VERSION,"lines":count,"score":score}})
            }
            "hook.after_tool" => {
                let body: Value = serde_json::from_slice(input).map_err(err)?;
                let mut result = body["outcome"].clone();
                if result["failed"] == true {
                    Value::Null
                } else {
                    if result["data"]["tool"] != VERSION {
                        return Err("tool and hook disagree".into());
                    }
                    result["data"]["hook"] = json!(VERSION);
                    result
                }
            }
            _ => return Err("unsupported".into()),
        };
        serde_json::to_vec(&reply).map_err(err)
    }
}
plugin_native_abi::export!(Mixed);
