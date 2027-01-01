//! Borrow the real call for direct dispatch. Owner requests get an identity
//! snapshot, with waits still performed on the kernel's cancellable clock.
use plugin_abi::{
    InstanceId,
    view::{CallInfo, Options, Tags},
};
use plugin_sdk::{Call, Ctx};
use std::{sync::Arc, time::Instant};

pub(crate) fn identity(c: &kernel::Context) -> InstanceId {
    let (scope, token) = c.identity_parts();
    InstanceId {
        owner: c.component(),
        revision: c.activation_revision(),
        scope,
        token,
    }
}
pub(super) fn info(ctx: &Ctx<'_, Call>) -> CallInfo {
    CallInfo {
        instance: identity(ctx.plugin_instance()),
        caller: ctx.caller().map(identity),
        request_id: ctx.request_id().map(str::to_owned),
        revision: ctx.revision(),
        replica: ctx.replica(),
        deadline: ctx.deadline(),
        tags: ctx.call_attachment::<Arc<Tags>>().cloned(),
        issuer: None,
        principal: ctx.principal().map(super::routing::identity),
        binding: ctx.binding().map(super::routing::binding),
    }
}
// Keep only the final view across a nested call, not a copy for each option.
pub(super) fn derive<'c>(
    ctx: &Ctx<'c, Call>,
    options: Options,
    issuer: Option<&super::routing::Issuer>,
) -> super::Result<Option<Ctx<'c, Call>>> {
    let mut view = options
        .principal
        .map(|identity| {
            issuer
                .ok_or("unapproved principal issuer")?
                .issue(ctx, Arc::unwrap_or_clone(identity))
        })
        .transpose()?;
    if let Some(at) = options.deadline {
        view = Some(view.as_ref().unwrap_or(ctx).with_deadline(at));
    }
    if let Some(bytes) = options.bytes {
        view = Some(view.as_ref().unwrap_or(ctx).with_payload_floor(bytes));
    }
    if let Some(tags) = options.tags {
        view = Some(view.as_ref().unwrap_or(ctx).with_call_attachment(tags));
    }
    Ok(view)
}

pub(super) fn wait(
    ctx: &Ctx<'_, Call>,
    until: Instant,
    deadline: Option<Instant>,
) -> impl Future<Output = plugin_abi::StartResult> {
    use futures_util::TryFutureExt;
    Ctx::wait_until(ctx, until, deadline).map_err(|e| e.to_string())
}

#[test]
fn image_options_keep_the_exact_parent_or_child_instant_even_after_expiry() {
    use kernel::{CallOptions, KernelBuilder, Manifest, Service, ServiceId};
    use std::time::Duration;

    struct Port;
    impl Service for Port {
        const ID: ServiceId = ServiceId {
            name: "test.due",
            major: 1,
        };
        type Api = ();
    }
    let mut builder = KernelBuilder::new();
    builder
        .register(Manifest::new("test").provides::<Port>(0), |ctx| {
            ctx.publish::<Port>(Box::new(()))
        })
        .unwrap();
    let k = builder.build();
    k.commit(k.prepare("app", &["test"]).unwrap()).unwrap();
    let handle = k.service::<Port>("app").unwrap();
    let now = Instant::now();
    let parent = now + Duration::from_secs(60);
    handle
        .call_with(CallOptions::default().with_deadline(parent), |_, raw| {
            let ctx = Ctx::from_invocation(raw);
            for at in [
                now,
                parent - Duration::from_secs(1),
                parent,
                parent + Duration::from_secs(1),
            ] {
                let options = Options {
                    deadline: Some(at),
                    bytes: Some(3),
                    ..Options::default()
                };
                let child = derive(&ctx, options, None).unwrap().unwrap();
                assert_eq!(child.deadline(), Some(at.min(parent)));
                assert_eq!(child.cancelled(), at == now);
            }
            assert_eq!(ctx.deadline(), Some(parent));
        })
        .unwrap();
}
