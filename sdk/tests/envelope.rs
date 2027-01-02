#![cfg(feature = "wire")]
use plugin_sdk::{
    envelope::{Body, Envelope, Outcome},
    prelude::*,
};
use serde_json::{Value, json};

#[service(key = "text.normalize", version = "1.0", accessor = "text_normalizer")]
pub trait TextNormalizer {
    async fn run(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<String>;
}
fn samples() -> Vec<Value> {
    serde_json::from_str(include_str!("../../docs/ctx-sdk/examples/envelopes.json")).unwrap()
}
fn decode(v: &Value) -> Result<Envelope> {
    Envelope::decode(&serde_json::to_vec(v)?)
}
#[test]
fn all_wire_examples_roundtrip_and_unknown_outcomes_remain_unknown() {
    let data = samples();
    for v in &data {
        let m = decode(v).unwrap();
        assert_eq!(
            &serde_json::from_slice::<Value>(&m.encode().unwrap()).unwrap(),
            v
        );
    }
    let req = decode(&data[0]).unwrap();
    req.check_service::<TextNormalizerService>().unwrap();
    req.check_response(&decode(&data[1]).unwrap()).unwrap();
    req.check_response(&decode(&data[2]).unwrap()).unwrap();
    let Body::Response(Outcome::Error { error, .. }) = decode(&data[2]).unwrap().body else {
        unreachable!()
    };
    assert_eq!(error.started, None);
    assert!(
        decode(&data[8])
            .unwrap()
            .check_response(&decode(&data[1]).unwrap())
            .is_err()
    );
}
#[test]
fn transport_versions_remain_canonical_unsigned_u16_pairs() {
    let mut sample = samples().remove(0);
    for v in ["0.0", "1.0", "13.222", "65535.65535"] {
        sample["version"] = json!(v);
        decode(&sample).unwrap();
    }
    for v in [
        "", ".1", "1.", "0.+0", "+1.0", "0.01", "00.0", "0.65536", "65536.0", "1.0.1", "１.０",
    ] {
        sample["version"] = json!(v);
        assert!(decode(&sample).is_err(), "unexpected {v}");
    }
}
#[test]
fn rejects_bad_frames_wrong_method_and_wrong_major_version() {
    let data = samples();
    for (index, key, v) in [
        (0, "protocolVersion", json!("1.0")),
        (0, "version", json!("1")),
        (0, "source", json!("")),
        (0, "permit", json!(true)),
        (1, "error", json!("oops")),
        (2, "payload", json!("fake ok")),
        (3, "method", json!("other")),
        (6, "phase", json!("")),
        (8, "parentRequestId", json!("r-42")),
    ] {
        let mut msg = data[index].clone();
        msg[key] = v;
        assert!(decode(&msg).is_err(), "unexpected {key}");
    }
    let mut missing = data[2].clone();
    missing["error"].as_object_mut().unwrap().remove("started");
    assert!(decode(&missing).is_err());
    for (key, val) in [
        ("key", "memory"),
        ("method", "evil"),
        ("version", "2.0"),
        ("version", "1.1"),
    ] {
        let mut msg = data[0].clone();
        msg[key] = json!(val);
        assert!(
            decode(&msg)
                .unwrap()
                .check_service::<TextNormalizerService>()
                .is_err()
        );
    }
}

#[service(key = "text.index", version = "1.0", accessor = "text_index")]
pub trait TextIndex {
    async fn prepare(&self, text: String) -> Result<String>;
}
#[event(topic="text/indexed", version="1.1",dispatch="emit",payload=String)]
pub struct TextIndexed;

#[test]
fn generated_manifests_match_the_published_provider_and_consumer_exactly() {
    let p = Manifest::new("text-normalizer").provide::<TextNormalizerService>(0);
    let c = Manifest::new("text-index")
        .provide::<TextIndexService>(0)
        .inject::<TextNormalizerService>(0);
    for (m, sample) in [
        (p, include_str!("../../docs/ctx-sdk/examples/plugin.json")),
        (c, include_str!("../../docs/ctx-sdk/examples/consumer.json")),
    ] {
        let actual = plugin_sdk::plugin_json(&m, m.id, "1.0.0").unwrap();
        assert_eq!(actual, serde_json::from_str::<Value>(sample).unwrap());
    }
}
#[test]
fn export_preserves_original_identifiers_and_rejects_lossy_declarations() {
    let m = Manifest::new("watch")
        .uses_optional_named::<TextNormalizerService>("light", 0)
        .observes::<TextIndexed>();
    let wire = plugin_sdk::plugin_json(&m, "watch", "1.0.0").unwrap();
    assert!(wire.get("inject").is_none());
    assert_eq!(
        wire["contracts"]["inject"][0],
        json!({"name":"light","key":"text.normalize","methods":["run"],"minVersion":"1.0","multiple":false})
    );
    assert_eq!(
        wire["observes"][0],
        json!({"topic":"text/indexed","version":"1.1"})
    );
    for bad in [
        m.inject::<TextNormalizerService>(0),
        Manifest::new("watch").provide::<TextIndexService>(1),
        Manifest::new("invalid id"),
        Manifest::new("watch").observes_lifecycle(),
    ] {
        assert!(plugin_sdk::plugin_json(&bad, "watch", "1.0.0").is_err());
    }
}
#[test]
fn omitted_fields_and_explicit_null_are_not_interchangeable() {
    let cases = samples();
    for (i, k) in [
        (0, "deadline"),
        (0, "parentRequestId"),
        (0, "name"),
        (4, "sequence"),
    ] {
        let mut msg = cases[i].clone();
        msg[k] = Value::Null;
        assert!(decode(&msg).is_err(), "{k}");
    }
    let mut msg = cases
        .iter()
        .find(|m| m["kind"] == "lifecycle")
        .unwrap()
        .clone();
    msg["payload"] = Value::Null;
    assert_eq!(
        serde_json::from_slice::<Value>(&decode(&msg).unwrap().encode().unwrap()).unwrap(),
        msg
    );
}
#[test]
fn plugin_declarations_and_product_budgets_remain_separate() {
    use plugin_sdk::policy;
    let p: Value = serde_json::from_str(include_str!(
        "../../docs/ctx-sdk/examples/replicated-plugin.json"
    ))
    .unwrap();
    let product: Value = serde_json::from_str(include_str!(
        "../../docs/ctx-sdk/examples/product-scheduling.json"
    ))
    .unwrap();
    let declaration = policy::plugin(p.get("scheduling")).unwrap();
    assert_eq!(declaration.concurrency, Concurrency::Single);
    assert_eq!(declaration.replication, Replication::Stateless);
    assert_eq!(declaration.execution, Execution::Async);
    let m = Manifest::new("text-normalizer")
        .provide::<TextNormalizerService>(0)
        .scheduling(declaration);
    assert_eq!(plugin_sdk::plugin_json(&m, m.id, "1.0.0").unwrap(), p);
    let limits = policy::product(&product).unwrap();
    assert_eq!(declaration.resolve(Some(limits)).unwrap().replicas(), 1);
    assert_eq!(
        declaration.resolve(Some(limits)).unwrap().sender_limits(),
        (None, None)
    );
    let mut bounded = product.clone();
    bounded["senderCapacity"] = json!(0);
    let resolve = |v: &Value| {
        declaration
            .resolve(Some(policy::product(v).unwrap()))
            .unwrap()
            .sender_limits()
    };
    assert_eq!(resolve(&bounded), (Some(0), None));
    bounded["senderBytes"] = json!(u32::MAX);
    assert_eq!(resolve(&bounded), (Some(0), Some(u32::MAX as usize)));
    bounded.as_object_mut().unwrap().remove("senderCapacity");
    assert_eq!(resolve(&bounded), (None, Some(u32::MAX as usize)));
    assert_eq!(policy::plugin(None).unwrap(), Scheduling::default());
    assert!(Scheduling::default().resolve(Some(limits)).is_err());
    let c = policy::plugin(Some(
        &json!({"concurrency":{"limited":8},"execution":"async"}),
    ))
    .unwrap();
    assert_eq!(
        c.concurrency,
        Concurrency::Limited(std::num::NonZeroUsize::new(8).unwrap())
    );
    for value in [
        json!({"queueCapacity":100}),
        json!({"senderCapacity":1}),
        json!({"senderBytes":4096}),
        json!({"concurrency":"unlimited"}),
        json!({"execution":"async","concurrency":{"limited":0}}),
        json!({"execution":"async","concurrency":{"limited":2,"unknown":42}}),
        json!({"execution":"local","replication":null}),
        json!(null),
    ] {
        assert!(policy::plugin(Some(&value)).is_err(), "{value}");
    }
    for (key, value) in [
        ("queueCapacity", json!(0)),
        ("senderCapacity", Value::Null),
        ("senderBytes", Value::Null),
        ("senderBytes", json!(-1)),
        ("senderCapacity", json!(4294967296_u64)),
        ("replicas", json!({"min":2,"max":1})),
        ("scaling", json!("fixed")),
        ("policy", Value::Null),
        ("timeoutMs", json!(0)),
        ("maxInFlight", json!(0)),
        ("priority", json!(1)),
    ] {
        let mut invalid = product.clone();
        invalid[key] = value;
        assert!(policy::product(&invalid).is_err(), "{invalid}");
    }
    let scheduled = policy::plugin(Some(&json!({"execution":"cpu"}))).unwrap();
    assert!(matches!(
        scheduled.resolve(None),
        Err(ScheduleError::Unsupported)
    ));
    let legacy = Manifest::new("x").scheduled(Default::default());
    assert!(plugin_sdk::plugin_json(&legacy, "x", "1.0.0").is_err());
}

#[service(key = "tools", version = "1.0")]
pub trait Tools {
    #[method(name = "getAll")]
    fn get_all(&self) -> Result<Vec<String>>;
}
#[test]
fn method_alias_only_changes_rust_spelling_and_ambiguous_manifests_are_rejected() {
    let tools = Manifest::new("tools").provide::<ToolsService>(0);
    let exported = plugin_sdk::plugin_json(&tools, "my-tools", "1.0.0").unwrap();
    assert_eq!(
        exported["contracts"]["provide"][0]["methods"],
        json!(["getAll"])
    );
    let mut frame = samples().remove(0);
    frame["key"] = json!("tools");
    frame["method"] = json!("getAll");
    decode(&frame)
        .unwrap()
        .check_service::<ToolsService>()
        .unwrap();
    frame["method"] = json!("get_all");
    assert!(
        decode(&frame)
            .unwrap()
            .check_service::<ToolsService>()
            .is_err()
    );
    for invalid in [
        tools.provide::<ToolsService>(0),
        Manifest::new("viewer")
            .inject::<ToolsService>(0)
            .inject::<ToolsService>(0),
        Manifest::new("viewer")
            .observes::<TextIndexed>()
            .observes::<TextIndexed>(),
    ] {
        assert!(plugin_sdk::plugin_json(&invalid, "plugin", "1.0.0").is_err())
    }
}

#[event(topic="text/index",version="1.0",dispatch="bail",payload=String,result=bool)]
struct Before;
#[test]
fn bridges_preserve_event_hook_and_cancellation_boundaries() {
    let data = samples();
    let request = decode(&data[0]).unwrap();
    let cancel = decode(&data[3]).unwrap();
    request.check_cancel(&cancel).unwrap();
    for (key, val) in [
        ("source", json!("another")),
        ("scopeId", json!("b")),
        ("version", json!("1.1")),
        ("requestId", json!("other")),
        ("revision", json!(10)),
    ] {
        let mut original = data[3].clone();
        original[key] = val;
        assert!(request.check_cancel(&decode(&original).unwrap()).is_err());
    }
    assert!(request.check_cancel(&decode(&data[1]).unwrap()).is_err());
    let hook = decode(&data[6]).unwrap();
    hook.check_hook::<Before>("before").unwrap();
    assert!(hook.check_hook::<Before>("after").is_err());
    assert!(hook.check_hook::<TextIndexed>("before").is_err());
    assert!(hook.check_event::<TextIndexed>().is_err());
    for n in [4, 5] {
        let event = decode(&data[n]).unwrap();
        event.check_event::<TextIndexed>().unwrap();
        assert!(event.check_hook::<Before>("before").is_err());
        let mut invalid = data[n].clone();
        invalid["topic"] = json!("text/index");
        assert!(decode(&invalid).unwrap().check_event::<Before>().is_err());
        let mut invalid = data[n].clone();
        invalid["version"] = json!("1.2");
        assert!(
            decode(&invalid)
                .unwrap()
                .check_event::<TextIndexed>()
                .is_err()
        );
    }
}

struct NormalizerPolicy;
impl Setting for NormalizerPolicy {
    type Value = Value;
    fn merge(layers: &[&Value]) -> Value {
        Value::Array(layers.iter().map(|v| (*v).clone()).collect())
    }
}
impl ServicePolicy for NormalizerPolicy {
    type Service = TextNormalizerService;
}

#[test]
fn original_metadata_keeps_false_zero_empty_string_and_null_and_hook_phases() {
    for v in [
        json!(false),
        json!(0),
        json!(""),
        Value::Null,
        json!({"size":0}),
    ] {
        let manifest = Manifest::new("client")
            .entry("plugin/index")
            .name("client with metadata")
            .scope(Scope::Inheritable)
            .inject_with::<NormalizerPolicy>(0, v.clone())
            .inject::<ToolsService>(0)
            .intercept::<ToolsService>(false)
            .observes::<TextIndexed>()
            .hook_phase::<Before>("before");
        let out = plugin_sdk::plugin_json(&manifest, "my-client", "1.0.0").unwrap();
        assert_eq!(out["inject"], json!({"text.normalize":v,"tools":null}));
        assert_eq!(out["intercept"], json!({"tools":false}));
        assert_eq!(out["entry"], "plugin/index");
        assert_eq!(out["name"], "client with metadata");
        assert_eq!(out["scope"], "inheritable");
        assert_eq!(out["observes"].as_array().unwrap().len(), 1);
        assert_eq!(
            out["hooks"],
            json!([{"hook":"text/index","phase":"before","version":"1.0"}])
        );
        assert_eq!(
            manifest.declared_policies().count(),
            usize::from(!v.is_null())
        );
    }
    for bad in [
        Manifest::new("bad").entry(" "),
        Manifest::new("bad").hook_phase::<Before>(""),
        Manifest::new("bad").inject_policy::<NormalizerPolicy>(0, json!(false)),
        Manifest::new("bad")
            .inject_with::<NormalizerPolicy>(0, json!(0))
            .inject_named::<TextNormalizerService>("other", 0),
    ] {
        assert!(plugin_sdk::plugin_json(&bad, "pkg", "1.0.0").is_err())
    }
}
