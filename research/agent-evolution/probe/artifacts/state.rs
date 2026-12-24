//! Two scopes using these exact bytes must never share writable state.
#![no_std]
use core::sync::atomic::{AtomicU32, Ordering};
static COUNT: AtomicU32 = AtomicU32::new(0);

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

#[unsafe(no_mangle)]
pub extern "C" fn rank(_: u64) -> u32 {
    COUNT.fetch_add(1, Ordering::Relaxed) % 4
}
