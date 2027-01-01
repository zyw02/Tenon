//! A slow ELF finalizer may block other uses of glibc's loader lock.
//! Use its own test executable, never the shared application process.
mod support;
use kernel::{KernelBuilder, Target};
use plugin_dylib_host::Host;
use std::time::Duration;
use support::*;

#[test]
fn dlclose_timeout_keeps_budget_and_a_late_success_cannot_reverse_it() {
    let lab = Lab::new();
    let plugin = lab.build("late.rs", "late");
    let mut b = KernelBuilder::new();
    use plugin_dylib_host::{ImageStage, ImageTimeout, ImageTimeouts};
    let budget = Duration::from_millis(300);
    let h = Host::new_with_timeouts(
        BUDGET,
        2,
        ImageTimeouts {
            startup: WAIT,
            activation: WAIT,
            retirement: budget,
        },
    )
    .unwrap();
    h.register(&mut b, "late", true).unwrap();
    let k = b.build();
    set(&k, "late", &plugin, "");
    let before = h.report();
    let serial = before.live[0].serial;
    assert_eq!(h.retirement_timeout(serial), None);
    let inode = before.live[0].inode.unwrap();
    let _ = k.set_target(SCOPE, Target::from_ids(&[]));
    assert_eq!(k.collect_retired(WAIT).pending, 0);
    let after = h.report();
    assert_eq!(
        h.retirement_timeout(serial),
        Some(ImageTimeout {
            stage: ImageStage::Close,
            budget
        })
    );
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
    assert_eq!(
        h.retirement_timeout(serial).unwrap().stage,
        ImageStage::Close
    );
    assert_eq!(later.unmapped, 0);
    assert_eq!(later.live[0].quarantine, after.live[0].quarantine);
}
