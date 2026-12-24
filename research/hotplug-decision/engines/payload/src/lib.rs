//! One reviewed test payload. DLL export and AIOS SDK share this source.
#[path = "../../src/work.rs"]
mod work;
const LIMIT: usize = 270_336;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use plugin_native_abi::{Cancellation, Plugin, Tasks};
    struct Example;
    impl Plugin for Example {
        const ID: &'static str = "bench";
        fn start(_: &[u8], _: &mut Tasks) -> Result<Self, String> {
            Ok(Self)
        }
        fn call(
            &mut self,
            method: &str,
            frame: &[u8],
            _: Cancellation<'_>,
        ) -> Result<Vec<u8>, String> {
            if method != "call" {
                return Err("unknown method".into());
            }
            Ok(super::work::run(frame, super::work::observed)
                .to_le_bytes()
                .to_vec())
        }
    }
    plugin_native_abi::export!(Example);
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    #[link(wasm_import_module = "$root")]
    unsafe extern "C" {
        fn observe(value: u32) -> u32;
    }

    pub fn read(n: u32) -> u32 {
        // SAFETY: linked only to the matching, non-reentrant host function.
        unsafe { observe(n) }
    }

    // One list<u8> input per synchronous call. The memory is owned by the
    // instance. No nested calls, returned lists or retained input pointers.
    static mut INPUT: [u8; super::LIMIT] = [0; super::LIMIT];
    #[unsafe(no_mangle)]
    pub extern "C" fn cabi_realloc(old: u32, old_size: u32, align: u32, size: u32) -> u32 {
        assert_eq!((old, old_size, align), (0, 0, 1));
        assert!(size as usize <= super::LIMIT);
        (&raw mut INPUT) as u32
    }

    pub fn check(key: u8) -> u64 {
        match key {
            6 => u64::from(read(u32::MAX)),
            7 => {
                let mut sum = 1u64;
                for i in 0..10_000_000u64 {
                    sum = sum.rotate_left(3).wrapping_add(i);
                }
                std::hint::black_box(sum)
            }
            8 => core::arch::wasm32::unreachable(),
            9 => u64::from(std::fs::metadata(".").is_err()),
            10 => std::thread::spawn(|| 1).join().unwrap(),
            11 => u64::from(core::arch::wasm32::memory_grow::<0>(256) == usize::MAX),
            12 => u64::from(
                std::process::Command::new("aios-no-such-command")
                    .status()
                    .is_err(),
            ),
            _ => unreachable!(),
        }
    }
}

/// # Safety
/// The reviewed caller keeps a valid immutable slice alive until this returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn run(ptr: *const u8, len: usize) -> u64 {
    assert!(len > 0 && len <= LIMIT);
    // SAFETY: the caller lends one readable, contiguous input. No pointer escapes.
    let frame = unsafe { std::slice::from_raw_parts(ptr, len) };
    #[cfg(target_arch = "wasm32")]
    {
        if frame[0] >= 6 {
            return wasm::check(frame[0]);
        }
        work::run(frame, wasm::read)
    }
    #[cfg(not(target_arch = "wasm32"))]
    work::run(frame, work::observed)
}
