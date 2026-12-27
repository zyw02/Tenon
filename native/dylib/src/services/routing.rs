//! Resolve image operations through an explicitly approved typed route.
//! All membership and binding operations still execute through the kernel ctx.
use super::*;
use plugin_abi::routing::{Query, Selection};
use plugin_sdk::{
    affinity::{AffinityControlService, Binding, Principal},
    channel::LocalTarget,
    discovery::IncrementalServiceService as Incremental,
    routing::{DiscoveryService, InstanceId, RoutingExt},
};

pub(super) enum Request<'a> {
    Query(Query),
    Call(&'a str, Selection),
    Plain(&'a str),
}
type RouteInvoke = for<'a, 'c> fn(
    &'a Ctx<'c, Call>,
    &'static str,
    Request<'a>,
    Value,
) -> ServiceFuture<'a, Result<Value>>;

#[derive(Clone)]
pub(super) struct Routed {
    pub(super) shape: Shape,
    pub(super) pool: &'static str,
    slot: &'static str,
    declare: fn(Manifest, &'static str, bool) -> Manifest,
    present: fn(&Ctx<'_, Call>, &'static str) -> Result<bool>,
    call: RouteInvoke,
}
impl Routed {
    pub(super) fn new<S: LocalService>(pool: &'static str) -> Result<Self> {
        let shape = Shape {
            key: format!("{}#{pool}", S::ID.name),
            version: format!("{}.{}", S::ID.major, S::MINOR),
            methods: S::ARITIES.iter().map(|&(k, v)| (k.into(), v)).collect(),
            affinity: S::AFFINITY_METHODS.iter().map(|m| (*m).into()).collect(),
            signatures: S::SIGNATURES
                .iter()
                .map(|&(k, v)| (k.into(), v.into()))
                .collect(),
        };
        incremental::validate(&shape)?;
        Ok(Self::binding::<S>(
            pool,
            pool,
            shape,
            |ctx, pool, request, payload| Box::pin(invoke::<S>(ctx, pool, request, payload)),
        ))
    }

    pub(super) fn incremental(pool: &'static str, shape: Shape) -> Result<Self> {
        incremental::validate(&shape)?;
        if !matches!(shape.key.split_once('#'), Some((_, name)) if name == pool) {
            return Err("incremental route requires a qualified import".into());
        }
        let slot = incremental::intern(&[&shape.key], super::Resolution::Register)?[0];
        Ok(Self::binding::<Incremental>(
            pool,
            slot,
            shape,
            |ctx, slot, request, payload| Box::pin(invoke_incremental(ctx, slot, request, payload)),
        ))
    }

    fn binding<S: plugin_sdk::Contract>(
        pool: &'static str,
        slot: &'static str,
        shape: Shape,
        call: RouteInvoke,
    ) -> Self {
        Self {
            shape,
            pool,
            slot,
            declare: |manifest, pool, required| {
                if required {
                    manifest.inject_named::<S>(pool, S::MINOR)
                } else {
                    manifest.uses_optional_named::<S>(pool, S::MINOR)
                }
            },
            present: |ctx, pool| Ok(ctx.get_named::<S>(pool)?.is_some()),
            call,
        }
    }

    pub(super) fn declare(
        &self,
        manifest: Manifest,
        required: bool,
        with_controls: bool,
    ) -> Manifest {
        let manifest = (self.declare)(manifest, self.slot, required);
        if with_controls {
            manifest
                .uses_optional_named::<DiscoveryService>(self.slot, 0)
                .uses_optional_named::<AffinityControlService>(self.slot, 0)
        } else {
            manifest
        }
    }

    pub(super) fn present(&self, ctx: &Ctx<'_, Call>) -> Result<bool> {
        (self.present)(ctx, self.slot)
    }

    pub(super) async fn invoke(
        &self,
        ctx: &Ctx<'_, Call>,
        op: Request<'_>,
        payload: Value,
    ) -> Result<Value> {
        (self.call)(ctx, self.slot, op, payload).await
    }
}

async fn invoke<S: LocalService>(
    ctx: &Ctx<'_, Call>,
    pool: &'static str,
    op: Request<'_>,
    payload: Value,
) -> Result<Value> {
    Ok(match op {
        Request::Plain(method) => {
            S::call_selected(ctx, LocalTarget::Named(pool), method, payload).await?
        }
        Request::Call(method, Selection::At(instance)) => {
            let id = InstanceId::from_host(instance.as_str().into());
            S::call_selected(ctx, LocalTarget::At(pool, &id), method, payload).await?
        }
        Request::Call(method, Selection::Bound(value)) => {
            S::call_selected(
                ctx,
                LocalTarget::Bound(pool, &requested_binding(value)),
                method,
                payload,
            )
            .await?
        }
        Request::Query(query) => control::<S>(ctx, pool, query, payload).await?,
    })
}

fn requested_binding(binding: Arc<plugin_abi::routing::affinity::Binding>) -> Binding {
    let binding = Arc::unwrap_or_clone(binding);
    Binding {
        key: plugin_sdk::affinity::BindingKey {
            isolation: binding.key.isolation,
            key: binding.key.key,
            service: binding.key.service,
            target: binding.key.target,
        },
        instance: InstanceId::from_host(binding.instance.as_str().into()),
        generation: binding.generation,
    }
}

async fn invoke_incremental(
    ctx: &Ctx<'_, Call>,
    slot: &'static str,
    op: Request<'_>,
    payload: Value,
) -> Result<Value> {
    let (method, client) = match op {
        Request::Plain(_) => {
            return Err("routed service requires an explicit instance or binding".into());
        }
        Request::Call(method, Selection::At(id)) => {
            let id = InstanceId::from_host(id.as_str().into());
            (method, ctx.at::<Incremental>(slot, &id)?)
        }
        Request::Call(method, Selection::Bound(value)) => (
            method,
            plugin_sdk::affinity::bound_client::<Incremental>(
                ctx,
                slot,
                &requested_binding(value),
            )?,
        ),
        Request::Query(query) => return control::<Incremental>(ctx, slot, query, payload).await,
    };
    client.routed_request(method.to_owned(), payload).await
}

async fn control<S: plugin_sdk::Contract>(
    ctx: &Ctx<'_, Call>,
    pool: &'static str,
    query: Query,
    payload: Value,
) -> Result<Value> {
    Ok(match query {
        Query::Instances => serde_json::to_value(ctx.instances(pool).await?)?,
        Query::Watch => serde_json::to_value(
            ctx.watch_instances(pool, serde_json::from_value(payload)?)
                .await?,
        )?,
        Query::Lookup => {
            let key: String = serde_json::from_value(payload)?;
            serde_json::to_value(ctx.affinity::<S>(pool, &key)?.lookup().await?)?
        }
        Query::State => {
            let key: String = serde_json::from_value(payload)?;
            serde_json::to_value(ctx.affinity::<S>(pool, &key)?.state().await?)?
        }
        Query::PrepareHandoff => {
            let binding: Binding = serde_json::from_value(payload)?;
            ctx.affinity::<S>(pool, &binding.key.key)?
                .prepare_handoff(&binding)
                .await?;
            Value::Null
        }
        Query::CommitHandoff => {
            let (binding, instance): (Binding, InstanceId) = serde_json::from_value(payload)?;
            serde_json::to_value(
                ctx.affinity::<S>(pool, &binding.key.key)?
                    .commit_handoff(&binding, &instance)
                    .await?,
            )?
        }
        Query::Recover => {
            let (expected, destination, evidence): (Binding, InstanceId, String) =
                serde_json::from_value(payload)?;
            serde_json::to_value(
                ctx.affinity::<S>(pool, &expected.key.key)?
                    .recover(&expected, &destination, &evidence)
                    .await?,
            )?
        }
        Query::Claim => {
            let (key, candidate): (String, InstanceId) = serde_json::from_value(payload)?;
            serde_json::to_value(
                ctx.affinity::<S>(pool, &key)?
                    .bind_if_absent(&candidate)
                    .await?,
            )?
        }
        Query::Release => {
            let binding: Binding = serde_json::from_value(payload)?;
            serde_json::to_value(
                ctx.affinity::<S>(pool, &binding.key.key)?
                    .release(&binding)
                    .await?,
            )?
        }
    })
}

pub(crate) fn identity(p: &Principal) -> plugin_abi::routing::affinity::Principal {
    plugin_abi::routing::affinity::Principal {
        issuer: p.issuer.clone(),
        subject: p.subject.clone(),
        isolation: p.isolation.clone(),
        expires_at: p.expires_at,
    }
}
pub(crate) fn binding(b: &Binding) -> plugin_abi::routing::affinity::Binding {
    use plugin_abi::routing::{
        InstanceId,
        affinity::{Binding, BindingKey},
    };
    Binding {
        key: BindingKey {
            isolation: b.key.isolation.clone(),
            key: b.key.key.clone(),
            service: b.key.service.clone(),
            target: b.key.target.clone(),
        },
        instance: InstanceId::from_host(b.instance.as_str().into()),
        generation: b.generation,
    }
}

type Grant = host::InvocationGrant<Principal>;
pub(super) struct Issuer {
    pub(super) name: String,
    grant: Box<dyn Fn() -> Result<Grant> + Send + Sync>,
}

impl super::Plugin {
    /// Only the host can supply a grant for an approved service activation.
    /// Never accept an issuer designation from the image descriptor itself.
    pub fn allow_principal_issuer(
        mut self,
        name: &str,
        grant: impl Fn() -> Result<Grant> + Send + Sync + 'static,
    ) -> Result<Self> {
        if self.issuer.is_some()
            || name.trim().is_empty()
            || name.len() > 128
            || name.chars().any(char::is_control)
        {
            return Err("invalid principal issuer".into());
        }
        self.issuer = Some(Arc::new(Issuer {
            name: name.into(),
            grant: Box::new(grant),
        }));
        Ok(self)
    }
}

impl Issuer {
    pub(super) fn issue<'a>(
        &self,
        ctx: &Ctx<'a, Call>,
        value: plugin_abi::routing::affinity::Principal,
    ) -> Result<Ctx<'a, Call>> {
        if value.issuer != self.name || ctx.principal().is_some() {
            return Err(plugin_sdk::affinity::AffinityError::Denied.into());
        }
        let grant = (self.grant)()?;
        ctx.with_principal(
            &grant,
            Principal {
                issuer: value.issuer,
                subject: value.subject,
                isolation: value.isolation,
                expires_at: value.expires_at,
            },
        )
    }
}
