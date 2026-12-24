//! Trusted test fixture only. No generated code is admitted to the native loader.
use plugin_native_abi::{Cancellation, Plugin, Tasks};
#[path = "../policy.rs"]
mod routing;

struct Router;
impl Plugin for Router {
    const ID: &'static str = "routing";
    fn start(_config: &[u8], _tasks: &mut Tasks) -> Result<Self, String> {
        Ok(Self)
    }
    fn call(&mut self, method: &str, input: &[u8], _: Cancellation<'_>) -> Result<Vec<u8>, String> {
        if method != "rank" {
            return Err("unsupported".into());
        }
        let word = u64::from_le_bytes(input.try_into().map_err(|_| "invalid input")?);
        Ok(routing::select::<{ cfg!(revised) }>(word)
            .to_le_bytes()
            .to_vec())
    }
}
plugin_native_abi::export!(Router);
