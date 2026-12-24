use super::{check_file, host_observe, timecfg};
#[cfg(feature = "component")]
use wasmtime::component::{Component, Linker, TypedFunc};
use wasmtime::{Engine, Store, StoreLimits, StoreLimitsBuilder};
#[cfg(not(feature = "component"))]
use wasmtime::{Linker, Memory, Module, TypedFunc};

#[cfg(not(any(feature = "component", feature = "jit")))]
pub fn mismatch() -> String {
    let engine = Engine::new(&timecfg::config("fuel")).unwrap();
    let bytes = check_file("mismatch.cwasm");
    // SAFETY: same Wasmtime build, trusted private producer and verified image.
    // The deliberate change of a standard feature must fail the loader check.
    match unsafe { Module::deserialize(&engine, bytes) } {
        Ok(_) => panic!("configuration mismatch went unreported"),
        Err(e) => e.to_string().replace(['\n', '\r'], " "),
    }
}

pub struct Backend {
    store: Store<StoreLimits>,
    #[cfg(not(feature = "component"))]
    memory: Memory,
    #[cfg(not(feature = "component"))]
    invoke: TypedFunc<(i32, i32), i64>,
    #[cfg(not(feature = "component"))]
    buffer: i32,
    #[cfg(feature = "component")]
    invoke: TypedFunc<(&'static [u8],), (u64,)>,
    metered: bool,
    epoch: bool,
}
impl Backend {
    pub fn start(policy: &str) -> Self {
        let metered = matches!(policy, "fuel" | "tight");
        let epoch = policy == "epoch";
        let engine = Engine::new(&timecfg::config(policy)).unwrap();
        #[cfg(all(feature = "jit", not(feature = "component")))]
        let module = Module::new(&engine, check_file("guest.wasm")).unwrap();
        #[cfg(all(not(feature = "jit"), not(feature = "component")))]
        let module = {
            // SAFETY: the only accepted image was built by the matching local
            // packer, pinned at host build time, checked in the same byte buffer.
            let bytes = check_file(&format!("module-{policy}.cwasm"));
            unsafe { Module::deserialize(&engine, bytes) }.unwrap()
        };
        #[cfg(feature = "component")]
        let module = {
            assert_eq!(policy, "fuel");
            let bytes = check_file("component-fuel.cwasm");
            // SAFETY: same private build and digest check as the core AOT files.
            unsafe { Component::deserialize(&engine, bytes) }.unwrap()
        };
        let limits = StoreLimitsBuilder::new()
            .instances(8)
            .memories(2)
            .tables(4)
            .table_elements(4096)
            .memory_size(8 << 20)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|s| s);
        if metered {
            store.set_fuel(super::FUEL).unwrap();
        }
        if epoch {
            store.set_epoch_deadline(1);
        }
        let mut linker = Linker::new(&engine);
        #[cfg(not(feature = "component"))]
        {
            linker.func_wrap("$root", "observe", host_observe).unwrap();
            let instance = linker.instantiate(&mut store, &module).unwrap();
            let memory = instance.get_memory(&mut store, "memory").unwrap();
            let buffer = instance
                .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, "cabi_realloc")
                .unwrap()
                .call(&mut store, (0, 0, 1, super::MAX))
                .unwrap();
            let invoke = instance
                .get_typed_func::<(i32, i32), i64>(&mut store, "run")
                .unwrap();
            Self {
                store,
                memory,
                invoke,
                buffer,
                metered,
                epoch,
            }
        }
        #[cfg(feature = "component")]
        {
            linker
                .root()
                .func_wrap("observe", |_, (n,): (u32,)| Ok((host_observe(n),)))
                .unwrap();
            let instance = linker.instantiate(&mut store, &module).unwrap();
            let invoke = instance
                .get_typed_func::<(&[u8],), (u64,)>(&mut store, "run")
                .unwrap();
            Self {
                store,
                invoke,
                metered,
                epoch,
            }
        }
    }
    pub fn call(&mut self, data: &[u8]) -> Result<u64, String> {
        if self.metered {
            self.store.set_fuel(super::FUEL).unwrap();
        }
        if self.epoch {
            self.store.set_epoch_deadline(1);
            if matches!(data[0], 6 | 7) {
                let engine = self.store.engine().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    engine.increment_epoch();
                });
            }
        }
        #[cfg(not(feature = "component"))]
        {
            self.memory
                .write(&mut self.store, self.buffer as usize, data)
                .unwrap();
            self.invoke
                .call(&mut self.store, (self.buffer, data.len() as i32))
                .map(|v| v as u64)
                .map_err(|e| format!("{e:#}"))
        }
        #[cfg(feature = "component")]
        {
            self.invoke
                .call(&mut self.store, (data,))
                .map(|(v,)| v)
                .map_err(|e| format!("{e:#}"))
        }
    }
}
