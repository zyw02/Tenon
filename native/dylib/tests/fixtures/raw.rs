//! An intentionally wider TEST ONLY surface. The separate dlopen owner in
//! the test pins this library until it has dropped the borrowed data and Arc.
include!("echo.rs");

#[unsafe(no_mangle)]
pub fn raw_for_test() -> std::sync::Arc<dyn Fn() -> &'static str + Send + Sync> {
    std::sync::Arc::new(|| concat!("ordinary Rust closure in ", env!("VERSION")))
}
