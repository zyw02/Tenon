use super::Result;
use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
};
pub struct Host;
pub struct Instance(Child);
impl Host {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
    pub fn open(&self, name: &str) -> Result<Instance> {
        if !matches!(name, "v1" | "v2") {
            return Err("unknown worker".into());
        }
        let child = Command::new(format!("./{name}-worker"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        Ok(Instance(child))
    }
}
impl Instance {
    pub fn call(&mut self, word: u64) -> Result<u32> {
        let mut bytes = [0; 4];
        self.0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&word.to_le_bytes())?;
        self.0.stdout.as_mut().unwrap().read_exact(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }
    pub fn stop(mut self) -> Result<()> {
        self.0.stdin.take();
        if !self.0.wait()?.success() {
            return Err("worker failed".into());
        }
        Ok(())
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
