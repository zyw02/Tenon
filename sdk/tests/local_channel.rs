#![cfg(feature = "wire")]
use plugin_sdk::{
    channel::{Admission, AdmissionService, Endpoint, Identity},
    host::{self, ChannelLimits, Kernel, QueueLimits, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{num::NonZeroUsize, time::Duration};

struct Ticket;
impl Admission for Ticket {
    async fn run(&self, _: String) -> Result<()> {
        Ok(())
    }
}
fn n(x: usize) -> NonZeroUsize {
    NonZeroUsize::new(x).unwrap()
}
fn setup(timeout: Option<Duration>) -> (Kernel, Endpoint<AdmissionService>) {
    let mut b = host::builder();
    let mut limits = ChannelLimits::new(n(4), QueueLimits::new(3, 4096).unwrap());
    if let Some(d) = timeout {
        limits = limits.with_timeout(d);
    }
    b.service_channel("provider", limits);
    host::register(
        &mut b,
        Manifest::new("provider")
            .provide::<AdmissionService>(0)
            .scheduling(Scheduling {
                concurrency: Concurrency::Limited(n(8)),
                execution: Execution::Async,
                ..Scheduling::default()
            }),
        |ctx| ctx.provide::<AdmissionService>(Ticket),
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["provider"]))
        .unwrap();
    let endpoint = Endpoint::bind(
        k.service::<AdmissionService>("app").unwrap(),
        Identity::new("kernel", "app", 2).unwrap(),
        Identity::new("host", "app", 3).unwrap(),
        &["run"],
    )
    .unwrap();
    (k, endpoint)
}
fn receipt(g: &Value) -> Value {
    json!({"kind":"local-drained","holder":g["holder"],"leaseId":g["leaseId"],"revision":g["revision"],
        "load":{"running":0,"queued":0,"queuedBytes":0,"peakRunning":4,"peakQueued":3,"peakQueuedBytes":g["entryBytes"].as_u64().unwrap()*3,
        "admitted":7,"settled":7,"backpressured":0,"peakBackpressured":2,"rejected":2,"cancelled":0,"expired":0}})
}
#[test]
fn admission_budget_and_drain_receipt_belong_to_one_grant() {
    let (k, mut e) = setup(Some(Duration::from_millis(43)));
    let grant = e.delegate_local("skills", "1.0", &["get", "list"]).unwrap();
    let g = grant.grant();
    assert_eq!(g["backpressure"], true);
    assert_eq!(g["maxInFlight"], 4);
    assert_eq!(g["queueCapacity"], 3);
    assert_eq!(g["queueBytes"], 4096);
    assert_eq!(g["timeoutMs"], 43);
    assert_eq!(g["service"]["methods"], json!(["get", "list"]));
    assert_eq!(g["component"], "provider");
    assert_eq!(g["scopeId"], "app");
    let good = receipt(g);
    let bytes = serde_json::to_vec(&good).unwrap();
    let other = k.service::<AdmissionService>("app").unwrap();
    for (field, value) in [
        ("running", 1u64),
        ("settled", 6),
        ("peakRunning", 5),
        ("queued", 1),
        ("backpressured", 1),
        ("peakBackpressured", 8),
        ("queuedBytes", 10),
        ("peakQueuedBytes", 1),
        ("expired", 1 << 54),
    ] {
        let mut bad = good.clone();
        bad["load"][field] = value.into();
        assert!(
            grant
                .check_receipt(&serde_json::to_vec(&bad).unwrap())
                .is_err(),
            "{field}"
        );
        assert_eq!(other.load().unwrap().unwrap().ready_replicas, 0);
    }
    for (field, value) in [
        ("kind", json!("fake")),
        ("leaseId", json!("fake")),
        ("revision", json!(31)),
        ("holder", g["issuer"].clone()),
        ("extra", json!(null)),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        assert!(
            grant
                .check_receipt(&serde_json::to_vec(&bad).unwrap())
                .is_err()
        );
    }
    let mut missing = good.clone();
    missing["load"]
        .as_object_mut()
        .unwrap()
        .remove("backpressured");
    assert!(
        grant
            .check_receipt(&serde_json::to_vec(&missing).unwrap())
            .is_err()
    );
    assert!(grant.check_receipt(br#"{}"#).is_err());
    assert_eq!(grant.drained(&bytes).unwrap().admitted, 7);
    let load = e.load().unwrap().unwrap();
    assert_eq!(load.peak_backpressured, 2);
    assert_eq!(
        (load.admitted, load.rejected, load.ready_replicas),
        (7, 2, 1)
    );
    let next = e.delegate_local("skills", "1.0", &["get"]).unwrap();
    assert!(next.check_receipt(&bytes).is_err());
    next.worker_exited();
    assert_eq!(e.load().unwrap().unwrap().admitted, 7);
}
#[test]
fn invalid_contract_scope_and_deadline_fail_before_publication() {
    let (k, mut e) = setup(None);
    for methods in [
        &[][..],
        &["get", "get"][..],
        &["then"],
        &["ctx"],
        &["__proto__"],
        &["constructor"],
        &["  "],
    ] {
        assert!(e.delegate_local("skills", "1.0", methods).is_err());
    }
    assert!(e.delegate_local(" ", "1.0", &["get"]).is_err());
    assert!(e.delegate_local("skills", "1.0.0", &["get"]).is_err());
    let mut other = Endpoint::bind(
        k.service::<AdmissionService>("app").unwrap(),
        Identity::new("kernel", "other", 2).unwrap(),
        Identity::new("host", "app", 3).unwrap(),
        &["run"],
    )
    .unwrap();
    assert!(other.delegate_local("skills", "1.0", &["get"]).is_err());
    assert_eq!(e.load().unwrap().unwrap().ready_replicas, 1);
    e.shutdown();
    assert!(e.delegate_local("skills", "1.0", &["get"]).is_err());
    for timeout in [
        Duration::from_nanos(100),
        Duration::from_micros(1200),
        Duration::from_secs(u32::MAX as u64),
    ] {
        let (_k, mut e) = setup(Some(timeout));
        assert!(e.delegate_local("skills", "1.0", &["get"]).is_err());
        assert_eq!(e.load().unwrap().unwrap().ready_replicas, 1);
    }
}
#[tokio::test]
async fn activation_withdrawal_interrupts_an_idle_route() {
    let (k, mut e) = setup(None);
    let mut g = e.delegate_local("skills", "1.0", &["get"]).unwrap();
    let r = serde_json::to_vec(&receipt(g.grant())).unwrap();
    let (revoked, ()) = tokio::join!(biased;tokio::time::timeout(Duration::from_secs(2),g.revoked()),async {
        k.set_target("app",Target::default()).unwrap();
    });
    assert!(revoked.is_ok());
    g.drained(&r).unwrap();
    assert_eq!(k.collect_retired(Duration::from_secs(2)).pending, 0);
    assert!(e.delegate_local("skills", "1.0", &["get"]).is_err());
}
