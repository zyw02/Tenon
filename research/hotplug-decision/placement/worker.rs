//! Same SDK entry and implementation as the native plugin. The extra code
//! only adapts the local worker protocol for this synchronous benchmark.
#[path = "../../../agent/examples/native_tool.rs"]
mod counter;
use plugin_native_abi::abi::{CALL, Frame, START, STOP};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::atomic::AtomicU8;

fn invoke(op: u32, method: &str, args: &Value, output: &mut [u8]) -> Value {
    let input = serde_json::to_vec(args).unwrap();
    let flag = AtomicU8::new(0);
    let frame = Frame {
        operation: op,
        method: method.as_ptr(),
        method_len: method.len(),
        input: input.as_ptr(),
        input_len: input.len(),
        output: output.as_mut_ptr(),
        capacity: output.len(),
        cancel: flag.as_ptr(),
    };
    // SAFETY: all buffers are disjoint and valid through this one synchronous
    // call. No pointer escapes. One plugin instance on the main worker thread.
    let len = unsafe { counter::aios_native_v1(&frame) };
    assert!(
        len >= 0 && len as usize <= output.len(),
        "unexpected SDK result {len}"
    );
    if len == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&output[..len as usize]).unwrap()
    }
}

fn main() -> io::Result<()> {
    let mut output = vec![0; 1 << 20];
    invoke(START, "", &Value::Null, &mut output);
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let method = request["method"].as_str().expect("method");
        let stop = method == "shutdown";
        let mut result = invoke(
            if stop { STOP } else { CALL },
            method,
            &request["args"],
            &mut output,
        );
        if method == "tool.list" {
            // This synchronous adapter does not propagate in-flight cancellation.
            result[0]["cooperative_cancel"] = false.into();
        }
        println!("{}", json!({"v":1,"id":request["id"],"value":result}));
        io::stdout().flush()?;
        if stop {
            break;
        }
    }
    Ok(())
}
