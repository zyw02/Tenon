//! Authentication policy for the isolated test network. These are test
//! credentials. The runtime never interprets subjects or tenant names.
use plugin_sdk::{affinity::Principal, prelude::*};
use std::time::{SystemTime, UNIX_EPOCH};
#[allow(dead_code)]
mod api;
use api::*;

#[service(key = "fixture.ingress", accessor = "ingress", version = "1.0", wire)]
trait Ingress {
    async fn submit(
        &self,
        ctx: &Ctx<'_, Call>,
        credential: String,
        key: String,
        op: Op,
    ) -> Result<Reply>;
}

struct Entry;
impl Ingress for Entry {
    async fn submit(
        &self,
        ctx: &Ctx<'_, Call>,
        credential: String,
        key: String,
        op: Op,
    ) -> Result<Reply> {
        let (subject, isolation) = match credential.as_str() {
            "red-one" => ("author", "tenant"),
            "red-two" => ("reviewer", "tenant"),
            "blue-one" => ("other-editor", "tenant-b"),
            "bad-issuer" | "expired" => ("author", "tenant"),
            _ => return Err("invalid fixture credential".into()),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let principal = Principal {
            issuer: if credential == "bad-issuer" {
                "untrusted"
            } else {
                "fixture"
            }
            .into(),
            subject: subject.into(),
            isolation: isolation.into(),
            expires_at: if credential == "expired" {
                now
            } else {
                now + 60
            },
        };
        let authenticated = ctx.with_principal(principal.clone())?;
        if authenticated.principal() != Some(&principal)
            || authenticated.with_principal(principal).is_ok()
            || ctx.principal().is_some()
        {
            return Err("identity leaked between request views".into());
        }
        let controller = authenticated
            .get(ControllerService)?
            .ok_or("missing controller")?;
        if matches!(op, Op::Mimic) {
            let error = controller.dispatch(key, op).classified().await.unwrap_err();
            if error.kind != plugin_sdk::routing::FailureKind::Other {
                return Err("business message acquired an infrastructure classification".into());
            }
            return Ok(Reply::Failure("other".into(), error.message));
        }
        controller.dispatch(key, op).await
    }
}

#[plugin(name = "ingress", provide(IngressService), inject(ControllerService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<IngressService>(Entry)
}
