use super::Result;

pub struct Host;
pub struct Instance(bool);

impl Host {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
    pub fn open(&self, name: &str) -> Result<Instance> {
        match name {
            "v1" => Ok(Instance(false)),
            "v2" => Ok(Instance(true)),
            _ => Err("this policy was not linked into the host".into()),
        }
    }
}

impl Instance {
    pub fn call(&mut self, word: u64) -> Result<u32> {
        Ok(if self.0 {
            routing::select::<true>(word)
        } else {
            routing::select::<false>(word)
        })
    }
    pub fn stop(self) -> Result<()> {
        Ok(())
    }
}
