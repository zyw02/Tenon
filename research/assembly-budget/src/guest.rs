mod work;
static mut INPUT: [u8; 65536] = [0; 65536];
#[unsafe(no_mangle)]
pub extern "C" fn buffer() -> *mut u8 {
    (&raw mut INPUT).cast()
}
#[unsafe(no_mangle)]
pub extern "C" fn run(len: u32) -> u32 {
    assert!(len <= 65536);
    // SAFETY: private fixed-size Wasm buffer. One call at a time, no imports.
    work::checksum(unsafe { std::slice::from_raw_parts(buffer(), len as usize) })
}
