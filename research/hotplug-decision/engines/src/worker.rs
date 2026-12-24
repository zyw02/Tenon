use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
pub struct Backend(Child);
impl Backend {
    pub fn start(_: &str) -> Self {
        super::check_file("hp-worker");
        let child = Command::new("./hp-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }
    pub fn call(&mut self, data: &[u8]) -> Result<u64, String> {
        let mut out = [0u8; 8];
        let tx = self.0.stdin.as_mut().unwrap();
        tx.write_all(&(data.len() as u32).to_le_bytes()).unwrap();
        tx.write_all(data).unwrap();
        self.0
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut out)
            .unwrap();
        Ok(u64::from_le_bytes(out))
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        self.0.stdin.take();
        assert!(self.0.wait().unwrap().success());
    }
}
