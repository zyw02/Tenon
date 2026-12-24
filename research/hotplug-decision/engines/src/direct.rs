//! Speed control for a reviewed function only. Not a safe general loader.
use libloading::Library;
type Run = unsafe extern "C" fn(*const u8, usize) -> u64;
pub struct Backend {
    run: Run,
    _library: Library,
}
impl Backend {
    pub fn start(_: &str) -> Self {
        super::check_file("guest.so");
        // SAFETY: checked test fixture in our private, immutable staging directory.
        // No competing writer. The library handle outlives every function call.
        let library = unsafe { Library::new("./guest.so") }.unwrap();
        // SAFETY: signature is declared in payload/src/lib.rs. Never lent out.
        let run = unsafe { *library.get::<Run>(b"run").unwrap() };
        Self {
            run,
            _library: library,
        }
    }
    pub fn call(&mut self, data: &[u8]) -> Result<u64, String> {
        // SAFETY: reviewed no-retention routine. Valid borrow until the return.
        Ok(unsafe { (self.run)(data.as_ptr(), data.len()) })
    }
}
