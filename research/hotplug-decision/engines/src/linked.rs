pub struct Backend;
impl Backend {
    pub fn start(_: &str) -> Self {
        Self
    }
    pub fn call(&mut self, data: &[u8]) -> Result<u64, String> {
        Ok(super::work::run(data, super::work::observed))
    }
}
