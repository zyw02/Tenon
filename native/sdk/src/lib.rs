//! SDK for trusted, unloadable Rust cdylibs. A plugin owns its values on one
//! host-created thread. Borrowed byte buffers never outlive a synchronous call.
//! Use Tasks for background work. No detached threads, callbacks retained by
//! other libraries, global hooks, or process-wide state pointing into this DSO.
#![deny(unsafe_op_in_unsafe_fn)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread::{self, JoinHandle};

/// Nothing with a Rust destructor, allocator or vtable crosses the ABI.
pub trait Plugin: Sized + 'static {
    const ID: &'static str;

    fn start(config: &[u8], tasks: &mut Tasks) -> Result<Self, String>;
    fn call(
        &mut self,
        method: &str,
        input: &[u8],
        cancel: Cancellation<'_>,
    ) -> Result<Vec<u8>, String>;

    /// Runs after all registered tasks have returned and before Self is dropped.
    fn stop(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct Cancellation<'a>(&'a AtomicU8);

impl Cancellation<'_> {
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }
}

pub struct StopToken(Arc<AtomicBool>);

impl StopToken {
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub struct Tasks {
    stopping: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Tasks {
    // Keep the registry owned by the SDK. Plugin code receives a borrow and
    // cannot use mem::take to detach the set of join handles.
    fn new() -> Self {
        Self {
            stopping: Arc::default(),
            threads: Vec::new(),
        }
    }

    /// The SDK retains the handle. Dropping a plugin must never detach a task.
    pub fn spawn(&mut self, work: impl FnOnce(StopToken) + Send + 'static) -> std::io::Result<()> {
        let token = StopToken(self.stopping.clone());
        self.threads.reserve(1);
        self.threads
            .push(thread::Builder::new().spawn(move || work(token))?);
        Ok(())
    }

    fn drain(&mut self) -> bool {
        self.stopping.store(true, Ordering::Release);
        let mut ok = true;
        for task in self.threads.drain(..) {
            ok &= task.join().is_ok();
        }
        ok
    }
}

impl Drop for Tasks {
    fn drop(&mut self) {
        self.drain();
    }
}

/// Both sides compile this data-only contract independently. Increment the
/// exported symbol suffix for any incompatible layout or semantics change.
#[doc(hidden)]
pub mod abi {
    use super::{AtomicU8, Cancellation, Plugin, Tasks};
    use std::cell::RefCell;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::thread::LocalKey;

    pub const IDENTIFY: u32 = 1;
    pub const START: u32 = 2;
    pub const CALL: u32 = 3;
    pub const STOP: u32 = 4;
    pub const PANIC: isize = isize::MIN;
    pub const OVERFLOW: isize = isize::MIN + 1;
    pub const INVALID: isize = isize::MIN + 2;
    pub const SYMBOL: &std::ffi::CStr = c"aios_native_v1";

    #[repr(C)]
    pub struct Frame {
        pub operation: u32,
        pub method: *const u8,
        pub method_len: usize,
        pub input: *const u8,
        pub input_len: usize,
        pub output: *mut u8,
        pub capacity: usize,
        pub cancel: *mut u8,
    }

    pub type Entry = unsafe extern "C" fn(*const Frame) -> isize;

    pub struct Slot<P> {
        tasks: Tasks,
        plugin: Option<P>,
        interrupted: bool,
    }

    impl<P: Plugin> Slot<P> {
        fn dispatch(
            slot: &mut Option<Self>,
            op: u32,
            method: &str,
            input: &[u8],
            cancel: Cancellation<'_>,
        ) -> Result<Vec<u8>, String> {
            match op {
                IDENTIFY => Ok(P::ID.as_bytes().to_vec()),
                START if slot.is_none() => {
                    // Keep the task list reachable even when startup fails or panics.
                    let owner = slot.insert(Self {
                        tasks: Tasks::new(),
                        plugin: None,
                        interrupted: false,
                    });
                    owner.plugin = Some(P::start(input, &mut owner.tasks)?);
                    Ok(Vec::new())
                }
                CALL => {
                    let owner = slot.as_mut().ok_or("instance is not running")?;
                    if owner.interrupted {
                        return Err("native plugin requires replacement after panic".into());
                    }
                    let plugin = owner.plugin.as_mut().ok_or("instance is not running")?;
                    // If the call unwinds, never invoke another operation against
                    // potentially inconsistent state. STOP remains available.
                    owner.interrupted = true;
                    let result = plugin.call(method, input, cancel);
                    owner.interrupted = false;
                    result
                }
                STOP => {
                    if let Some(mut owner) = slot.take() {
                        let joined = owner.tasks.drain();
                        if let Some(mut plugin) = owner.plugin.take() {
                            plugin.stop()?;
                        }
                        if !joined {
                            return Err("native background task panicked".into());
                        }
                    }
                    Ok(Vec::new())
                }
                _ => Err("unsupported native operation".into()),
            }
        }
    }

    /// # Safety
    /// The caller supplies valid, non-overlapping buffers and a live atomic
    /// cancellation flag for this call. No references are stored after return.
    pub unsafe fn entry<P: Plugin>(
        tls: &'static LocalKey<RefCell<Option<Slot<P>>>>,
        frame: *const Frame,
    ) -> isize {
        let result = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: guaranteed by the ABI's synchronous call contract.
            let frame = unsafe { &*frame };
            let (method, input, flag) = unsafe {
                (
                    std::slice::from_raw_parts(frame.method, frame.method_len),
                    std::slice::from_raw_parts(frame.input, frame.input_len),
                    AtomicU8::from_ptr(frame.cancel),
                )
            };
            let Ok(method) = std::str::from_utf8(method) else {
                return INVALID;
            };
            let response = tls.with(|slot| {
                Slot::dispatch(
                    &mut slot.borrow_mut(),
                    frame.operation,
                    method,
                    input,
                    Cancellation(flag),
                )
            });
            let (bytes, error) = match response {
                Ok(bytes) => (bytes, false),
                Err(message) => (message.into_bytes(), true),
            };
            if bytes.len() > frame.capacity {
                return OVERFLOW;
            }
            // SAFETY: the initialized result is copied into host-owned storage.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), frame.output, bytes.len()) };
            if error {
                -1 - bytes.len() as isize
            } else {
                bytes.len() as isize
            }
        }));
        match result {
            Ok(code) => code,
            Err(payload) => {
                // A custom panic payload can itself panic in Drop. Never let an
                // unwind escape this ABI, even for a broken plugin.
                if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
                    std::mem::forget(second);
                }
                PANIC
            }
        }
    }
}

/// Export one plugin entry point in a cdylib. Compile with panic=unwind.
#[macro_export]
macro_rules! export {
    ($plugin:ty) => {
        #[cfg(panic = "abort")]
        compile_error!("native plugin SDK requires panic=unwind");

        /// # Safety
        /// Only the AIOS v1 host may enter this function on the instance thread.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn aios_native_v1(frame: *const $crate::abi::Frame) -> isize {
            ::std::thread_local! {
                static SLOT: ::std::cell::RefCell<Option<$crate::abi::Slot<$plugin>>> =
                    const { ::std::cell::RefCell::new(None) };
            }
            // SAFETY: the v1 caller owns the frame for the duration of this call.
            unsafe { $crate::abi::entry::<$plugin>(&SLOT, frame) }
        }
    };
}
