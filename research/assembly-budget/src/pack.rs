fn main() {
    let mut cfg = wasmtime::Config::new();
    cfg.consume_fuel(true);
    let engine = wasmtime::Engine::new(&cfg).unwrap();
    let code = std::fs::read("hash.wasm").unwrap();
    let compiled = engine.precompile_module(&code).unwrap();
    std::fs::write("hash.cwasm", compiled).unwrap();
}
