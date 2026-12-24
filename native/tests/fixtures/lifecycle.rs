//! Builds as a separate cdylib without linking the host or the microkernel.
use plugin_native_abi::{Cancellation, Plugin, Tasks};
use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn record(root: &Path, event: &str) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("events"))
        .unwrap();
    writeln!(file, "{event}").unwrap();
}

fn hold(root: &Path, flag: &str) {
    if !root.join(flag).exists() {
        return;
    }
    let start = Instant::now();
    while !root.join("resume").exists() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct Finalizer(PathBuf);
impl Drop for Finalizer {
    fn drop(&mut self) {
        hold(&self.0, "hold-tls");
        record(&self.0, "tls");
    }
}

thread_local! {
    static LOCAL: RefCell<Option<Finalizer>> = const { RefCell::new(None) };
}

struct Probe(PathBuf);

impl Plugin for Probe {
    const ID: &'static str = "fixture";
    fn start(config: &[u8], tasks: &mut Tasks) -> Result<Self, String> {
        let root = PathBuf::from(std::str::from_utf8(config).unwrap());
        LOCAL.with(|local| *local.borrow_mut() = Some(Finalizer(root.clone())));
        let work = root.clone();
        tasks
            .spawn(move |stop| {
                while !stop.cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                record(&work, "task");
                if work.join("panic-task").exists() {
                    panic!("fixture background task panic");
                }
            })
            .unwrap();
        hold(&root, "hold-start");
        if root.join("fail-start").exists() {
            return Err("start rejected".into());
        }
        Ok(Probe(root))
    }

    fn call(
        &mut self,
        method: &str,
        input: &[u8],
        cancel: Cancellation<'_>,
    ) -> Result<Vec<u8>, String> {
        match method {
            "echo" => Ok(input.to_vec()),
            "wait" => {
                fs::write(self.0.join("entered"), b"x").unwrap();
                while !cancel.cancelled() && !self.0.join("resume").exists() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                record(&self.0, "return");
                Ok(if cancel.cancelled() {
                    b"cancelled".to_vec()
                } else {
                    input.to_vec()
                })
            }
            "panic" => panic!("fixture call panic"),
            "large" => Ok(vec![0; 1024 * 1024 + 1]),
            _ => Err("unsupported".into()),
        }
    }

    fn stop(&mut self) -> Result<(), String> {
        record(&self.0, "stop");
        hold(&self.0, "hold-stop");
        if self.0.join("fail-stop").exists() {
            return Err("stop failed".into());
        }
        Ok(())
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        record(&self.0, "drop");
    }
}

plugin_native_abi::export!(Probe);
