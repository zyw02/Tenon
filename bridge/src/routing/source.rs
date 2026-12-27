//! The discovery implementation is an ordinary local service. This module
//! only follows one explicitly selected binding and reconciles its output.
//! Credentials, pool grants and dialing policy stay outside the source.
use super::*;
use crate::Supervisor;
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

/// A source revision only has meaning within its issuing activation.
/// `applied` is the independent monotonic revision of this node's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceState {
    Waiting,
    Rejected,
    Applied {
        provider: Id,
        revision: u64,
        applied: u64,
    },
}

/// Dropping the subscription closes the admission gate synchronously.
/// Use `close` to also wait for the last observation and links to retire.
#[must_use = "retain the subscription while its membership is needed"]
pub struct Subscription {
    task: Supervisor,
    status: watch::Receiver<SourceState>,
}

impl Subscription {
    pub fn state(&self) -> SourceState {
        *self.status.borrow()
    }

    pub fn watch(&self) -> watch::Receiver<SourceState> {
        self.status.clone()
    }

    pub async fn close(self) -> Result<()> {
        self.task.close().await
    }
}

// A service handle retains neither the service nor its generation. Its
// continuous grant check includes replacement under the very same name.
pub(super) struct Binding {
    provider: Id,
    handle: host::ServiceHandle<NodeSourceService>,
    stop: CancellationToken,
}

impl Binding {
    pub(super) fn current(&self) -> bool {
        !self.stop.is_cancelled() && self.handle.is_current()
    }
}

impl Node {
    /// Follow a named local discovery plugin for a custom transport.
    /// The caller still authenticates each stream before attaching it.
    pub fn follow_members(
        &self,
        name: Id,
        providers: &[Id],
        approve: impl Fn(&NodeRecord) -> Result<Option<Member>> + Send + Sync + 'static,
    ) -> Result<Subscription> {
        Sink::Custom(self.clone()).follow(Some(name), providers, None, approve)
    }
}

#[cfg(feature = "tls")]
impl Network {
    /// Give the selected discovery plugin exclusive control of an empty
    /// membership table. `approve` maps each observation to local policy.
    /// Returning `None` omits the peer, including any previous grants.
    pub fn follow(
        self,
        name: Id,
        providers: &[Id],
        approve: impl Fn(&NodeRecord) -> Result<Option<Member>> + Send + Sync + 'static,
    ) -> Result<Subscription> {
        Sink::Tls(Box::new(self)).follow(Some(name), providers, None, approve)
    }

    /// Follow the unnamed local service of one explicitly selected root.
    /// All source checks and revocation semantics are shared with follow().
    /// For mutable local grants, supply a recheck period. Re-evaluation runs
    /// off the async executor on new views and while waiting for the source.
    /// Rechecks neither restart a pending call nor extend its deadline.
    pub fn follow_plugin(
        self,
        provider: Id,
        recheck: Option<Duration>,
        approve: impl Fn(&NodeRecord) -> Result<Option<Member>> + Send + Sync + 'static,
    ) -> Result<Subscription> {
        Sink::Tls(Box::new(self)).follow(None, &[provider], recheck, approve)
    }
}

type Approval = dyn Fn(&NodeRecord) -> Result<Option<Member>> + Send + Sync;

struct Policy {
    approve: Arc<Approval>,
    recheck: Option<Duration>,
    // A stuck credential mount must not queue another blocking job on
    // every subsequent source update or full re-list.
    worker: Arc<tokio::sync::Semaphore>,
}

struct Publication {
    members: Vec<Member>,
    applied: u64,
    checked: Instant,
}

impl Policy {
    async fn resolve(
        &self,
        view: &NodeSnapshot,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Result<Vec<Member>> {
        if self.recheck.is_none() {
            return Self::map(&view.nodes, &*self.approve);
        }
        let permit = self.worker.clone().try_acquire_owned()?;
        let approve = self.approve.clone();
        let rows = view.nodes.clone();
        let mut task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            Self::map(&rows, &*approve)
        });
        tokio::select! { biased;
            _ = stop.cancelled() => {}
            result = tokio::time::timeout_at(deadline, &mut task) => {
                if let Ok(result) = result {
                    return result?;
                }
            }
        }
        task.abort();
        Err("discovery approval stopped or timed out".into())
    }

    async fn reconcile(
        &self,
        sink: &mut Sink,
        binding: &Arc<Binding>,
        view: &NodeSnapshot,
        prior: &mut Option<Publication>,
        status: &watch::Sender<SourceState>,
        deadline: Instant,
    ) -> Result<()> {
        let members = self.resolve(view, deadline, &binding.stop).await?;
        // timeout_at polls a ready future first. Even a completion queued
        // concurrently with the timer must not renew an expired snapshot.
        if !binding.current() || Instant::now() >= deadline {
            return Err("source retired or expired during approval".into());
        }
        let applied = match prior {
            Some(last) if last.members == members => {
                last.checked = Instant::now();
                last.applied
            }
            _ => {
                let keep = self.recheck.map(|_| members.clone());
                let applied = sink.publish(members, Some(binding.clone())).await?;
                *prior = keep.map(|members| Publication {
                    members,
                    applied,
                    checked: Instant::now(),
                });
                applied
            }
        };
        if !binding.current() {
            return Err("source retired during publication".into());
        }
        let next = SourceState::Applied {
            provider: binding.provider,
            revision: view.revision,
            applied,
        };
        status.send_if_modified(|current| {
            let changed = *current != next;
            *current = next;
            changed
        });
        Ok(())
    }

    async fn refresh_after(&self, prior: Option<Instant>) {
        if let (Some(period), Some(checked)) = (self.recheck, prior) {
            tokio::time::sleep(period.saturating_sub(checked.elapsed())).await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    fn map(rows: &[NodeRecord], approve: &Approval) -> Result<Vec<Member>> {
        let mut members = Vec::new();
        for record in rows {
            let approved =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| approve(record)))
                    .map_err(|_| "discovery approval panicked")??;
            if let Some(mut member) = approved {
                if member.id != record.id || member.incarnation != record.incarnation {
                    return Err("discovery identity changed during approval".into());
                }
                member.draining |= record.draining;
                members.push(member);
            }
        }
        Ok(members)
    }
}

enum Sink {
    Custom(Node),
    #[cfg(feature = "tls")]
    Tls(Box<Network>),
}

impl Sink {
    fn node(&self) -> &Node {
        match self {
            Self::Custom(n) => n,
            #[cfg(feature = "tls")]
            Self::Tls(network) => &network.node,
        }
    }

    fn follow(
        mut self,
        name: Option<Id>,
        providers: &[Id],
        recheck: Option<Duration>,
        approve: impl Fn(&NodeRecord) -> Result<Option<Member>> + Send + Sync + 'static,
    ) -> Result<Subscription> {
        let registry = &self.node().0.members;
        let writer = registry
            .writers
            .clone()
            .try_write_owned()
            .map_err(|_| "membership already in use")?;
        if registry.capacity() == 0 || !registry.empty() {
            return Err("following a source requires an empty dynamic membership".into());
        }
        if name.is_some_and(|id| !valid(id))
            || providers.is_empty()
            || providers.iter().any(|id| !valid(id))
        {
            return Err("invalid discovery source selection".into());
        }
        if recheck.is_some_and(|period| period.is_zero()) {
            return Err("zero policy recheck period".into());
        }
        let policy = Policy {
            approve: Arc::new(approve),
            recheck,
            worker: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let providers = providers.iter().copied().collect();
        let (status, rx) = watch::channel(SourceState::Waiting);
        let task = Supervisor::start(move |stop| async move {
            let _writer = writer;
            let _cancel_on_exit = stop.clone().drop_guard();
            let result = self.drive(name, providers, &policy, &status, &stop).await;
            stop.cancel();
            let retired = self.clear().await;
            status.send_replace(if result.is_ok() && retired.is_ok() {
                SourceState::Waiting
            } else {
                SourceState::Rejected
            });
            #[cfg(feature = "tls")]
            if let Self::Tls(network) = self {
                network.close().await?;
            }
            result.and(retired)
        });
        Ok(Subscription { task, status: rx })
    }

    // Bind from the same committed registry used to authorize the provider.
    // No parent, remote-deployed component or implicit local substitute.
    fn bind(
        &self,
        name: Option<Id>,
        providers: &BTreeSet<Id>,
        stop: &CancellationToken,
    ) -> Result<Option<Arc<Binding>>> {
        let node = &self.node().0;
        let Some(view) = node.kernel.registry(&node.scope) else {
            return Ok(None);
        };
        let key = ServiceKey {
            service: NodeSourceService::ID,
            name,
        };
        let Some(record) = view
            .services
            .iter()
            .find(|s| s.binding.key() == key && s.available)
        else {
            return Ok(None);
        };
        let provider = record.origin.component();
        if record.origin.scope() != node.scope
            || node.peer_owned(provider)
            || !providers.contains(provider)
            || !view.components.iter().any(|c| {
                c.component == provider
                    && c.state == ComponentState::Active
                    && c.owner.is_none()
                    && c.activation_revision == record.origin.activation_revision()
            })
        {
            return Err(RouteError::Denied.into());
        }
        // Assembly can change between reading the registry and acquiring a
        // handle. A stale read retries against a fresh committed registry.
        let handle = match name {
            Some(name) => node
                .kernel
                .service_named_at::<NodeSourceService>(&view, name),
            None => node.kernel.service_at::<NodeSourceService>(&view),
        };
        Ok(handle.ok().flatten().map(|handle| {
            Arc::new(Binding {
                provider,
                handle,
                stop: stop.clone(),
            })
        }))
    }

    async fn publish(
        &mut self,
        members: Vec<Member>,
        binding: Option<Arc<Binding>>,
    ) -> Result<u64> {
        let revision = self.node().0.members.next_revision()?;
        match self {
            Self::Custom(node) => node.replace_members(revision, members, binding).await?,
            #[cfg(feature = "tls")]
            Self::Tls(network) => network.apply_from(revision, members, binding).await?,
        }
        Ok(revision)
    }

    async fn clear(&mut self) -> Result<()> {
        if !self.node().0.members.empty() {
            self.publish(vec![], None).await?;
        }
        Ok(())
    }

    fn validate_snapshot(
        &self,
        binding: &Binding,
        previous: Option<&NodeSnapshot>,
        relist: bool,
        view: &mut NodeSnapshot,
    ) -> Result<()> {
        let registry = &self.node().0.members;
        let after = previous.map_or(0, |last| last.revision);
        // A re-list can enumerate the same identities in a different order.
        let bounded = view.nodes.len() <= registry.capacity();
        if bounded {
            view.nodes.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        }
        // Only after an error may a full re-list confirm the very same
        // contents. A reused number with different nodes is never valid.
        if !rules::source_update(
            binding.current(),
            bounded,
            after,
            view.revision,
            relist && previous == Some(view),
        ) {
            return Err("invalid discovery snapshot".into());
        }
        let mut seen = BTreeSet::new();
        for record in &view.nodes {
            if !valid(&record.id)
                || record.id == self.node().id()
                || !valid(&record.incarnation)
                || record.address.as_deref().is_some_and(|a| !valid(a))
                || !seen.insert(&record.id)
            {
                return Err("invalid discovery record".into());
            }
        }
        Ok(())
    }

    async fn drive(
        &mut self,
        name: Option<Id>,
        providers: BTreeSet<Id>,
        policy: &Policy,
        status: &watch::Sender<SourceState>,
        stop: &CancellationToken,
    ) -> Result<()> {
        // Observe before lookup. A slow discovery call must never pin a
        // retiring plugin until the next inventory change.
        let mut changes = self.node().0.observe()?;
        while !stop.is_cancelled() {
            let binding = match self.bind(name, &providers, stop) {
                Ok(Some(bound)) => bound,
                missing => {
                    status.send_replace(if missing.is_err() {
                        SourceState::Rejected
                    } else {
                        SourceState::Waiting
                    });
                    tokio::select! {
                        _ = stop.cancelled() => return Ok(()),
                        r = changes.changed() => r?,
                    }
                    continue;
                }
            };
            let mut last = None;
            let mut relist = true;
            let mut published: Option<Publication> = None;
            while binding.current() {
                let after = if relist {
                    0
                } else {
                    last.as_ref().map_or(0, |v: &NodeSnapshot| v.revision)
                };
                let result = {
                    let client = NodeSourceService::bind(&binding.handle);
                    let deadline = Instant::now() + self.node().limits().timeout;
                    let call = tokio::time::timeout_at(deadline, client.next(after));
                    tokio::pin!(call);
                    loop {
                        let checked = published.as_ref().map(|p| p.checked);
                        tokio::select! {biased;
                            _ = stop.cancelled() => return Ok(()),
                            // Unrelated registry churn cannot starve the deadline.
                            r = &mut call => {
                                if Instant::now() >= deadline { break None; }
                                break r.ok().and_then(|v| v.ok());
                            }
                            _ = policy.refresh_after(checked) => {
                                let Some(view) = &last else { break None };
                                // Rechecking local grants shares the outstanding
                                // call's deadline, including a slow pin mount.
                                if policy.reconcile(self, &binding, view, &mut published, status, deadline).await.is_err() {
                                    break None;
                                }
                            }
                            r = changes.changed() => {
                                r?;
                                if !binding.current() { break None; }
                            }
                        }
                    }
                };
                if !binding.current() {
                    break;
                }
                let approval_timeout = self.node().limits().timeout;
                match result {
                    Some(Some(mut view)) => {
                        if self
                            .validate_snapshot(&binding, last.as_ref(), relist, &mut view)
                            .is_ok()
                            && policy
                                .reconcile(
                                    self,
                                    &binding,
                                    &view,
                                    &mut published,
                                    status,
                                    Instant::now() + approval_timeout,
                                )
                                .await
                                .is_ok()
                        {
                            last = Some(view);
                            relist = false;
                            continue;
                        }
                    }
                    Some(None) if !relist => {
                        pause(stop).await;
                        let due = policy
                            .recheck
                            .zip(published.as_ref())
                            .is_some_and(|(d, p)| p.checked.elapsed() >= d);
                        if !due {
                            continue;
                        }
                        if let Some(view) = &last
                            && policy
                                .reconcile(
                                    self,
                                    &binding,
                                    view,
                                    &mut published,
                                    status,
                                    Instant::now() + approval_timeout,
                                )
                                .await
                                .is_ok()
                        {
                            continue;
                        }
                    }
                    _ => {}
                }
                // A transport failure or invalid observation cannot prolong
                // an expired view. Keep the cursor to reject older re-lists.
                self.clear().await?;
                status.send_replace(SourceState::Rejected);
                published = None;
                relist = true;
                pause(stop).await;
            }
            self.clear().await?;
            status.send_replace(SourceState::Waiting);
        }
        Ok(())
    }
}

async fn pause(stop: &CancellationToken) {
    tokio::select! {
        _ = stop.cancelled() => {},
        _ = tokio::time::sleep(Duration::from_millis(100)) => {},
    }
}
