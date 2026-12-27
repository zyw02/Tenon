#![cfg(feature = "services")]

use plugin_abi::events::EventShape;
use plugin_dylib_host::services::{Contracts, Description};

// The topic budget is shared by all host catalogs in this test process.
#[test]
fn preview_checks_but_never_spends_topic_capacity() {
    let spec = |keys: &[usize]| {
        let mut d = Description::new("events");
        for key in keys {
            let shape = EventShape {
                topic: format!("event.item{key}"),
                version: "1.0".into(),
                mode: "emit".into(),
                signature: "u64".into(),
                phase: None,
            };
            d.emits.push(shape.clone());
            d.observes.push(shape);
        }
        d
    };
    let catalog = || Contracts::new().with_incremental_events();
    let register = |keys: &[usize]| catalog().resolve("events", spec(keys));
    let preview =
        |keys: &[usize]| catalog().preview("events", spec(keys), &[], Some(&[]), "events", "1.0.0");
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
