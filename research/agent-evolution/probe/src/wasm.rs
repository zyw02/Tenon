use super::Result;
use std::{
    io::Read,
    sync::{Arc, Mutex, Weak},
};
use wasmi::{Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc};
struct Code {
    bytes: Vec<u8>,
    module: Module,
}
enum Scope {
    // Negative control: the engine's append-only code map outlives all stores.
    Global(Engine),
    Instance,
    Version(Mutex<Vec<Weak<Code>>>),
}
pub struct Host(Scope);
pub struct Instance {
    store: Store<StoreLimits>,
    rank: TypedFunc<i64, i32>,
    _code: Arc<Code>,
}

impl Host {
    fn engine() -> Engine {
        let mut config = Config::default();
        config.consume_fuel(true);
        Engine::new(&config)
    }
    pub fn new() -> Result<Self> {
        let mode = std::env::var("PROBE_WASMI_SCOPE").unwrap_or("version".into());
        Ok(Self(match mode.as_str() {
            "global" => Scope::Global(Self::engine()),
            "instance" => Scope::Instance,
            "version" => Scope::Version(Mutex::default()),
            _ => return Err("unknown engine scope".into()),
        }))
    }
    fn compile(engine: &Engine, bytes: Vec<u8>) -> Result<Arc<Code>> {
        let module = Module::new(engine, &bytes[..])?;
        // This workload is pure. No WASI, no ambient environment or hostcalls.
        if module.imports().next().is_some() {
            return Err("forbidden import".into());
        }
        Ok(Arc::new(Code { bytes, module }))
    }
    fn code(&self, bytes: Vec<u8>) -> Result<Arc<Code>> {
        match &self.0 {
            Scope::Global(engine) => Self::compile(engine, bytes),
            Scope::Instance => Self::compile(&Self::engine(), bytes),
            Scope::Version(versions) => {
                // Instances share only identical, still-live code. No permanent
                // Engine, compiled Module or guest data in the host registry.
                let mut active = versions.lock().unwrap();
                active.retain(|w| w.strong_count() > 0);
                if let Some(code) = active
                    .iter()
                    .filter_map(Weak::upgrade)
                    .find(|c| c.bytes == bytes)
                {
                    return Ok(code);
                }
                let code = Self::compile(&Self::engine(), bytes)?;
                active.push(Arc::downgrade(&code));
                Ok(code)
            }
        }
    }
    pub fn open(&self, name: &str) -> Result<Instance> {
        let (name, approved) = name
            .split_once('@')
            .map_or((name, None), |(n, hash)| (n, Some(hash)));
        let mut bytes = Vec::new();
        std::fs::File::open(format!("{name}.wasm"))?
            .take(65537)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 65536 {
            return Err("module size exceeded".into());
        }
        // With a reviewed digest, check precisely the buffer compiled below.
        // A file name may have been republished while the candidate was being evaluated.
        if let Some(expected) = approved {
            let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
            let actual: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
            if actual != expected {
                return Err("artifact hash mismatch".into());
            }
        }
        let code = self.code(bytes)?;
        let engine = code.module.engine();
        let limits = StoreLimitsBuilder::new()
            .instances(1)
            .memories(1)
            .memory_size(128 * 1024)
            .tables(1)
            .table_elements(32)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(engine, limits);
        store.limiter(|caps| caps);
        store.set_fuel(10000)?;
        let instance = Linker::new(engine).instantiate_and_start(&mut store, &code.module)?;
        let rank = instance.get_typed_func::<i64, i32>(&store, "rank")?;
        Ok(Instance {
            store,
            rank,
            _code: code,
        })
    }
}
impl Instance {
    pub fn call(&mut self, word: u64) -> Result<u32> {
        self.store.set_fuel(10000)?;
        let result = self.rank.call(&mut self.store, word as i64)?;
        Ok(result as u32)
    }
    pub fn stop(self) -> Result<()> {
        drop(self);
        Ok(())
    }
}
