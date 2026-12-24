//! Local test fixture for the single-tool export. No dynamic linker or CLI.
use plugin_native_abi::abi;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::atomic::AtomicU8;
use text_tool_sdk::{Result, TextTool};

pub enum Decision<T> {
    Allowed(T),
    Denied,
}

fn invoke(op: u32, method: &str, data: &[u8], cancelled: bool) -> Result<Vec<u8>> {
    let mut reply = vec![0; 1 << 20];
    let flag = AtomicU8::new(u8::from(cancelled));
    let frame = abi::Frame {
        operation: op,
        method: method.as_ptr(),
        method_len: method.len(),
        input: data.as_ptr(),
        input_len: data.len(),
        output: reply.as_mut_ptr(),
        capacity: reply.len(),
        cancel: flag.as_ptr(),
    };
    // SAFETY: the test links the SDK export directly. Input and method are
    // read-only, reply is separate, and all storage lives until the call returns.
    let n = unsafe { crate::aios_native_v1(&frame) };
    if n == abi::PANIC || n == abi::INVALID || n == abi::OVERFLOW {
        return Err(format!("SDK call failed with status {n}").into());
    }
    if n < 0 {
        return Err(String::from_utf8(reply[..(!n) as usize].to_vec())?.into());
    }
    reply.truncate(n as usize);
    Ok(reply)
}

fn call(method: &str, data: Value, cancelled: bool) -> Result<Value> {
    let result = invoke(abi::CALL, method, &serde_json::to_vec(&data)?, cancelled)?;
    Ok(serde_json::from_slice(&result)?)
}

// Match the SDK's single-owner thread. All four operations are synchronous.
// Stop even after a failed start or a rejected tool.
pub fn run<T: TextTool>(
    config: &T::Config,
    text: &str,
    cancelled: bool,
) -> Result<Decision<T::Output>>
where
    T::Config: Serialize,
{
    let id = invoke(abi::IDENTIFY, "", &[], false)?;
    if id != T::ID.as_bytes() {
        return Err("wrong plugin ID".into());
    }
    let result = (|| {
        invoke(abi::START, "", &serde_json::to_vec(config)?, false)?;
        let invocation = json!({"id":"local","name":T::NAME,"arguments":{"text":text}});
        let guard = call("hook.guard_tool", json!({"call":invocation}), false)?;
        if !guard.is_null() {
            if guard["failed"] != true {
                return Err("unexpected guard response".into());
            }
            return Ok(Decision::Denied);
        }
        let result = call("tool.execute", invocation.clone(), cancelled)?;
        let after = call(
            "hook.after_tool",
            json!({"call":invocation,"outcome":result}),
            false,
        )?;
        let mut outcome = if after.is_null() { result } else { after };
        if outcome["failed"] != false {
            return Err("tool or post-hook failed".into());
        }
        Ok(Decision::Allowed(serde_json::from_value(
            outcome["data"].take(),
        )?))
    })();
    invoke(abi::STOP, "", &[], false)?;
    result
}
