#![cfg(feature = "services")]

use plugin_dylib_host::services::{Contracts, Description, Shape};

// Keep this test in its own process. The limit applies across host catalogs.
#[test]
fn registration_checks_remaining_capacity_before_reserving_any_names() {
    let spec = |keys: &[usize]| {
        let mut d = Description::new("reader");
        for key in keys {
            d.optional.push(Shape {
                key: format!("cap.item{key}"),
                version: "1.0".into(),
                methods: [("read".into(), 0)].into(),
                signatures: [("read".into(), "() -> Result<String>".into())].into(),
            });
        }
        d
    };
    let catalog = || Contracts::new().with_incremental_services();
    let register = |keys: &[usize]| catalog().resolve("reader", spec(keys));
    for key in 0..1023 {
        register(&[key]).unwrap();
    }

    assert!(
        matches!(register(&[1024, 1025]), Err(e) if e.to_string().contains("capacity exhausted"))
    );
    register(&[0, 1023]).unwrap();
    register(&[1023]).unwrap();
    assert!(matches!(register(&[1024]), Err(e) if e.to_string().contains("capacity exhausted")));
}
