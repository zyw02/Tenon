//! Exercise the unchanged Rust SDK from a Rust command, on Linux and two WASI targets.
//! This tests business operations, not the production dynamic library loader.
use plugin_native_abi::{Cancellation, Plugin, Tasks};
use std::io;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(export_check))]
use {plugin_native_abi::abi, std::cell::RefCell, std::sync::atomic::AtomicU8};

static RAN: AtomicBool = AtomicBool::new(false);

fn report<T>(outcome: io::Result<T>) -> Result<T, String> {
    outcome.map_err(|e| format!("{:?}: {e}", e.kind()))
}

struct Probe;
impl Plugin for Probe {
    const ID: &'static str = "test-only";
    fn start(input: &[u8], tasks: &mut Tasks) -> Result<Self, String> {
        match input {
            b"compute" => {
                let mut scores = [7, 1, 5, 9];
                scores.sort_unstable();
                assert_eq!(scores, [1, 5, 7, 9]);
            }
            b"file" => {
                let contents = report(std::fs::read("data/input"))?;
                assert_eq!(contents, b"AIOS");
            }
            b"background" => {
                report(tasks.spawn(|_| RAN.store(true, Ordering::Release)))?;
            }
            b"subprocess" => {
                // Check visibility before testing command execution.
                assert!(report(std::fs::metadata("data/echo"))?.is_file());
                let child = report(Command::new("data/echo").arg("AIOS").output())?;
                assert!(child.status.success());
                assert_eq!(child.stdout, b"AIOS\n");
            }
            _ => return Err("unknown probe".to_string()),
        }
        Ok(Self)
    }
    fn call(&mut self, _: &str, _: &[u8], _: Cancellation<'_>) -> Result<Vec<u8>, String> {
        Err("no calls".to_owned())
    }
}

#[cfg(export_check)]
plugin_native_abi::export!(Probe);

#[cfg(not(export_check))]
thread_local! {
    static SLOT: RefCell<Option<abi::Slot<Probe>>> = const { RefCell::new(None) };
}

#[cfg(not(export_check))]
fn drive(op: u32, input: &[u8]) -> Result<(), String> {
    let mut output = [0u8; 1024];
    let cancel = AtomicU8::new(0);
    let frame = abi::Frame {
        operation: op,
        method: b"".as_ptr(),
        method_len: 0,
        input: input.as_ptr(),
        input_len: input.len(),
        output: output.as_mut_ptr(),
        capacity: output.len(),
        cancel: cancel.as_ptr(),
    };
    // SAFETY: all buffers and the flag live through the synchronous call.
    // Mutable storage is local and disjoint from the input. No pointer escapes.
    let size = unsafe { abi::entry::<Probe>(&SLOT, &frame) };
    if size == 0 {
        return Ok(());
    }
    assert!((-1025..=-1).contains(&size), "unexpected SDK status {size}");
    Err(String::from_utf8(output[..(!size) as usize].to_vec()).unwrap())
}

#[cfg(not(export_check))]
fn main() {
    let test = std::env::args().nth(1).unwrap();
    let result = drive(abi::START, test.as_bytes());
    drive(abi::STOP, &[]).unwrap();
    if test == "background" && result.is_ok() {
        assert!(RAN.load(Ordering::Acquire));
    }
    match result {
        Ok(()) => println!("ok"),
        Err(e) => println!("error {e}"),
    }
}
