use super::check_file;
pub struct Backend(aios_native::Instance);
impl Backend {
    pub fn start(_: &str) -> Self {
        check_file("guest.so");
        let loader =
            aios_native::Loader::new(4 << 20, 4, std::time::Duration::from_secs(4)).unwrap();
        let file = std::fs::File::open("guest.so").unwrap();
        // SAFETY: this is the reviewed SDK sample. The loader independently
        // verifies the exact bytes in its sealed file, and permits no other ID.
        Self(unsafe {
            loader
                .load("bench", file, super::digest("guest.so"), Vec::new())
                .unwrap()
        })
    }
    pub fn call(&mut self, data: &[u8]) -> Result<u64, String> {
        let v = self.0.call("call", data.to_vec(), &|| false)?;
        Ok(u64::from_le_bytes(v.try_into().unwrap()))
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        self.0.shutdown().unwrap();
    }
}
