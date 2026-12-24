use super::Result;
use std::time::Duration;
pub struct Host(aios_native::Loader);
pub struct Instance(aios_native::Instance);

impl Host {
    pub fn new() -> Result<Self> {
        Ok(Self(aios_native::Loader::new(
            16 * 1024 * 1024,
            12,
            Duration::from_secs(2),
        )?))
    }
    pub fn open(&self, name: &str) -> Result<Instance> {
        let digest = match name {
            "v1" => option_env!("PROBE_V1_SHA").ok_or("missing build-time digest")?,
            "v2" => option_env!("PROBE_V2_SHA").ok_or("missing build-time digest")?,
            _ => return Err("only the two audited native fixtures may be loaded".into()),
        };
        let file = std::fs::File::open(format!("{name}.so"))?;
        // SAFETY: only our two reviewed SDK fixtures with build-time pinned
        // hashes. No foreign threads, raw callbacks or extra dependencies.
        Ok(Instance(unsafe {
            self.0.load("routing", file, digest, vec![])?
        }))
    }
}
impl Instance {
    pub fn call(&mut self, word: u64) -> Result<u32> {
        let bytes = self
            .0
            .call("rank", word.to_le_bytes().to_vec(), &|| false)?;
        Ok(u32::from_le_bytes(bytes.as_slice().try_into()?))
    }
    pub fn stop(self) -> Result<()> {
        Ok(self.0.shutdown()?)
    }
}
