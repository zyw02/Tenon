#![cfg(feature = "wire")]
//! Separate integration binary: both simulated processes issue sdk-1 first.
use plugin_sdk::{
    channel::{Endpoint, Exchange, Identity, Parent, Remote},
    envelope::{Body, Envelope, Outcome},
    host::{self, Target},
    prelude::*,
};
use serde_json::json;

#[service(key = "reverse", version = "1.0", wire)]
trait Reverse {
    async fn get(&self) -> Result<String>;
}
#[service(key = "entry", version = "1.0", wire)]
trait Entry {
    async fn act(&self, c: &Ctx<'_, Call>) -> Result<String>;
}
struct Relay;
impl Entry for Relay {
    async fn act(&self, c: &Ctx<'_, Call>) -> Result<String> {
        c.reverse().get().await
    }
}
struct Reply;
impl Exchange for Reply {
    fn exchange<'a>(&'a self, req: Envelope, _: Parent<'a>) -> ServiceFuture<'a, Result<Envelope>> {
        Box::pin(async move {
            let bytes = req.encode()?;
            let Body::Request {
                request_id,
                parent_request_id,
                ..
            } = Envelope::decode(&bytes)?.body
            else {
                panic!()
            };
            assert_eq!(parent_request_id.as_deref(), Some("sdk-1"));
            assert_ne!(request_id, "sdk-1");
            Ok(Envelope {
                source: "caller".into(),
                body: Body::Response(Outcome::Ok {
                    request_id,
                    payload: json!("ok"),
                }),
                ..req
            })
        })
    }
}

#[tokio::test]
async fn first_reverse_request_is_never_its_own_parent() -> Result<()> {
    let mut b = host::builder();
    let local = Identity::new("provider", "s", 1)?;
    let peer = Identity::new("caller", "s", 1)?;
    let (src, dst) = (local.clone(), peer.clone());
    host::register(
        &mut b,
        Manifest::new("reverse").provide::<ReverseService>(0),
        move |ctx| {
            ctx.provide::<ReverseService>(Remote::<ReverseService>::new(
                src.clone(),
                dst.clone(),
                Reply,
            ))
        },
    )?;
    host::register(
        &mut b,
        Manifest::new("entry")
            .provide::<EntryService>(0)
            .inject::<ReverseService>(0),
        |ctx| ctx.provide::<EntryService>(Relay),
    )?;
    let k = b.build();
    k.set_target_async("s", Target::from_ids(&["reverse", "entry"]))
        .await?;
    let e = Endpoint::bind(
        k.service::<EntryService>("s").unwrap(),
        local,
        peer,
        &["act"],
    )?;
    let req = json!({"protocolVersion":"0.1","revision":1,"scopeId":"s","source":"caller","kind":"request",
        "requestId":"sdk-1","key":"entry","version":"1.0","method":"act","payload":null});
    let reply = e.receive(&serde_json::to_vec(&req)?).await?;
    assert!(matches!(reply.body,Body::Response(Outcome::Ok{payload,..}) if payload=="ok"));
    Ok(())
}
