use super::client::check_endpoint;
use super::selection::{Cursor, Settings, complete};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use plugin_sdk::routing::NodeRecord;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn settings() -> Settings {
    serde_json::from_value(json!({
        "namespace": "lab", "service": "workers", "port": "bridge", "local": "self",
        "cluster": {"kind": "in-cluster"}
    }))
    .unwrap()
}

fn pod(name: &str, uid: &str, address: &str, conditions: Value) -> Value {
    json!({
        "targetRef": {"kind": "Pod", "namespace": "lab", "name": name, "uid": uid},
        "addresses": [address], "conditions": conditions,
    })
}

fn slice(endpoints: Vec<Value>) -> EndpointSlice {
    serde_json::from_value(json!({
        "metadata": {"name": "workers-1", "namespace": "lab",
                     "labels": {"kubernetes.io/service-name": "workers"}},
        "addressType": "IPv4",
        "ports": [{"name": "bridge", "port": 7700}, {"name": "other", "port": 5432}],
        "endpoints": endpoints,
    }))
    .unwrap()
}

#[test]
fn selects_healthy_peers_and_marks_only_still_serving_terminations() {
    let ready = json!({"ready": true});
    let mut entries = vec![
        pod("worker-a", "a1", "10.0.0.1", ready.clone()),
        pod(
            "worker-b",
            "b1",
            "10.0.0.2",
            json!({"ready": false, "terminating": true, "serving": true}),
        ),
        pod("self", "s1", "10.0.0.3", ready.clone()),
        pod("not-ready", "c1", "10.0.0.4", json!({"ready": false})),
        pod("no-readiness", "d1", "10.0.0.5", json!({})),
        pod(
            "terminated",
            "e1",
            "10.0.0.6",
            json!({"terminating": true, "serving": false}),
        ),
        pod(
            "not-serving",
            "f1",
            "10.0.0.7",
            json!({"ready": true, "serving": false}),
        ),
    ];
    let mut foreign = pod("foreign", "g1", "10.0.0.8", ready);
    foreign["targetRef"]["namespace"] = json!("other");
    entries.push(foreign);

    let s = settings();
    let mut nodes = BTreeMap::new();
    s.merge(slice(entries), &mut nodes).unwrap();
    let record = |id, uid, address: &str, draining| {
        let mut row = NodeRecord::new(id, uid);
        row.address = Some(address.to_owned());
        row.draining = draining;
        row
    };
    assert_eq!(
        complete(nodes).unwrap(),
        vec![
            record("worker-a", "a1", "10.0.0.1:7700", false),
            record("worker-b", "b1", "10.0.0.2:7700", true),
        ]
    );
}

#[test]
fn wrong_slice_namespace_label_port_and_family_never_grant_members() {
    let mut other_namespace = slice(vec![pod(
        "worker",
        "a1",
        "10.0.0.1",
        json!({"ready": true}),
    )]);
    other_namespace.metadata.namespace = Some("other".into());
    let mut other_label = other_namespace.clone();
    other_label.metadata.namespace = Some("lab".into());
    other_label.metadata.labels = None;
    let mut udp = slice(vec![pod(
        "worker",
        "a1",
        "10.0.0.1",
        json!({"ready": true}),
    )]);
    udp.ports.as_mut().unwrap()[0].protocol = Some("UDP".into());
    let mut ipv6 = slice(vec![pod(
        "worker",
        "a1",
        "2001:db8::1",
        json!({"ready": true}),
    )]);
    ipv6.address_type = "IPv6".into();
    let mut nodes = BTreeMap::new();
    for foreign in [other_namespace, other_label, udp, ipv6] {
        settings().merge(foreign, &mut nodes).unwrap();
    }
    assert!(nodes.is_empty());
}

#[test]
fn ambiguity_rejects_a_round_and_uid_replacement_advances_a_complete_snapshot() {
    let s = settings();
    let ready = json!({"ready": true});
    let one = |uid| slice(vec![pod("worker", uid, "10.0.0.1", ready.clone())]);
    let mut nodes = BTreeMap::new();
    s.merge(one("a1"), &mut nodes).unwrap();
    let mut cursor = Cursor::default();
    let first = cursor
        .publish(0, complete(nodes).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(first.revision, 1);
    assert_eq!(first.nodes[0].incarnation, "a1");
    assert!(cursor.publish(1, first.nodes.clone()).unwrap().is_none());
    assert_eq!(
        cursor
            .publish(0, first.nodes.clone())
            .unwrap()
            .unwrap()
            .revision,
        1
    );
    assert!(cursor.check_after(2).is_err());

    let mut interrupted = BTreeMap::new();
    s.merge(one("a1"), &mut interrupted).unwrap();
    s.merge(one("a1"), &mut interrupted).unwrap();
    assert!(s.merge(one("a2"), &mut interrupted).is_err());
    assert!(cursor.check_after(2).is_err());

    let mut next = BTreeMap::new();
    s.merge(one("a2"), &mut next).unwrap();
    let second = cursor.publish(1, complete(next).unwrap()).unwrap().unwrap();
    assert_eq!(second.revision, 2);
    assert_eq!(second.nodes[0].incarnation, "a2");
    let empty = cursor.publish(2, vec![]).unwrap().unwrap();
    assert_eq!(empty.revision, 3);
    assert!(empty.nodes.is_empty());

    let mut duplicate = BTreeMap::new();
    s.merge(
        slice(vec![
            pod("worker", "a2", "10.0.0.1", ready.clone()),
            pod("another", "b2", "10.0.0.1", ready),
        ]),
        &mut duplicate,
    )
    .unwrap();
    assert!(complete(duplicate).is_err());
}

#[test]
fn api_origin_requires_explicit_address_and_https() {
    for url in ["https://127.0.0.1:6443", "https://[::1]:6443"] {
        assert!(check_endpoint(url).is_ok(), "{url}");
    }
    for url in [
        "http://127.0.0.1:6443",
        "https://kube.test:6443",
        "https://127.0.0.1",
        "https://127.0.0.1:0",
        "https://127.0.0.1:6443/path",
        "https://127.0.0.1:6443/?token=credential",
        "https://0.0.0.0:6443",
    ] {
        assert!(check_endpoint(url).is_err(), "{url}");
    }
}

#[test]
fn accepts_only_complete_bounded_api_frames() {
    use super::client::response;
    let read = |tail: &str| response(format!("HTTP/1.1 200 OK\r\n{tail}").as_bytes());
    assert_eq!(read("content-length: 2\r\n\r\n{}").unwrap(), b"{}");
    assert_eq!(
        read("Transfer-Encoding: chunked\r\n\r\n1\r\n{\r\n1\r\n}\r\n0\r\n\r\n").unwrap(),
        b"{}"
    );
    for invalid in [
        "\r\n{}",
        "Content-Length: 2\r\n\r\n{",
        "Content-Length: 18446744073709551615\r\n\r\n{}",
        "Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
        "Content-Encoding: gzip\r\nContent-Length: 2\r\n\r\n{}",
        "Content-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n{}",
        "Transfer-Encoding: chunked\r\nContent-Length: 2\r\n\r\n{}",
        "Transfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n",
        "Transfer-Encoding: chunked\r\n\r\n3\r\n{}",
    ] {
        assert!(read(invalid).is_err(), "accepted {invalid:?}");
    }
    assert!(read(&format!("X: {}\r\n\r\n", "x".repeat(65536))).is_err());
    for code in [403, 410, 429, 503] {
        let s = format!("HTTP/1.1 {code} Error\r\nContent-Length: 2\r\n\r\n{{}}");
        let err = response(s.as_bytes()).unwrap_err().to_string();
        assert!(err.contains(&code.to_string()));
        assert!(!err.contains("{}"));
    }
}

#[test]
fn all_pages_must_describe_one_snapshot_before_publication() {
    use super::client::collect;
    let page = |name: &str, version: &str, next: &str| {
        let addr = if name == "a" { "10.1.0.1" } else { "10.1.0.2" };
        serde_json::to_vec(&json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSliceList",
            "metadata": {"resourceVersion": version, "continue": next},
            "items": [slice(vec![pod(name, name, addr, json!({"ready": true}))])],
        }))
        .unwrap()
    };
    let s = settings();
    let pages = |version: &str, next: &str| {
        let mut reads = 0;
        let result = collect(&s, |token| {
            reads += 1;
            match token {
                None => Ok(page("a", "42", "second")),
                Some("second") => Ok(page("b", version, next)),
                _ => panic!("unexpected page"),
            }
        });
        assert_eq!(reads, 2);
        result
    };
    let mut cursor = Cursor::default();
    let original = cursor
        .publish(0, pages("42", "").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(original.nodes.len(), 2);
    assert!(pages("43", "").is_err());
    assert!(pages("42", "second").is_err());
    assert!(pages("", "").is_err());
    assert!(
        collect(&s, |token| match token {
            None => Ok(page("a", "42", "second")),
            _ => Err("HTTP 410".into()),
        })
        .is_err()
    );
    assert!(
        cursor
            .publish(1, pages("42", "").unwrap())
            .unwrap()
            .is_none()
    );
}
