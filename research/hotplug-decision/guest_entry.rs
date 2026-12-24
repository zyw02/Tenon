// Included in the experimental wasm32 build in place of the native-only
// export macro. All ABI references are constructed *inside* the guest.
const LIMIT: usize = 1 << 20;
static mut IN: [u8; LIMIT] = [0; LIMIT];
static mut OUT: [u8; LIMIT] = [0; LIMIT];

#[unsafe(no_mangle)]
pub extern "C" fn request_ptr() -> *mut u8 {
    (&raw mut IN).cast()
}
#[unsafe(no_mangle)]
pub extern "C" fn reply_ptr() -> *mut u8 {
    (&raw mut OUT).cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn aios_test_guest(kind: u32, size: usize) -> isize {
    use plugin_native_abi::abi;
    std::thread_local! {
        static SLOT: std::cell::RefCell<Option<abi::Slot<Counter>>> =
            const { std::cell::RefCell::new(None) };
    }
    assert!(size <= LIMIT);
    let (operation, method) = match kind {
        0 => (abi::IDENTIFY, ""),
        1 => (abi::START, ""),
        2 => (abi::CALL, "describe"),
        3 => (abi::CALL, "tool.list"),
        4 => (abi::CALL, "hook.guard_tool"),
        5 => (abi::CALL, "tool.execute"),
        6 => (abi::STOP, ""),
        _ => return abi::INVALID,
    };
    let flag = std::sync::atomic::AtomicU8::new(0);
    let frame = abi::Frame {
        operation,
        method: method.as_ptr(),
        method_len: method.len(),
        input: request_ptr(),
        input_len: size,
        output: reply_ptr(),
        capacity: LIMIT,
        cancel: flag.as_ptr(),
    };
    // SAFETY: no imports, no re-entry, disjoint fixed buffers, local atomic
    // lives through the synchronous call. Guest panics trap the entire call.
    unsafe { abi::entry::<Counter>(&SLOT, &frame) }
}
