use bridge_values::{KINDS, WireValue};
use serde_json::{Value, json};

fn value(kind: &str, v: Value) -> Value {
    json!({"type":kind, "value":v})
}

#[test]
fn nested_values_preserve_precision_order_and_require_every_kind() {
    let bytes = WireValue::bytes(&[0, 255, 127, 3]);
    assert_eq!(bytes.decode_bytes(), Some(vec![0, 255, 127, 3]));
    let input = value(
        "record",
        json!({
            "now":value("instant", json!("2024-02-29T01:02:03.999999999Z")),
            "local":value("datetime", json!("2000-02-29T23:59:59")),
            "bytes":bytes,
            "tags":value("set", json!([
                value("time", json!("01:23:45.0")),
                value("date", json!("2026-12-01")),
                value("bigint", json!("-1234567890123456789123")),
                value("uuid", json!("12345678-abcd-fbdf-1111-123456789abc"))
            ])),
            "prices":value("map", json!([
                [value("data", json!(3)), value("decimal", json!("-11.100"))],
                [value("data", json!("3")), value("decimal", json!("11.1"))]
            ]))
        }),
    );
    let checked: WireValue = serde_json::from_value(input.clone()).unwrap();
    assert_eq!(checked.required_kinds().collect::<Vec<_>>(), KINDS);
    let mut caps = KINDS.map(|k| format!("value-{k}")).into_iter().collect();
    assert!(checked.supported_by(&caps));
    caps.remove("value-time");
    assert!(!checked.supported_by(&caps));
    assert_eq!(serde_json::to_value(&checked).unwrap(), input);
    assert_eq!(checked.into_wire(), input);
}

#[test]
fn malformed_literals_and_precision_loss_are_rejected() {
    for (kind, invalid) in [
        ("date", "1900-02-29"),
        ("date", "0000-01-01"),
        ("date", "2026-04-31"),
        ("date", "0001-03-00"),
        ("instant", "2026-01-01T00:00:00+00:00"),
        ("datetime", "2026-01-01T00:00:00Z"),
        ("time", "24:00:00"),
        ("time", "01:01:60"),
        ("time", "22:00:01."),
        ("time", "21:00:00.1234567890"),
        ("decimal", "11."),
        ("decimal", "-.3"),
        ("decimal", "+1"),
        ("decimal", "1e3"),
        ("bigint", "001"),
        ("bigint", "-0"),
        ("bigint", "0.1"),
        ("bytes", "AA"),
        ("bytes", "Af=="),
        ("bytes", "YQ==\n"),
        ("uuid", "12345678-ABCD-0123-4321-123456789abc"),
        ("object", "id"),
    ] {
        assert!(
            WireValue::parse(value(kind, json!(invalid))).is_err(),
            "{kind}: {invalid}"
        );
    }
    assert!(WireValue::data(json!({"n":9007199254740992_u64})).is_err());
    assert!(WireValue::parse(value("bigint", json!("1".repeat(4301)))).is_err());
    assert!(WireValue::parse(value("decimal", json!("1".repeat(4300)))).is_ok());
    assert!(WireValue::parse(json!({"type":"undefined"})).is_ok());
}

#[test]
fn ordinary_data_cannot_inject_a_reference_and_keys_are_unambiguous() {
    let pseudo_ref = json!({"type":"reference","value":{"id":42}});
    assert!(WireValue::parse(pseudo_ref.clone()).is_err());
    let ordinary = WireValue::data(pseudo_ref).unwrap();
    assert_eq!(ordinary.kind(), "data");
    assert_eq!(ordinary.required_kinds().count(), 0);
    for invalid in [
        json!({"type":"data","value":1,"other":true}),
        value(
            "set",
            json!([value("data", json!(1)), value("data", json!(1.0))]),
        ),
        value(
            "map",
            json!([
                [value("data", json!(0)), ordinary],
                [value("data", json!(-0.0)), ordinary]
            ]),
        ),
        value("map", json!([[ordinary]])),
        value("set", json!([ordinary])),
        value("list", json!([{"type":"undefined"}])),
        value("map", json!([[value("bytes", json!("AA==")), ordinary]])),
    ] {
        assert!(WireValue::parse(invalid).is_err());
    }
    let mut deep = value("data", json!(1));
    for _ in 0..33 {
        deep = value("list", Value::Array(vec![deep]));
    }
    assert!(WireValue::parse(deep).is_err());
}
