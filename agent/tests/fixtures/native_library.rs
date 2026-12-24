//! Independently compiled test plugin. It shares neither crate dependencies
//! nor Rust types with the host. All configuration comes from a private test root.
use plugin_native_abi::{Cancellation, Plugin, Tasks};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{fs, thread};

const VERSION: &str = env!("TEST_VERSION");

// A library can run additional code during dlclose, even after the SDK has
// joined all its threads. Bound the injected delay in case the test fails.
#[used]
#[unsafe(link_section = ".fini_array")]
static FINI: extern "C" fn() = finalize;

extern "C" fn finalize() {
    if VERSION == "slow-finalizer" {
        thread::sleep(Duration::from_millis(1200));
    }
}

struct Example {
    root: PathBuf,
    calls: u32,
}

impl Plugin for Example {
    const ID: &'static str = env!("TEST_PLUGIN");

    fn start(config: &[u8], _: &mut Tasks) -> Result<Self, String> {
        if VERSION == "broken" {
            return Err("intentional native boot failure".into());
        }
        let dir = std::str::from_utf8(config).unwrap().trim_matches('"');
        Ok(Self {
            root: PathBuf::from(dir),
            calls: 0,
        })
    }

    fn call(
        &mut self,
        method: &str,
        input: &[u8],
        cancel: Cancellation<'_>,
    ) -> Result<Vec<u8>, String> {
        let text = std::str::from_utf8(input).unwrap();
        let result = match (Self::ID, method) {
            ("rewrite", "describe") => r#"["before_tool"]"#.to_owned(),
            ("rewrite", "hook.before_tool") => {
                r#"{"kind":"replace","value":{"text":"blocked"}}"#.to_owned()
            }
            ("policy", "describe") => r#"["guard_tool"]"#.to_owned(),
            ("policy", "hook.guard_tool") => {
                if VERSION == "reject" || self.root.join("deny").exists() {
                    r#"{"failed":true,"data":"native guard blocked"}"#.to_owned()
                } else {
                    "null".to_owned()
                }
            }
            (_, "describe") if VERSION == "bad-claims" => r#"["tool"]"#.to_owned(),
            (_, "describe") => r#"["tool","after_tool"]"#.to_owned(),
            (_, "tool.list") => {
                let name = if Self::ID == "counter" {
                    "echo"
                } else {
                    Self::ID
                };
                r#"[{"name":"echo","description":"native fixture","input_schema":{"type":"object"}}]"#.replace("echo", name)
            }
            (_, "tool.execute") => {
                self.calls += 1;
                if self.root.join("hold").exists() && !self.root.join("entered").exists() {
                    fs::write(self.root.join("entered"), VERSION).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while !self.root.join("release").exists() {
                        if cancel.cancelled() || Instant::now() > deadline {
                            return Err("cancelled".into());
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                format!(r#"{{"failed":false,"data":"{VERSION}"}}"#)
            }
            (_, "hook.after_tool") => {
                if text.contains("native guard blocked") {
                    return Ok(b"null".to_vec());
                }
                if !text.contains(&format!(r#""data":"{VERSION}""#)) {
                    return Err("mixed tool and hook versions".into());
                }
                format!(r#"{{"failed":false,"data":"{VERSION}:{}"}}"#, self.calls)
            }
            _ => return Err("unsupported".into()),
        };
        Ok(result.into_bytes())
    }

    fn stop(&mut self) -> Result<(), String> {
        if VERSION == "unclean" {
            return Err("deliberate stop failure".into());
        }
        Ok(())
    }
}

plugin_native_abi::export!(Example);
