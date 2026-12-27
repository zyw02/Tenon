//! Two native Bridge nodes exercise an opt-in typed plugin service over a
//! real Unix socket pair. The Bridge carrier sees the regular SDK envelopes.
#![cfg(unix)]

use bridge::{Limits, NodeBuilder, Result};
use bridge_values::{KINDS, WireValue};
use plugin_sdk::{
    channel::RemoteError,
    host::{self, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio::{net::UnixStream, time::timeout};

const PROVIDER_FRAME_LIMIT: usize = 128 * 1024;
const LARGE_BYTES: usize = 80 * 1024;

#[service(key = "typed-values", version = "1.0", wire)]
trait Values {
    async fn typed(&self, value: WireValue) -> Result<WireValue>;
    async fn json(&self, value: Value) -> Result<Value>;
    async fn oversized_blob(&self) -> Result<WireValue>;
}

struct Echo(Arc<AtomicUsize>);

impl Values for Echo {
    async fn typed(&self, value: WireValue) -> Result<WireValue> {
        self.0.fetch_add(1, SeqCst);
        Ok(value)
    }

    async fn json(&self, value: Value) -> Result<Value> {
        Ok(value)
    }

    async fn oversized_blob(&self) -> Result<WireValue> {
        Ok(WireValue::bytes(&vec![0xA5; PROVIDER_FRAME_LIMIT]))
    }
}

fn all_kinds() -> Result<WireValue> {
    Ok(WireValue::parse(json!({"type":"list","value":[
        {"type":"instant","value":"2024-02-29T00:00:00.123456789Z"},
        {"type":"datetime","value":"2024-02-29T23:59:59.987654321"},
        {"type":"date","value":"2000-02-29"},
        {"type":"time","value":"23:59:59.000000001"},
        WireValue::bytes(&[0, 127, 128, 255]).into_wire(),
        {"type":"map","value":[
            [{"type":"data","value":"z"},{"type":"record","value":{
                "text":{"type":"data","value":"十种值 🌱"}
            }}],
            [{"type":"data","value":"a"},{"type":"decimal","value":"-0.01000"}]
        ]},
        {"type":"set","value":[
            {"type":"data","value":true},
            {"type":"data","value":1},
            {"type":"data","value":"1"}
        ]},
        {"type":"bigint","value":"-900719925474099312345678901234567890"},
        {"type":"decimal","value":"10000000000000000000.01000"},
        {"type":"uuid","value":"a9a6bdf2-e8f5-490a-8f13-6bc9cf189492"}
    ]}))?)
}

#[tokio::test]
async fn typed_values_and_frame_limits_over_a_native_bridge_socket() -> Result<()> {
    timeout(Duration::from_secs(15), exercise()).await?
}

async fn exercise() -> Result<()> {
    let mut client = NodeBuilder::new("client", "client-app");
    client.peer("server").import::<ValuesService>("proxy")?;
    let calls = Arc::new(AtomicUsize::new(0));
    let client = client.start(Target::default()).await?;
    let server = provider(&calls).await?;
    let (socket, peer) = UnixStream::pair()?;
    let uid = socket.peer_cred()?.uid();
    let (outbound, inbound) = tokio::try_join!(
        client.attach_local("server", socket, uid),
        server.attach_local("client", peer, uid),
    )?;
    let (status, _) = tokio::try_join!(outbound.ready(), inbound.ready())?;
    let service = client
        .kernel()
        .service::<ValuesService>("client-app")
        .ok_or("missing remote values service")?;
    let remote = ValuesService::bind(&service);

    let expected = all_kinds()?;
    let actual = remote.typed(expected.clone()).await?;
    assert_eq!(actual.required_kinds().collect::<Vec<_>>(), KINDS);
    assert_eq!(actual, expected);
    let returned_kinds: Vec<_> = actual.wire()["value"]
        .as_array()
        .ok_or("missing returned values")?
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(returned_kinds, KINDS);

    let lookalike = json!({"type":"bytes","value":"invalid as a bytes tag!",
        "nested":{"type":"reference","value":{"id":1}}});
    assert_eq!(remote.json(lookalike.clone()).await?, lookalike);
    let wrapped = WireValue::data(lookalike)?;
    let actual = remote.typed(wrapped.clone()).await?;
    assert_eq!(actual, wrapped);
    assert_eq!(actual.required_kinds().count(), 0);

    let source: Vec<_> = (0..LARGE_BYTES).map(|i| (i % 251) as u8).collect();
    let actual = remote.typed(WireValue::bytes(&source)).await?;
    assert_eq!(actual.decode_bytes().as_deref(), Some(source.as_slice()));
    assert_eq!(calls.load(SeqCst), 3);

    let oversized = vec![0; PROVIDER_FRAME_LIMIT];
    assert!(remote.typed(WireValue::bytes(&oversized)).await.is_err());
    let error = remote.oversized_blob().await.unwrap_err();
    let failure = error
        .downcast_ref::<RemoteError>()
        .ok_or("expected remote response limit")?;
    assert_eq!(failure.0.code, "result_too_large");
    assert_eq!(
        calls.load(SeqCst),
        3,
        "oversized request reached the provider"
    );

    assert_eq!(remote.typed(expected.clone()).await?, expected);
    assert_eq!(calls.load(SeqCst), 4);
    assert_eq!(client.status("server")?.epoch, status.epoch);
    outbound.close().await?;
    inbound.wait().await
}

async fn provider(calls: &Arc<AtomicUsize>) -> Result<bridge::Node> {
    let mut server = NodeBuilder::new("server", "server-app");
    server.limits(Limits {
        max_frame: PROVIDER_FRAME_LIMIT,
        ..Limits::default()
    });
    server.peer("client").export::<ValuesService>()?;
    let observed = Arc::clone(calls);
    host::register(
        server.kernel(),
        Manifest::new("echo").provide::<ValuesService>(0),
        move |ctx| ctx.provide::<ValuesService>(Echo(observed.clone())),
    )?;

    server.start(Target::from_ids(&["echo"])).await
}

#[cfg(feature = "process")]
#[path = "support/cordis.rs"]
mod cordis;

#[cfg(feature = "process")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node.js and the locked Cordis dependencies"]
async fn native_cordis_values_round_trip_without_changing_plain_json() -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let node = provider(&calls).await?;
    cordis::twice(&node, "client", "verification/approved-values.mjs").await?;
    assert_eq!(calls.load(SeqCst), 2);
    Ok(())
}
