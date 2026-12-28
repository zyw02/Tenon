use plugin_sdk::prelude::*;
mod api;
#[allow(dead_code)]
mod journal;
use api::*;
use plugin_sdk::affinity::BindingState;
use std::{path::PathBuf, time::Duration};

struct ControllerPlugin(Option<PathBuf>);

// Deliberately decide inside the dynamic plugin, before converting its
// own result back to the ordinary business contract.
fn observed(error: plugin_sdk::routing::Failure) -> Result<Reply> {
    use plugin_sdk::{
        affinity::AffinityError,
        routing::{FailureKind, RouteError},
    };
    let code = match error.kind {
        FailureKind::Route(RouteError::Unavailable) => "route-unavailable",
        FailureKind::Route(RouteError::Draining) => "draining",
        FailureKind::Affinity(AffinityError::Denied) => "denied",
        FailureKind::Affinity(AffinityError::Stale) => "stale",
        FailureKind::Affinity(AffinityError::Unsupported) => "unsupported",
        FailureKind::Affinity(AffinityError::InTransition) => "in-transition",
        FailureKind::Affinity(AffinityError::Retired) => "retired",
        FailureKind::Affinity(AffinityError::Closed) => "closed",
        FailureKind::Affinity(AffinityError::Unavailable) => "directory-unavailable",
        FailureKind::DeadlineExceeded => "deadline",
        FailureKind::OutcomeUnknown => "unknown",
        _ => return Err(format!("unclassified fixture result {error:?}")),
    };
    Ok(Reply::Failure(code.to_owned(), error.message))
}

async fn probe(ctx: &Ctx<'_, Call>, pool: &'static str, key: &str, probe: Probe) -> Result<Reply> {
    use std::time::Duration;
    let affinity = ctx.affinity::<DocumentService>(pool, key)?;
    let failure = match probe {
        Probe::Claim(id) => affinity.bind_if_absent(&id).classified().await.err(),
        Probe::Lookup => affinity.lookup().classified().await.err(),
        Probe::Prepare(b) => affinity.prepare_handoff(&b).classified().await.err(),
        Probe::Commit(b, id) => affinity.commit_handoff(&b, &id).classified().await.err(),
        Probe::Direct(id) => ctx
            .at::<DocumentService>(pool, &id)?
            .edit(false)
            .classified()
            .await
            .err(),
        Probe::Replay(binding) => affinity
            .bound(&binding)?
            .edit(false)
            .classified()
            .await
            .err(),
        Probe::Deadline(id) => ctx
            .with_timeout(Duration::ZERO)
            .at::<DocumentService>(pool, &id)?
            .edits()
            .classified()
            .await
            .err(),
        Probe::Watch(view) => ctx
            .with_timeout(Duration::from_millis(40))
            .watch_instances(pool, view)
            .classified()
            .await
            .err(),
    };
    observed(failure.ok_or("probe unexpectedly succeeded")?)
}

impl Controller for ControllerPlugin {
    async fn dispatch(&self, ctx: &Ctx<'_, Call>, key: String, op: Op) -> Result<Reply> {
        let pool = match ctx.principal().map(|p| p.isolation.as_str()) {
            Some("tenant-b") => "other-agents",
            Some("tenant") | None => "agents",
            _ => return Err("unknown isolation".into()),
        };
        let reply = match op {
            Op::Mimic => return Err("remote execution outcome unknown".into()),
            Op::Probe(p) => return probe(ctx, pool, &key, p).await,
            Op::View => Reply::View(ctx.instances(pool).await?),
            Op::UndeclaredPool => Reply::View(ctx.instances("undeclared").await?),
            Op::Forge => {
                let _ = ctx.with_principal(plugin_sdk::affinity::Principal {
                    issuer: "fixture".into(),
                    isolation: "tenant".into(),
                    subject: "forged".into(),
                    expires_at: u64::MAX,
                })?;
                return Err("unauthorized principal accepted".into());
            }
            Op::Scope => {
                for reserved in [
                    "fixture.document",
                    "fixture.document#agents",
                    "ctx.node-source",
                    "ctx.binding-store",
                    "ctx.binding-handoff",
                    "ctx.binding-recovery",
                ] {
                    if ctx.get(reserved)?.is_some() {
                        return Err("routed or infrastructure dependency leaked".into());
                    }
                }
                Reply::Visible(plugin_sdk::discovery::keys(ctx)?)
            }
            Op::Watch(previous) => Reply::View(ctx.watch_instances(pool, previous).await?),
            Op::State => Reply::State(ctx.affinity::<DocumentService>(pool, &key)?.state().await?),
            Op::Prepare(b) => {
                let route = ctx.affinity::<DocumentService>(pool, &key)?;
                match route.prepare_handoff(&b).classified().await {
                    Ok(()) => Reply::Prepared,
                    Err(e) => return observed(e),
                }
            }
            Op::TimedPrepare(b, ms) => {
                let short = ctx.with_timeout(Duration::from_millis(ms));
                let route = short.affinity::<DocumentService>(pool, &key)?;
                match route.prepare_handoff(&b).classified().await {
                    Ok(()) => Reply::Prepared,
                    Err(e) => return observed(e),
                }
            }
            Op::Checkpoint(b) => {
                let route = ctx.affinity::<DocumentService>(pool, &key)?;
                if route.state().await? != BindingState::Ready(b.clone()) {
                    return Err("old owner has not quiesced".into());
                }
                Reply::Count(journal::checkpoint(
                    self.0.as_deref().ok_or("no application journal")?,
                    &b,
                    &ctx.principal().ok_or("no identity")?.subject,
                    true,
                )?)
            }
            Op::Commit(b, id) => {
                let route = ctx.affinity::<DocumentService>(pool, &key)?;
                let principal = ctx.principal().ok_or("no identity")?;
                if b.key.isolation != principal.isolation || key != b.key.key {
                    return Err("unrelated handoff".into());
                }
                if let Some(root) = &self.0 {
                    journal::checkpoint(root, &b, &principal.subject, false)?;
                }
                match route.commit_handoff(&b, &id).classified().await {
                    Ok(b) => Reply::Binding(b),
                    Err(e) => return observed(e),
                }
            }
            Op::RecoveryCheckpoint(b, targets) => {
                let route = ctx.affinity::<DocumentService>(pool, &key)?;
                let principal = ctx.principal().ok_or("no identity")?;
                if b.key.isolation != principal.isolation || key != b.key.key {
                    return Err("unrelated recovery checkpoint".into());
                }
                if !matches!(
                    route.state().await?,
                    BindingState::Active(current) | BindingState::Draining(current) if current == b
                ) {
                    return Err("expected the original recovery binding".into());
                }
                let root = self.0.as_deref().ok_or("no application journal")?;
                Reply::Evidence(journal::checkpoint_recovery(
                    root,
                    &b,
                    &principal.subject,
                    targets.into_iter().collect(),
                )?)
            }
            Op::Recover(b, id, evidence) => {
                let route = ctx.affinity::<DocumentService>(pool, &key)?;
                match route.recover(&b, &id, &evidence).classified().await {
                    Ok(b) => Reply::Binding(b),
                    Err(e) => return observed(e),
                }
            }
            Op::Delayed(b) => {
                // Simulate an external side effect from a previous generation.
                let principal = ctx.principal().ok_or("no identity")?;
                if b.key.isolation != principal.isolation || key != b.key.key {
                    return Err("unrelated delayed write".into());
                }
                let route = ctx.affinity::<DocumentService>(pool, &key)?;
                match route.state().await? {
                    BindingState::Ready(old) if old == b => (),
                    BindingState::Active(ref now)
                        if now.key == b.key && now.generation > b.generation =>
                    {
                        ()
                    }
                    _ => return Err("expected an earlier generation".into()),
                }
                match journal::edit(
                    self.0.as_deref().ok_or("no application journal")?,
                    &b,
                    "delayed",
                    &principal.subject,
                    false,
                ) {
                    Err(e) if e == "stale or missing document" => {
                        Reply::Failure("fenced".into(), e)
                    }
                    _ => return Err("expected rejection by application volume".into()),
                }
            }
            Op::CallFacts(id, ms) => {
                use plugin_sdk::routing::{ExecutionCertainty, TerminationReason};
                let short = ctx.with_timeout(Duration::from_millis(ms));
                let failure = short
                    .at::<DocumentService>(pool, &id)?
                    .edits()
                    .classified()
                    .await
                    .err()
                    .ok_or("call facts probe unexpectedly succeeded")?;
                Reply::CallFacts {
                    execution: match failure.execution() {
                        ExecutionCertainty::ConfirmedNotStarted => "not-started",
                        _ => "unknown",
                    }
                    .into(),
                    termination: match failure.termination() {
                        TerminationReason::DeadlineExceeded => "deadline",
                        TerminationReason::Rejected => "rejected",
                        _ => "unspecified",
                    }
                    .into(),
                }
            }
            Op::TimedEdit(ms) => {
                let short = ctx.with_timeout(Duration::from_millis(ms));
                let route = short.affinity::<DocumentService>(pool, &key)?;
                let binding = route.lookup().await?.ok_or("missing binding")?;
                match route.bound(&binding)?.edit(false).classified().await {
                    Ok((node, b, user)) => Reply::Edit(node, b, user),
                    Err(e) => return observed(e),
                }
            }
            Op::Lookup => Reply::Owner(
                ctx.affinity::<DocumentService>(pool, &key)?
                    .lookup()
                    .await?,
            ),
            Op::Edits(id) => Reply::Count(ctx.at::<DocumentService>(pool, &id)?.edits().await?),
            Op::Location(id) => {
                Reply::Location(ctx.at::<DocumentService>(pool, &id)?.location().await?)
            }
            Op::Direct(id) => {
                let (node, binding, subject) =
                    ctx.at::<DocumentService>(pool, &id)?.edit(false).await?;
                Reply::Edit(node, binding, subject)
            }
            Op::Claim(id) => Reply::Binding(
                ctx.affinity::<DocumentService>(pool, &key)?
                    .bind_if_absent(&id)
                    .await?,
            ),
            Op::Edit(create) => {
                let route = ctx.affinity::<DocumentService>(pool, &key)?;
                let binding = route.lookup().await?.ok_or("missing binding")?;
                let (node, binding, subject) = route.bound(&binding)?.edit(create).await?;
                Reply::Edit(node, binding, subject)
            }
            Op::Replay(binding) => {
                let (node, binding, subject) = ctx
                    .affinity::<DocumentService>(pool, &key)?
                    .bound(&binding)?
                    .edit(false)
                    .await?;
                Reply::Edit(node, binding, subject)
            }
            Op::Release(binding) => Reply::Released(
                ctx.affinity::<DocumentService>(pool, &key)?
                    .release(&binding)
                    .await?,
            ),
        };
        Ok(reply)
    }
}

#[plugin(
    name = "controller",
    provide(ControllerService),
    inject_named(DocumentService, "agents"),
    inject_named(DocumentService, "other-agents")
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let path = ctx.config_text();
    ctx.provide::<ControllerService>(ControllerPlugin((!path.is_empty()).then(|| path.into())))
}
