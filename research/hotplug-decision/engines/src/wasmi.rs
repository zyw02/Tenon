use super::{check_file, host_observe};
use wasmi::{
    Config, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc,
};

pub struct Backend {
    store: Store<StoreLimits>,
    memory: Memory,
    invoke: TypedFunc<(i32, i32), i64>,
    buffer: i32,
    metered: bool,
}
impl Backend {
    pub fn start(policy: &str) -> Self {
        assert!(matches!(policy, "fuel" | "plain"));
        let metered = policy == "fuel";
        let mut config = Config::default();
        config.consume_fuel(metered);
        let engine = Engine::new(&config);
        let code = check_file("guest.wasm");
        let module = Module::new(&engine, &code[..]).unwrap();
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
        if metered {
            store.set_fuel(super::FUEL).unwrap();
        }
        let mut linker = Linker::new(&engine);
        linker
            .func_wrap("$root", "observe", |n: i32| host_observe(n as u32) as i32)
            .unwrap();
        let instance = linker.instantiate_and_start(&mut store, &module).unwrap();
        let memory = instance.get_memory(&store, "memory").unwrap();
        let buffer = instance
            .get_typed_func::<(i32, i32, i32, i32), i32>(&store, "cabi_realloc")
            .unwrap()
            .call(&mut store, (0, 0, 1, super::MAX))
            .unwrap();
        let invoke = instance
            .get_typed_func::<(i32, i32), i64>(&store, "run")
            .unwrap();
        Self {
            store,
            memory,
            invoke,
            buffer,
            metered,
        }
    }
    pub fn call(&mut self, data: &[u8]) -> Result<u64, String> {
        if self.metered {
            self.store.set_fuel(super::FUEL).unwrap();
        }
        self.memory
            .write(&mut self.store, self.buffer as usize, data)
            .unwrap();
        self.invoke
            .call(&mut self.store, (self.buffer, data.len() as i32))
            .map(|v| v as u64)
            .map_err(|e| e.to_string())
    }
}
