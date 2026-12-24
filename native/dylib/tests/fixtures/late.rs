include!("echo.rs");

// The ELF finalizer itself uses the OS ABI. The plugin factory uses Rust.
extern "C" fn finish_slowly() {
    std::thread::sleep(std::time::Duration::from_millis(850));
}
#[used]
#[unsafe(link_section = ".fini_array")]
static DELAY: extern "C" fn() = finish_slowly;
