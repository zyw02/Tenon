#![no_std]
#[cfg(not(any(spin, oversized, capability, bad_output)))]
#[path = "../policy.rs"]
mod routing;
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

// One intentionally ungranted capability. The host must reject the module
// before instantiation, so this function can never be called.
#[cfg(capability)]
#[link(wasm_import_module = "extra")]
unsafe extern "C" {
    fn read_workspace() -> u32;
}

#[unsafe(no_mangle)]
pub extern "C" fn rank(_word: u64) -> u32 {
    #[cfg(capability)]
    unsafe {
        read_workspace()
    }
    #[cfg(spin)]
    loop {
        core::hint::spin_loop()
    }
    #[cfg(oversized)]
    {
        core::arch::wasm32::memory_grow::<0>(8) as u32
    }
    #[cfg(bad_output)]
    {
        17
    }
    #[cfg(not(any(spin, oversized, capability, bad_output)))]
    {
        routing::select::<{ cfg!(revised) }>(_word)
    }
}
