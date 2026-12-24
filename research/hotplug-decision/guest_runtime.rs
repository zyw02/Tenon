//! Narrow research adapter for the synchronous, dependency-free counter.
//! Only the two hashes pinned by the experiment build can pass this adapter.
use std::{
    fs::File,
    io::Read,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
#[cfg(hp_interpreter)]
use wasmi::{Config, Engine, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc};
#[cfg(not(hp_interpreter))]
use wasmtime::{Config, Engine, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc};

type Result<T> = std::result::Result<T, String>;
const BUFSIZE: usize = 1 << 20;
const FUEL: u64 = 10_000_000;
pub static LIVE: AtomicUsize = AtomicUsize::new(0);
pub struct Instance(Mutex<Option<Guest>>);
struct Guest {
    store: Store<StoreLimits>,
    memory: Memory,
    invoke: TypedFunc<(i32, i32), i32>,
    input: usize,
    output: usize,
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Guest {
    fn open(bytes: Vec<u8>) -> Result<Self> {
        #[cfg(hp_interpreter)]
        let mut config = Config::default();
        #[cfg(not(hp_interpreter))]
        let mut config = Config::new();
        config.consume_fuel(true);
        #[cfg(hp_interpreter)]
        let engine = Engine::new(&config);
        #[cfg(not(hp_interpreter))]
        let engine = Engine::new(&config).map_err(err)?;
        #[cfg(not(hp_aot))]
        let module = Module::new(&engine, &bytes[..]).map_err(err)?;
        #[cfg(hp_aot)]
        // SAFETY: the caller has verified the exact image buffer against one of
        // two embedded hashes from the private, same-version local packer.
        let module = unsafe { Module::deserialize(&engine, bytes) }.map_err(err)?;
        if module.imports().next().is_some() {
            return Err("unexpected guest import".into());
        }
        let limits = StoreLimitsBuilder::new()
            .instances(1)
            .memories(1)
            .tables(1)
            .table_elements(4096)
            .memory_size(8 << 20)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|s| s);
        store.set_fuel(FUEL).map_err(err)?;
        #[cfg(hp_interpreter)]
        let i = wasmi::Linker::new(&engine)
            .instantiate_and_start(&mut store, &module)
            .map_err(err)?;
        #[cfg(not(hp_interpreter))]
        let i = wasmtime::Instance::new(&mut store, &module, &[]).map_err(err)?;
        let memory = i.get_memory(&mut store, "memory").ok_or("no memory")?;
        let input = i
            .get_typed_func::<(), i32>(&mut store, "request_ptr")
            .map_err(err)?
            .call(&mut store, ())
            .map_err(err)? as usize;
        let output = i
            .get_typed_func::<(), i32>(&mut store, "reply_ptr")
            .map_err(err)?
            .call(&mut store, ())
            .map_err(err)? as usize;
        let invoke = i
            .get_typed_func::<(i32, i32), i32>(&mut store, "aios_test_guest")
            .map_err(err)?;
        Ok(Self {
            store,
            memory,
            invoke,
            input,
            output,
        })
    }
    fn run(&mut self, method: i32, bytes: &[u8]) -> Result<Vec<u8>> {
        if bytes.len() > BUFSIZE {
            return Err("entry exceeds buffer".into());
        }
        self.store.set_fuel(FUEL).map_err(err)?;
        self.memory
            .write(&mut self.store, self.input, bytes)
            .map_err(err)?;
        let size = self
            .invoke
            .call(&mut self.store, (method, bytes.len() as i32))
            .map_err(err)?;
        let len = if size < 0 { !size } else { size } as usize;
        if len > BUFSIZE {
            return Err("invalid return size".into());
        }
        let mut reply = vec![0; len];
        self.memory
            .read(&self.store, self.output, &mut reply)
            .map_err(err)?;
        if size < 0 {
            Err(String::from_utf8_lossy(&reply).into_owned())
        } else {
            Ok(reply)
        }
    }
}
impl Instance {
    pub fn load(id: &str, file: File, digest: &str, config: Vec<u8>) -> Result<Self> {
        if id != "counter" {
            return Err("fixture ID mismatch".into());
        }
        let mut bytes = vec![];
        file.take(BUFSIZE as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(err)?;
        if bytes.len() > BUFSIZE {
            return Err("artifact too large".into());
        }
        let hash = ring::digest::digest(&ring::digest::SHA256, &bytes);
        let actual: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        if actual != digest || ![env!("HP_V1"), env!("HP_V2")].contains(&digest) {
            return Err("unapproved experiment image".into());
        }
        let mut g = Guest::open(bytes)?;
        if g.run(0, &[])? != id.as_bytes() {
            return Err("incorrect guest".into());
        }
        g.run(1, &config)?;
        LIVE.fetch_add(1, Ordering::SeqCst);
        Ok(Self(Mutex::new(Some(g))))
    }
    pub fn call(&self, method: &str, bytes: Vec<u8>, cancel: &dyn Fn() -> bool) -> Result<Vec<u8>> {
        let op = match method {
            "describe" => 2,
            "tool.list" => 3,
            "hook.guard_tool" => 4,
            "tool.execute" => 5,
            _ => return Err("unsupported".into()),
        };
        let mut guard = self.0.lock().map_err(err)?;
        if cancel() {
            return Err("cancelled".into());
        }
        let result = guard.as_mut().ok_or("retired")?.run(op, &bytes)?;
        if cancel() {
            return Err("cancelled".into());
        }
        Ok(result)
    }
    pub fn probe(&self, method: &str, input: Vec<u8>) -> Result<Vec<u8>> {
        let result = self.call(method, input, &|| false)?;
        if method == "tool.list" {
            // This adapter supports pre/post checks and fuel, no mid-call signal.
            let mut catalog: serde_json::Value = serde_json::from_slice(&result).map_err(err)?;
            for item in catalog.as_array_mut().ok_or("invalid catalog")? {
                item["cooperative_cancel"] = false.into();
            }
            return serde_json::to_vec(&catalog).map_err(err);
        }
        Ok(result)
    }
    pub fn shutdown(&self) -> Result<()> {
        let mut guest = self
            .0
            .lock()
            .map_err(err)?
            .take()
            .ok_or("duplicate shutdown")?;
        let result = guest.run(6, &[]);
        drop(guest);
        LIVE.fetch_sub(1, Ordering::SeqCst);
        result.map(|_| ())
    }
}
