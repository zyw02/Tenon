#![cfg(feature = "services")]

use plugin_dylib_host::services::{Contracts, Description, Shape};

// Keep this test in its own process. The limit applies across host catalogs.
#[test]
fn preview_checks_remaining_capacity_without_reserving_names() {
    let spec = |keys: &[usize]| {
        let mut d = Description::new("reader");
        for key in keys {
            d.optional.push(Shape {
                affinity: Default::default(),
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
    let preview =
        |keys: &[usize]| catalog().preview("reader", spec(keys), &[], Some(&[]), "reader", "1.0.0");
    for key in 0..1023 {
        register(&[key]).unwrap();
    }

    preview(&[0, 1023]).unwrap();
    preview(&[1024]).unwrap();
    assert!(
        matches!(preview(&[1023, 1024]), Err(e) if e.to_string().contains("capacity exhausted"))
    );
    assert!(
        matches!(register(&[1024, 1025]), Err(e) if e.to_string().contains("capacity exhausted"))
    );
    register(&[0, 1023]).unwrap();

    preview(&[1023]).unwrap();
    register(&[1023]).unwrap();
    assert!(matches!(preview(&[1024]), Err(e) if e.to_string().contains("capacity exhausted")));
    assert!(matches!(register(&[1024]), Err(e) if e.to_string().contains("capacity exhausted")));
}
