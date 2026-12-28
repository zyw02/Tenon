//! A host may give one authenticated requester access to dedicated outgoing
//! session peers. The caller selects a local plan and an approved deployment.
use super::*;
use crate::{assembly::Core, channel::Wire, product::Carrier};
use plugin_sdk::{Call, Ctx, Manifest, Setup, host, service};
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    sync::{OnceLock, Weak},
};
use tokio::sync::Mutex as AsyncMutex;

pub(crate) const KEY: &str = "bridge.sessions";

#[service(key = "bridge.sessions", version = "1.0", wire)]
pub trait Sessions {
    async fn open(&self, ctx: &Ctx<'_, Call>, plan: String) -> Result<SessionHandle>;
    /// Whether the approved deployment is already active on the target.
    async fn run(&self, ctx: &Ctx<'_, Call>, session: SessionHandle, alias: String)
    -> Result<bool>;
    async fn close(&self, ctx: &Ctx<'_, Call>, session: SessionHandle) -> Result<()>;
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionHandle {
    pub plan: String,
    pub epoch: u64,
}

/// Product-side policy. Each alias carries the exact JSON the host approved.
#[derive(Clone, Debug)]
pub struct SessionPlan {
    pub peer: String,
    pub deployments: BTreeMap<String, Value>,
}

pub(crate) struct DeferredDial {
    pub(crate) carrier: Carrier,
    pub(crate) addr: String,
    pub(crate) server: String,
    pub(crate) tls: Tls,
}

impl DeferredDial {
    async fn connect(&self, node: &Node, peer: &str) -> Result<Connection> {
        match self.carrier {
            Carrier::Tls => {
                node.connect_tls(peer, &self.addr, &self.server, &self.tls)
                    .await
            }
            #[cfg(feature = "websocket")]
            Carrier::Wss => {
                node.connect_wss(peer, &self.addr, &self.server, &self.tls)
                    .await
            }
        }
    }
}

tokio::task_local! {
    static CALLER: Weak<Wire>;
}

pub(crate) async fn with_caller<T>(
    session_request: bool,
    wire: &Arc<Wire>,
    operation: impl Future<Output = T>,
) -> T {
    if session_request {
        CALLER.scope(Arc::downgrade(wire), operation).await
    } else {
        operation.await
    }
}

struct Slot {
    plan: SessionPlan,
    dial: OnceLock<DeferredDial>,
    active: AsyncMutex<Option<Arc<Lease>>>,
}

struct Lease {
    handle: SessionHandle,
    owner: Weak<Wire>,
    provider: Arc<CancellationToken>,
    close: CancellationToken,
    retired: CancellationToken,
    failure: Mutex<Option<String>>,
}

impl Lease {
    fn owns(&self, wire: &Arc<Wire>, provider: &Arc<CancellationToken>) -> bool {
        std::ptr::eq(self.owner.as_ptr(), wire.as_ref()) && Arc::ptr_eq(&self.provider, provider)
    }

    async fn wait(&self) -> Result<()> {
        self.retired.cancelled().await;
        if let Some(error) = lock(&self.failure).as_ref() {
            return Err(error.clone().into());
        }
        Ok(())
    }
}

pub(crate) struct Grant {
    requester: String,
    name: Id,
    node: OnceLock<Weak<Core>>,
    slots: BTreeMap<String, Slot>,
    stop: CancellationToken,
}

impl Grant {
    pub(crate) fn register(
        kernel: &mut host::KernelBuilder,
        requester: &str,
        component: Id,
        name: Id,
        plans: BTreeMap<String, SessionPlan>,
    ) -> Result<Arc<Self>> {
        if !valid(requester) || !valid(name) || plans.is_empty() {
            return Err("invalid session grant".into());
        }
        let mut peers = BTreeSet::new();
        for (name, plan) in &plans {
            if !valid(name)
                || !valid(&plan.peer)
                || plan.peer == requester
                || !peers.insert(&plan.peer)
                || plan.deployments.keys().any(|alias| !valid(alias))
            {
                return Err("invalid or repeated session plan".into());
            }
        }
        let grant = Arc::new(Self {
            requester: requester.into(),
            name,
            node: OnceLock::new(),
            slots: plans
                .into_iter()
                .map(|(alias, plan)| {
                    (
                        alias,
                        Slot {
                            plan,
                            dial: OnceLock::new(),
                            active: AsyncMutex::new(None),
                        },
                    )
                })
                .collect(),
            stop: CancellationToken::new(),
        });
        let provider = grant.clone();
        host::register(
            kernel,
            Manifest::new(component).provide_named::<SessionsService>(name, 0),
            move |ctx| Endpoint::provide(ctx, provider.clone()),
        )?;
        Ok(grant)
    }

    pub(crate) fn peers(&self) -> impl Iterator<Item = &str> {
        self.slots.values().map(|slot| slot.plan.peer.as_str())
    }

    pub(crate) fn prepare(&self, peer: &str, dial: DeferredDial) -> Result<()> {
        self.slots
            .values()
            .find(|slot| slot.plan.peer == peer)
            .ok_or("unknown approved session peer")?
            .dial
            .set(dial)
            .map_err(|_| "duplicate session connector".into())
    }

    pub(crate) fn export(&self, peer: &mut Peer) -> Result<()> {
        peer.export_methods::<SessionsService>(Some(self.name), SessionsService::METHODS)?;
        Ok(())
    }

    pub(crate) fn bind_node(&self, node: &Node) -> Result<()> {
        self.node
            .set(Arc::downgrade(&node.0))
            .map_err(|_| "session host already bound".into())
    }

    pub(crate) fn stop(&self) {
        self.stop.cancel();
    }

    pub(crate) async fn close(&self) -> Result<()> {
        self.stop();
        self.join(None).await
    }

    async fn join(&self, provider: Option<&Arc<CancellationToken>>) -> Result<()> {
        let mut error = None;
        for slot in self.slots.values() {
            if let Some(lease) = slot.active.lock().await.clone()
                && provider.is_none_or(|owner| Arc::ptr_eq(owner, &lease.provider))
                && let Err(failure) = lease.wait().await
            {
                error.get_or_insert(failure);
            }
        }
        error.map_or(Ok(()), Err)
    }
}

struct Endpoint {
    grant: Arc<Grant>,
    provider: Arc<CancellationToken>,
}

impl Endpoint {
    fn provide(ctx: &mut Ctx<'_, Setup>, grant: Arc<Grant>) -> Result<()> {
        let provider = Arc::new(grant.stop.child_token());
        let cleanup = provider.clone();
        let owner = grant.clone();
        ctx.defer_async(move |_| {
            Box::pin(async move {
                cleanup.cancel();
                owner.join(Some(&cleanup)).await
            })
        });
        ctx.provide_named::<SessionsService>(grant.name, Self { grant, provider })
    }

    fn caller(&self) -> Result<(Node, Arc<Wire>)> {
        let node = self
            .grant
            .node
            .get()
            .and_then(Weak::upgrade)
            .map(Node)
            .ok_or("session host is unavailable")?;
        let wire = CALLER
            .try_with(Weak::upgrade)
            .ok()
            .flatten()
            .ok_or("session requires an explicitly authorized wire caller")?;
        let status = node.status(&self.grant.requester)?;
        if self.provider.is_cancelled()
            || wire.local.id != node.id()
            || wire.peer.id != self.grant.requester
            || !status.connected
            || status.epoch != wire.local.epoch
            || wire.stop.is_cancelled()
            || wire.finish.is_cancelled()
        {
            return Err("session caller was not authorized or has retired".into());
        }
        Ok((node, wire))
    }

    fn slot(&self, plan: &str) -> Result<&Slot> {
        self.grant
            .slots
            .get(plan)
            .ok_or_else(|| "unapproved session plan".into())
    }

    fn lease(
        &self,
        active: &Option<Arc<Lease>>,
        session: &SessionHandle,
        owner: &Arc<Wire>,
    ) -> Result<Arc<Lease>> {
        active
            .as_ref()
            .filter(|lease| lease.handle == *session && lease.owns(owner, &self.provider))
            .cloned()
            .ok_or_else(|| "unknown or retired session handle".into())
    }
}

impl Sessions for Endpoint {
    async fn open(&self, ctx: &Ctx<'_, Call>, plan: String) -> Result<SessionHandle> {
        let (node, owner) = self.caller()?;
        let slot = self.slot(&plan)?;
        let mut active = slot.active.lock().await;
        if let Some(previous) = active.as_ref() {
            if previous.owns(&owner, &self.provider)
                && !previous.close.is_cancelled()
                && node
                    .status(&slot.plan.peer)
                    .is_ok_and(|s| s.connected && s.epoch == previous.handle.epoch)
            {
                return Ok(previous.handle.clone());
            }
            previous.wait().await?;
        }
        if ctx.cancelled()
            || self.provider.is_cancelled()
            || owner.stop.is_cancelled()
            || owner.finish.is_cancelled()
        {
            return Err("session request was withdrawn".into());
        }
        if !node.remote_target(&slot.plan.peer)?.is_empty() {
            return Err("session target already has a remote selection".into());
        }
        let dial = slot.dial.get().ok_or("session target is not configured")?;
        let connection = tokio::select! { biased;
            _ = self.provider.cancelled() => return Err("session provider was withdrawn".into()),
            _ = owner.stop.cancelled() => return Err("session caller was withdrawn".into()),
            _ = owner.finish.cancelled() => return Err("session caller is closing".into()),
            outcome = dial.connect(&node, &slot.plan.peer) => outcome?,
        };
        let handle = SessionHandle {
            plan,
            epoch: connection.epoch(),
        };
        let lease = Arc::new(Lease {
            handle: handle.clone(),
            owner: Arc::downgrade(&owner),
            provider: self.provider.clone(),
            close: CancellationToken::new(),
            retired: CancellationToken::new(),
            failure: Mutex::new(None),
        });
        // A connection owns its transport even while its initial catalog is
        // pending. Install its cleanup before allowing a caller to run rows.
        let close = connection.finish.clone();
        let ready_result = tokio::select! { biased;
            _ = self.provider.cancelled() => Err("session provider was withdrawn".into()),
            _ = owner.stop.cancelled() => Err("session caller was withdrawn".into()),
            _ = owner.finish.cancelled() => Err("session caller is closing".into()),
            r = connection.ready() => r.map(|_| ()),
        };
        if ready_result.is_err() || ctx.cancelled() {
            close.cancel();
        }
        *active = Some(lease.clone());
        tokio::spawn(maintain(
            node,
            slot.plan.peer.clone(),
            owner,
            connection,
            lease.clone(),
        ));
        ready_result?;
        if ctx.cancelled() {
            lease.close.cancel();
            return Err("session request was cancelled".into());
        }
        Ok(handle)
    }

    async fn run(
        &self,
        ctx: &Ctx<'_, Call>,
        session: SessionHandle,
        alias: String,
    ) -> Result<bool> {
        let (node, owner) = self.caller()?;
        let slot = self.slot(&session.plan)?;
        let active = slot.active.lock().await;
        let lease = self.lease(&active, &session, &owner)?;
        let config = slot
            .plan
            .deployments
            .get(&alias)
            .ok_or("unapproved deployment alias")?;
        if lease.close.is_cancelled()
            || lease.retired.is_cancelled()
            || owner.finish.is_cancelled()
            || owner.stop.is_cancelled()
            || self.provider.is_cancelled()
            || ctx.cancelled()
        {
            return Err("session is closing".into());
        }
        let outcome = node
            .deploy_at(&slot.plan.peer, &alias, config.clone(), Some(session.epoch))
            .await?;
        if outcome.rejected {
            return Err("target rejected authorized deployment".into());
        }
        Ok(!outcome.waiting.contains(&alias))
    }

    async fn close(&self, _: &Ctx<'_, Call>, session: SessionHandle) -> Result<()> {
        let (_, owner) = self.caller()?;
        let slot = self.slot(&session.plan)?;
        let lease = self.lease(&*slot.active.lock().await, &session, &owner)?;
        lease.close.cancel();
        lease.wait().await
    }
}

async fn maintain(
    node: Node,
    peer: String,
    owner: Arc<Wire>,
    connection: Connection,
    lease: Arc<Lease>,
) {
    let _notify = lease.retired.clone().drop_guard();
    let finish = connection.finish.clone();
    let wait = connection.wait();
    tokio::pin!(wait);
    let _transport = tokio::select! { biased;
        result = &mut wait => result,
        _ = lease.close.cancelled() => { finish.cancel(); wait.await }
        _ = lease.provider.cancelled() => { finish.cancel(); wait.await }
        _ = owner.finish.cancelled() => { finish.cancel(); wait.await }
        _ = owner.stop.cancelled() => { finish.cancel(); wait.await }
    };
    // A transport failure still allows a later open if retirement cleared
    // the old selection. A failed reset leaves the slot unavailable.
    if let Err(error) = node.clear_closed_target(&peer, lease.handle.epoch) {
        *lock(&lease.failure) = Some(error.to_string());
    }
}
