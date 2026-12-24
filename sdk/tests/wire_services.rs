#![cfg(feature = "wire")]
use plugin_sdk::{
    channel::{Endpoint, Exchange, Identity, Parent, Remote},
    envelope::{Body, Envelope, Outcome, ReceivedEnvelope, Stage},
    host::{self, ChannelLimits, QueueLimits, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Poll, Waker},
};
use tokio::sync::Semaphore;
#[service(key = "memory", version = "1.1", wire)]
trait Memory {
    #[method(name = "searchText")]
    async fn search(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String>;
}
struct Store(Arc<Semaphore>, Arc<AtomicUsize>);
impl Memory for Store {
    async fn search(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String> {
        self.1.fetch_add(1, SeqCst);
        self.0.acquire().await?.forget();
        if ctx.cancelled() {
            self.1.fetch_add(10, SeqCst);
        }
        Ok(query)
    }
}
fn req(id: &str) -> Value {
    json!({"source":"js","scopeId":"app","revision":3,"protocolVersion":"0.1","kind":"request","key":"memory","version":"1.0","method":"searchText","requestId":id,"payload":"q"})
}
fn cancel(id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"source":"js","scopeId":"app","revision":3,"protocolVersion":"0.1","kind":"cancel","version":"1.0","requestId":id})).unwrap()
}
fn error(f: Envelope, code: &str, started: bool, stage: Stage) {
    let Body::Response(Outcome::Error { error, .. }) = f.body else {
        panic!("expected error")
    };
    assert_eq!(error.code, code);
    assert_eq!(error.started, Some(started));
    assert_eq!(error.stage, stage);
}
fn js() -> Identity {
    Identity::new("js", "app", 3).unwrap()
}
fn rust() -> Identity {
    Identity::new("rust", "app", 1).unwrap()
}
fn step<F: Future>(f: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}
#[tokio::test]
async fn decoded_and_raw_frames_share_admission_cancellation_and_exact_byte_charges() {
    let mut builder = host::builder();
    builder.service_backpressure(false); // Verify the explicit fail-fast wire error.
    builder.service_channel(
        "store",
        ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::new(3, 512).unwrap()),
    );
    let gate = Arc::new(Semaphore::new(0));
    let hits = Arc::new(AtomicUsize::new(0));
    let (g, h) = (gate.clone(), hits.clone());
    host::register(
        &mut builder,
        Manifest::new("store")
            .provide::<MemoryService>(1)
            .scheduling(Scheduling {
                execution: Execution::Async,
                ..Scheduling::default()
            }),
        move |c| c.provide::<MemoryService>(Store(g.clone(), h.clone())),
    )
    .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("app", Target::from_ids(&["store"]))
        .unwrap();
    let ch = Endpoint::bind(
        kernel.service::<MemoryService>("app").unwrap(),
        rust(),
        js(),
        &["searchText"],
    )
    .unwrap();
    let mut bytes = serde_json::to_vec(&req("queued")).unwrap();
    bytes.resize(512, b' ');
    let frame = ReceivedEnvelope::decode(&bytes).unwrap();
    drop(bytes);
    assert_eq!(frame.wire_len(), 512);
    assert!(frame.message().encode().unwrap().len() < 512);
    let raw = serde_json::to_vec(&req("active")).unwrap();
    let first = ch.receive(&raw);
    let waiting = ch.receive_decoded(frame, Default::default());
    // A routing frame must not be duplicated across suspension points.
    // This is a build-time regression guard, not a promise of ABI layout.
    assert!(size_of::<ReceivedEnvelope>() <= 2 * size_of::<usize>());
    for size in [size_of_val(&first), size_of_val(&waiting)] {
        assert!(
            size < 2 * size_of::<Envelope>(),
            "oversized receive future: {size}"
        );
    }
    assert_eq!(ch.load().unwrap().unwrap().admitted, 0);
    let mut first = Box::pin(first);
    assert!(step(first.as_mut()).is_pending());
    let mut waiting = Box::pin(waiting);
    assert!(step(waiting.as_mut()).is_pending());
    assert_eq!(ch.load().unwrap().unwrap().queued_bytes, 512);
    error(
        ch.receive(&serde_json::to_vec(&req("extra")).unwrap())
            .await
            .unwrap(),
        "queue_full",
        false,
        Stage::Queue,
    );
    let mut foreign = req("other");
    foreign["revision"] = json!(4);
    let foreign = ReceivedEnvelope::decode(&serde_json::to_vec(&foreign).unwrap()).unwrap();
    assert!(
        ch.receive_decoded(foreign, Default::default())
            .await
            .is_err()
    );
    let mut forged: Value = serde_json::from_slice(&cancel("queued")).unwrap();
    forged["scopeId"] = json!("elsewhere");
    assert!(
        ch.cancel_decoded(ReceivedEnvelope::decode(&serde_json::to_vec(&forged).unwrap()).unwrap())
            .is_err()
    );
    assert!(step(waiting.as_mut()).is_pending());
    assert!(
        ch.cancel_decoded(ReceivedEnvelope::decode(&cancel("queued")).unwrap())
            .unwrap()
    );
    error(waiting.await.unwrap(), "cancelled", false, Stage::Queue);
    assert_eq!(ch.load().unwrap().unwrap().queued_bytes, 0);
    gate.add_permits(1);
    assert!(matches!(
        first.await.unwrap().body,
        Body::Response(Outcome::Ok { .. })
    ));
    assert_eq!(hits.load(SeqCst), 1);
    ch.close().await;
}
#[tokio::test]
async fn forwarded_and_local_calls_share_permits_and_running_cancellation_waits_for_actual_completion()
 {
    let mut builder = host::builder();
    builder.service_channel(
        "store",
        ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::new(1, 4096).unwrap()),
    );
    let gate = Arc::new(Semaphore::new(0));
    let hit = Arc::new(AtomicUsize::new(0));
    let (g, h) = (gate.clone(), hit.clone());
    host::register(
        &mut builder,
        Manifest::new("store")
            .provide::<MemoryService>(1)
            .scheduling(Scheduling {
                execution: Execution::Async,
                ..Scheduling::default()
            }),
        move |c| c.provide::<MemoryService>(Store(g.clone(), h.clone())),
    )
    .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("app", Target::from_ids(&["store"]))
        .unwrap();
    let get = || kernel.service::<MemoryService>("app").unwrap();
    assert!(Endpoint::bind(get(), rust(), js(), &["search"]).is_err());
    let ch = Endpoint::bind(get(), rust(), js(), &["searchText"]).unwrap();
    assert_eq!(
        ch.grant(),
        json!({"key":"memory","version":"1.1","methods":["searchText"],"arity":{"searchText":1}})
    );
    let a = serde_json::to_vec(&req("a")).unwrap();
    let b = serde_json::to_vec(&req("b")).unwrap();
    let local = get();
    let mut first = Box::pin(ch.receive(&a));
    let mut second = Box::pin(ch.receive(&b));
    assert!(step(first.as_mut()).is_pending());
    assert!(step(second.as_mut()).is_pending());
    let load = local.load().unwrap().unwrap();
    assert_eq!(
        (load.running, load.queued, load.queued_bytes),
        (1, 1, b.len())
    );
    assert_eq!(hit.load(SeqCst), 1);
    error(
        ch.receive(&b).await.unwrap(),
        "duplicate",
        false,
        Stage::Admission,
    );
    let client = MemoryService::bind(&local);
    let mut other = Box::pin(client.search("other".into()));
    assert!(step(other.as_mut()).is_pending());
    let load = local.load().unwrap().unwrap();
    assert_eq!(
        (
            load.queued,
            load.queued_bytes,
            load.backpressured,
            load.rejected
        ),
        (1, b.len(), 1, 0)
    );
    drop(other);
    assert_eq!(local.load().unwrap().unwrap().backpressured, 0);
    assert!(ch.cancel(&cancel("b")).unwrap());
    error(second.await.unwrap(), "cancelled", false, Stage::Queue);
    assert_eq!(ch.load().unwrap().unwrap().queued_bytes, 0);
    assert!(ch.cancel(&cancel("a")).unwrap());
    assert!(step(first.as_mut()).is_pending());
    assert_eq!(ch.load().unwrap().unwrap().running, 1);
    gate.add_permits(1);
    error(first.await.unwrap(), "cancelled", true, Stage::Execution);
    assert_eq!(hit.load(SeqCst), 11);
    assert!(!ch.cancel(&cancel("a")).unwrap());
    assert_eq!(ch.load().unwrap().unwrap().running, 0);
    gate.add_permits(1);
    let ok = ch.receive(&b).await.unwrap();
    assert!(matches!(ok.body,Body::Response(Outcome::Ok{payload,..}) if payload=="q"));
    for (key, value, code) in [
        ("key", json!("wrong"), "unsupported"),
        ("name", json!("alias"), "unsupported"),
        ("payload", json!({}), "invalid_payload"),
        ("method", json!("search"), "unsupported"),
        ("version", json!("1.2"), "unsupported"),
        ("deadline", json!(0), "deadline_exceeded"),
        ("parentRequestId", json!("fake"), "unknown_parent"),
    ] {
        let mut bad = req("q");
        bad[key] = value;
        error(
            ch.receive(&serde_json::to_vec(&bad).unwrap())
                .await
                .unwrap(),
            code,
            false,
            Stage::Admission,
        );
    }
    for key in ["source", "scopeId", "revision"] {
        let mut bad = req("q");
        bad[key] = if key == "revision" {
            json!(2)
        } else {
            json!("attacker")
        };
        assert!(
            ch.receive(&serde_json::to_vec(&bad).unwrap())
                .await
                .is_err()
        );
    }
    assert_eq!(hit.load(SeqCst), 12);
}
#[service(key = "text", version = "1.0", wire)]
trait Text {
    fn join(&self, a: &str, b: u32) -> Result<String>;
    fn ready(&self) -> Result<bool>;
}
struct Printer;
impl Text for Printer {
    fn join(&self, a: &str, b: u32) -> Result<String> {
        Ok(format!("{a}{b}"))
    }
    fn ready(&self) -> Result<bool> {
        Ok(true)
    }
}
#[tokio::test]
async fn synchronous_wire_methods_preserve_external_names_arity_and_named_binding() {
    let mut builder = host::builder();
    host::register(
        &mut builder,
        Manifest::new("printer").provide_named::<TextService>("alt", 0),
        |c| c.provide_named::<TextService>("alt", Printer),
    )
    .unwrap();
    let k = builder.build();
    k.set_target("app", Target::from_ids(&["printer"])).unwrap();
    let ch = Endpoint::bind(
        k.service_named::<TextService>("app", "alt").unwrap(),
        rust(),
        js(),
        &["join", "ready"],
    )
    .unwrap();
    assert_eq!(
        ch.grant(),
        json!({"key":"text","version":"1.0","name":"alt","methods":["join","ready"],"arity":{"join":2,"ready":0}})
    );
    let read_only = Endpoint::bind(
        k.service_named::<TextService>("app", "alt").unwrap(),
        rust(),
        js(),
        &["ready"],
    )
    .unwrap();
    assert_eq!(
        read_only.grant(),
        json!({"key":"text","version":"1.0","name":"alt","methods":["ready"],"arity":{"ready":0}})
    );
    for (method, payload, want) in [
        ("join", json!(["a", 3]), json!("a3")),
        ("ready", Value::Null, json!(true)),
    ] {
        let mut msg = req("q");
        msg["key"] = json!("text");
        msg["method"] = json!(method);
        msg["payload"] = payload;
        msg["name"] = json!("alt");
        let res = ch
            .receive(&serde_json::to_vec(&msg).unwrap())
            .await
            .unwrap();
        assert!(matches!(res.body,Body::Response(Outcome::Ok{payload,..}) if payload==want))
    }
}
struct Back;
impl Exchange for Back {
    fn exchange<'a>(
        &'a self,
        request: Envelope,
        _: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        Box::pin(async move {
            let Body::Request {
                request_id,
                method,
                payload,
                ..
            } = request.body
            else {
                unreachable!()
            };
            assert_eq!(method, "searchText");
            Ok(Envelope {
                source: "js".into(),
                revision: 3,
                body: Body::Response(Outcome::Ok {
                    request_id,
                    payload,
                }),
                ..request
            })
        })
    }
}
#[tokio::test]
async fn async_remote_proxy_registers_like_a_local_plugin() {
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("memory").provide::<MemoryService>(1),
        |c| c.provide::<MemoryService>(Remote::<MemoryService>::new(rust(), js(), Back)),
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["memory"])).unwrap();
    assert_eq!(
        MemoryService::bind(&k.service::<MemoryService>("app").unwrap())
            .search("live".into())
            .await
            .unwrap(),
        "live"
    );
}

#[tokio::test]
async fn closing_cancels_the_queue_but_waits_for_started_handlers_and_all_observers() {
    let mut b = host::builder();
    let gate = Arc::new(Semaphore::new(0));
    let hit = Arc::new(AtomicUsize::new(0));
    let (g, h) = (gate.clone(), hit.clone());
    b.service_channel(
        "store",
        ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::new(1, 4096).unwrap()),
    );
    host::register(
        &mut b,
        Manifest::new("store").provide::<MemoryService>(1),
        move |c| c.provide::<MemoryService>(Store(g.clone(), h.clone())),
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["store"])).unwrap();
    let ep = Endpoint::bind(
        k.service::<MemoryService>("app").unwrap(),
        rust(),
        js(),
        &["searchText"],
    )
    .unwrap();
    let a = serde_json::to_vec(&req("one")).unwrap();
    let b = serde_json::to_vec(&req("two")).unwrap();
    let mut one = Box::pin(ep.receive(&a));
    let mut two = Box::pin(ep.receive(&b));
    assert!(step(one.as_mut()).is_pending());
    assert!(step(two.as_mut()).is_pending());
    let mut abandoned = Box::pin(ep.close());
    let mut waiting = Box::pin(ep.close());
    assert!(step(abandoned.as_mut()).is_pending());
    assert!(step(waiting.as_mut()).is_pending());
    drop(abandoned);
    assert!(!ep.shutdown());
    error(two.await.unwrap(), "cancelled", false, Stage::Queue);
    error(
        ep.receive(&b).await.unwrap(),
        "closed",
        false,
        Stage::Admission,
    );
    let snapshot = ep.load().unwrap().unwrap();
    assert_eq!((snapshot.running, snapshot.queued), (1, 0));
    assert!(step(waiting.as_mut()).is_pending());
    gate.add_permits(1);
    error(one.await.unwrap(), "cancelled", true, Stage::Execution);
    waiting.await;
    ep.close().await;
    assert_eq!(hit.load(SeqCst), 11);
    assert_eq!(ep.load().unwrap().unwrap().running, 0);
}

#[service(key = "internal", version = "1.0", wire)]
trait Internal {
    async fn save(&self, text: String) -> Result<String>;
}
#[derive(Clone, Default)]
struct PendingExchange(Arc<std::sync::Mutex<Vec<Envelope>>>);
impl Exchange for PendingExchange {
    fn exchange<'a>(
        &'a self,
        request: Envelope,
        _: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        self.0.lock().unwrap().push(request);
        Box::pin(std::future::pending())
    }
    fn cancel(&self, request: Envelope) {
        self.0.lock().unwrap().push(request)
    }
}
#[tokio::test]
async fn generated_proxy_propagates_parent_and_cancels_once_even_when_the_method_omits_ctx() {
    let mut b = host::builder();
    let trace = PendingExchange::default();
    let t = trace.clone();
    host::register(
        &mut b,
        Manifest::new("bridge").provide::<InternalService>(0),
        move |c| {
            c.provide::<InternalService>(Remote::<InternalService>::new(rust(), js(), t.clone()))
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["bridge"])).unwrap();
    let endpoint = Endpoint::bind(
        k.service::<InternalService>("app").unwrap(),
        rust(),
        js(),
        &["save"],
    )
    .unwrap();
    let mut value = req("origin");
    value["key"] = json!("internal");
    value["method"] = json!("save");
    let deadline = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10000;
    value["deadline"] = json!(deadline);
    let bytes = serde_json::to_vec(&value).unwrap();
    let mut incoming = Box::pin(endpoint.receive(&bytes));
    assert!(step(incoming.as_mut()).is_pending());
    assert_eq!(trace.0.lock().unwrap().len(), 1);
    assert!(endpoint.cancel(&cancel("origin")).unwrap());
    assert!(step(incoming.as_mut()).is_pending());
    assert_eq!(trace.0.lock().unwrap().len(), 2);
    drop(incoming);
    let frames = trace.0.lock().unwrap();
    assert_eq!(frames.len(), 2);
    let Body::Request {
        parent_request_id,
        request_id,
        deadline: forwarded,
        ..
    } = &frames[0].body
    else {
        panic!("expected request")
    };
    assert_eq!(parent_request_id.as_deref(), Some("origin"));
    assert!(forwarded.is_some_and(|end| end <= deadline && end > deadline - 1000));
    let Body::Cancel {
        request_id: cancelled,
    } = &frames[1].body
    else {
        panic!("expected cancel")
    };
    assert_eq!(cancelled, request_id);
    assert_eq!(endpoint.load().unwrap().unwrap().running, 0);
}

#[tokio::test]
async fn inbound_cancellation_interrupts_a_sleeping_callback_and_frees_the_clock() {
    use std::time::Duration;
    struct Waiting;
    impl Memory for Waiting {
        async fn search(&self, c: &Ctx<'_, Call>, q: String) -> Result<String> {
            if q == "probe" {
                c.timeout(Duration::from_millis(2)).await?;
                let mut ticks = c.interval(Duration::from_millis(2))?;
                ticks.next().await?;
                ticks.next().await?;
                assert!(c.interval(Duration::ZERO).is_err());
            } else {
                c.sleep(Duration::from_secs(3600)).await?;
            }
            Ok(q)
        }
    }
    let mut builder = host::builder();
    host::register(
        &mut builder,
        Manifest::new("store").provide::<MemoryService>(1),
        |c| c.provide::<MemoryService>(Waiting),
    )
    .unwrap();
    let k = builder.build();
    k.set_target("app", Target::from_ids(&["store"])).unwrap();
    let ch = Endpoint::bind(
        k.service::<MemoryService>("app").unwrap(),
        rust(),
        js(),
        &["searchText"],
    )
    .unwrap();
    let bytes = serde_json::to_vec(&req("a")).unwrap();
    let mut active = Box::pin(ch.receive(&bytes));
    assert!(step(active.as_mut()).is_pending());
    assert_eq!(ch.load().unwrap().unwrap().running, 1);
    assert!(ch.cancel(&cancel("a")).unwrap());
    let reply = tokio::time::timeout(Duration::from_secs(2), active)
        .await
        .unwrap()
        .unwrap();
    error(reply, "cancelled", true, Stage::Execution);
    assert_eq!(ch.load().unwrap().unwrap().running, 0);
    let mut probe = req("b");
    probe["payload"] = json!("probe");
    let response = ch
        .receive(&serde_json::to_vec(&probe).unwrap())
        .await
        .unwrap();
    assert!(matches!(response.body,Body::Response(Outcome::Ok{payload,..}) if payload=="probe"));
    ch.close().await;
}

#[tokio::test]
async fn callback_with_an_omitted_or_later_deadline_retains_parent_budget() {
    use plugin_sdk::host::CallOptions;
    use std::time::{Duration, Instant};
    struct Recorder(Instant);
    impl Memory for Recorder {
        async fn search(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String> {
            assert_eq!(ctx.deadline(), Some(self.0));
            Ok(query)
        }
    }
    struct Callback(Arc<Endpoint<MemoryService>>);
    impl Exchange for Callback {
        fn exchange<'a>(
            &'a self,
            request: Envelope,
            parent: Parent<'a>,
        ) -> ServiceFuture<'a, Result<Envelope>> {
            Box::pin(async move {
                let Body::Request {
                    request_id,
                    payload,
                    ..
                } = request.body
                else {
                    unreachable!()
                };
                for mode in 0..4 {
                    let mut child = req("callback");
                    child["parentRequestId"] = json!(request_id);
                    if mode % 2 == 1 {
                        child["deadline"] = json!(4_100_000_000_000_u64);
                    }
                    let bytes = serde_json::to_vec(&child)?;
                    let response = if mode < 2 {
                        self.0
                            .receive_callback(&bytes, CallOptions::default(), &parent)
                            .await?
                    } else {
                        self.0
                            .receive_callback_decoded(
                                ReceivedEnvelope::decode(&bytes)?,
                                CallOptions::default(),
                                &parent,
                            )
                            .await?
                    };
                    assert!(matches!(response.body, Body::Response(Outcome::Ok { .. })));
                }
                Ok(Envelope {
                    source: "js".into(),
                    revision: 3,
                    body: Body::Response(Outcome::Ok {
                        request_id,
                        payload,
                    }),
                    ..request
                })
            })
        }
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut target = host::builder();
    host::register(
        &mut target,
        Manifest::new("target").provide::<MemoryService>(1),
        move |c| c.provide::<MemoryService>(Recorder(deadline)),
    )
    .unwrap();
    let target = target.build();
    target
        .set_target("app", Target::from_ids(&["target"]))
        .unwrap();
    let ep = Arc::new(
        Endpoint::bind(
            target.service::<MemoryService>("app").unwrap(),
            rust(),
            js(),
            &["searchText"],
        )
        .unwrap(),
    );
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("client").provide::<MemoryService>(1),
        move |c| {
            c.provide::<MemoryService>(Remote::<MemoryService>::new(
                rust(),
                js(),
                Callback(ep.clone()),
            ))
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["client"])).unwrap();
    let handle = k.service::<MemoryService>("app").unwrap();
    let value = MemoryService::bind_with(&handle, CallOptions::default().with_deadline(deadline))
        .search("live".into())
        .await
        .unwrap();
    assert_eq!(value, "live");
}
