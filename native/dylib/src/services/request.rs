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
        view = Some(
            view.as_ref()
                .unwrap_or(ctx)
                .with_timeout(at.saturating_duration_since(Instant::now())),
        );
    }
    if let Some(bytes) = options.bytes {
        view = Some(view.as_ref().unwrap_or(ctx).with_payload_floor(bytes));
    }
    if let Some(tags) = options.tags {
        view = Some(view.as_ref().unwrap_or(ctx).with_call_attachment(tags));
    }
    Ok(view)
}

pub(super) async fn wait(
    ctx: &Ctx<'_, Call>,
    until: Instant,
    deadline: Option<Instant>,
) -> plugin_abi::StartResult {
    let limited = deadline.map(|d| ctx.with_timeout(d.saturating_duration_since(Instant::now())));
    wait_on(limited.as_ref().unwrap_or(ctx), until).await
}

pub(super) async fn wait_on(ctx: &Ctx<'_, Call>, until: Instant) -> plugin_abi::StartResult {
    ctx.timeout(until.saturating_duration_since(Instant::now()))
        .await
        .map_err(|e| e.to_string())
}
