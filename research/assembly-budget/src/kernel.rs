use aios_kernel::{Kernel, KernelBuilder, ScopeLimits, Target};
use std::hint::black_box;

pub fn empty(kernel: &Kernel) {
    kernel.open_scope("bench", ScopeLimits::default()).unwrap();
    let report = kernel.set_target("bench", Target::from_ids(&[])).unwrap();
    assert_eq!(kernel.registry("bench").unwrap().components.len(), 0);
    black_box(report);
    black_box(kernel.collect_retired(std::time::Duration::ZERO));
}

pub fn bare() -> Kernel {
    let kernel = KernelBuilder::new().build();
    empty(&kernel);
    kernel
}
