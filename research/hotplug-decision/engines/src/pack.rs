//! The only producer of local AOT files. No production compiler dependency.
mod timecfg;
use std::{fs, time::Instant};
fn main() {
    // Pack a second project-local payload with the exact core runtime policy.
    if let Some(tool) = std::env::args_os().nth(1) {
        let path = std::path::PathBuf::from(tool);
        let mut config = timecfg::config("fuel");
        config.wasm_component_model(false);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let bytes = fs::read(&path).unwrap();
        let t = Instant::now();
        let image = engine.precompile_module(&bytes).unwrap();
        eprintln!("precompile tool {} us", t.elapsed().as_micros());
        fs::write(path.with_extension("cwasm"), image).unwrap();
        return;
    }
    let guest = fs::read("guest.wasm").unwrap();
    for policy in ["fuel", "plain", "tight", "epoch"] {
        let mut config = timecfg::config(policy);
        // The core-only binary has no component model support. Keep the
        // other build as a reproducible negative control on the same CPU.
        if policy == "fuel" {
            let incompatible = wasmtime::Engine::new(&config)
                .unwrap()
                .precompile_module(&guest)
                .unwrap();
            fs::write("mismatch.cwasm", incompatible).unwrap();
        }
        config.wasm_component_model(false);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let t = Instant::now();
        let blob = engine.precompile_module(&guest).unwrap();
        eprintln!("precompile core {policy} {} us", t.elapsed().as_micros());
        fs::write(format!("module-{policy}.cwasm"), blob).unwrap();
    }
    let mut resolver = wit_parser::Resolve::default();
    let pkg = resolver
        .push_str("probe.wit", include_str!("../probe.wit"))
        .unwrap();
    let world = resolver.select_world(&[pkg], None).unwrap();
    let mut module = guest;
    wit_component::embed_component_metadata(
        &mut module,
        &resolver,
        world,
        wit_component::StringEncoding::UTF8,
    )
    .unwrap();
    let component = wit_component::ComponentEncoder::default()
        .module(&module)
        .unwrap()
        .validate(true)
        .encode()
        .unwrap();
    fs::write("component.wasm", &component).unwrap();
    let engine = wasmtime::Engine::new(&timecfg::config("fuel")).unwrap();
    let t = Instant::now();
    let compiled = engine.precompile_component(&component).unwrap();
    eprintln!("precompile component {} us", t.elapsed().as_micros());
    fs::write("component-fuel.cwasm", compiled).unwrap();
}
