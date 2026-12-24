//! A slow ELF finalizer may block other uses of glibc's loader lock.
//! Use its own test executable, never the shared application process.
mod support;
use aios_kernel::{KernelBuilder, Target};
use plugin_dylib_host::Host;
use std::time::Duration;
use support::*;

#[test]
fn dlclose_timeout_keeps_budget_and_a_late_success_cannot_reverse_it() {
    let lab = Lab::new();
    let plugin = lab.build("late.rs", "late");
    let mut b = KernelBuilder::new();
    let h = Host::new(BUDGET, 2, Duration::from_millis(300)).unwrap();
    h.register(&mut b, "late", true).unwrap();
    let k = b.build();
    set(&k, "late", &plugin, "");
    let inode = h.report().live[0].inode.unwrap();
    let _ = k.set_target(SCOPE, Target::from_ids(&[]));
    assert_eq!(k.collect_retired(WAIT).pending, 0);
    let after = h.report();
    assert!(
        after.live[0]
            .quarantine
            .as_deref()
            .unwrap()
            .contains("close timed out"),
        "{after:?}"
    );
    assert!(after.bytes > 0 && after.unmapped == 0);
    wait(|| !mapped(inode));
    let later = h.report();
    assert_eq!(later.bytes, after.bytes);
    assert_eq!(later.unmapped, 0);
    assert_eq!(later.live[0].quarantine, after.live[0].quarantine);
}
