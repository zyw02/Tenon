pub fn config(policy: &str) -> wasmtime::Config {
    let mut config = wasmtime::Config::new();
    match policy {
        "fuel" => {
            config.consume_fuel(true);
        }
        "tight" => {
            config
                .consume_fuel(true)
                .memory_reservation(8 << 20)
                .memory_reservation_for_growth(0);
        }
        "epoch" => {
            config.epoch_interruption(true);
        }
        "plain" => {}
        _ => panic!("unknown policy"),
    }
    config
}
