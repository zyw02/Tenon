//! Footprint checkpoints in a small test program. The production library is unmodified.
use aios_kernel::KernelBuilder;
use std::hint::black_box;
use std::io::{self, Write};

fn checkpoint(name: &str) {
    println!("{name}");
    io::stdout().flush().unwrap();
    io::stdin().read_line(&mut String::new()).unwrap();
}

fn main() {
    checkpoint("program");
    let kernel = KernelBuilder::new().build();
    assert!(kernel.registry("memory").is_none());
    black_box(&kernel);
    checkpoint("kernel");
    kernel
        .commit(kernel.prepare("memory", &[]).unwrap())
        .unwrap();
    assert!(kernel.registry("memory").is_some());
    black_box(&kernel);
    checkpoint("empty_scope");
    drop(kernel);
}
