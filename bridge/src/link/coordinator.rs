//! Serialize edits per authenticated connection; data frames never wait here.
use super::*;
use tokio::time::Instant;

struct Request {
    serial: u64,
    missing: Vec<String>,
    rows: Desired,
    ack: Option<oneshot::Sender<Result<Status>>>,
}

struct Coordinator<'a> {
    core: &'a assembly::Core,
    wire: &'a Arc<Wire>,
    port: &'a Port,
    publisher: Publisher,
    // Remote service advertisements have their own monotone version space.
    catalog: u64,
    highest_lease: u64,
    offers: BTreeMap<u64, Offer>,
    // Remote requests running here, and local requests running there.
    mounted: u64,
    acknowledged: u64,
    waiting: Vec<String>,
    serial: u64,
    pending: Option<Request>,
    deadline: Instant,
}
impl Coordinator<'_> {
    fn newer(&self, seen: u64, n: u64) -> bool {
        rules::newer(
            self.port.status.borrow().epoch,
            self.wire.local.epoch,
            seen,
            n,
        )
    }

    fn propose(&mut self, rows: Desired, available: &[String]) -> Result<Request> {
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or("activation revision exhausted")?;
        let granted = available.iter().collect::<BTreeSet<_>>();
        let (mut selected, mut missing) = (BTreeMap::new(), vec![]);
        for (key, config) in &rows {
            if granted.contains(key) {
                selected.insert(key, config);
            } else {
                missing.push(key.clone())
            }
        }
        self.wire.control(Tag::Desired, self.serial, &selected)?;
        self.deadline = Instant::now() + self.wire.limits.timeout;
        Ok(Request {
            serial: self.serial,
            missing,
            rows,
            ack: None,
        })
    }

    fn submit(&mut self, change: Change) -> Result<Request> {
        let mut rows = lock(&self.port.desired).clone();
        let available = self.port.status.borrow().plugins.clone();
        match change {
            Change::Put(id, config) => {
                if !available.contains(&id) {
                    return Err("alias not granted by peer".into());
                }
                rows.insert(id, config);
            }
            Change::Remove(id) => {
                rows.remove(&id);
            }
            Change::Replace(plan) => {
                let names = available.iter().collect::<BTreeSet<_>>();
                if plan.keys().any(|n| !names.contains(n)) {
                    return Err("alias not granted by peer".into());
                }
                rows = plan;
            }
            // A product may target a newer device catalog. Project only
            // granted aliases, as at first connect, and report the rest.
            Change::Reconcile(plan) => rows = plan,
        }
        self.propose(rows, &available)
    }

    fn edit(&mut self, edit: Edit) {
        if edit.reply.is_closed() {
            return;
        }
        match self.submit(edit.change) {
            Ok(mut pending) => {
                pending.ack = Some(edit.reply);
                self.pending = Some(pending);
            }
            Err(e) => {
                let _ = edit.reply.send(Err(e));
            }
        }
    }

    async fn advertise_changes(&mut self) -> Result<()> {
        self.core.advertise(self.wire, &mut self.publisher).await?;
        let (declined, now) = self.core.changes(self.wire).await?;
        if self.port.status.borrow().declined != declined {
            self.port.status.send_modify(|s| s.declined = declined);
        }
        if self.acknowledged != 0 && self.waiting != now {
            self.waiting = now;
            self.wire.control(
                Tag::Ack,
                self.acknowledged,
                &Ack {
                    accepted: true,
                    waiting: self.waiting.clone(),
                },
            )?;
        }
        Ok(())
    }

    async fn announcement(&mut self, f: Frame) -> Result<()> {
        if !self.newer(self.catalog, f.serial) {
            return Ok(());
        }
        let message: Catalog = f.parse()?;
        let mut offers = BTreeMap::new();
        for offer in &message.services {
            let same = self.offers.get(&offer.lease) == Some(offer);
            if !rules::fresh_lease(self.highest_lease, offer.lease, same) {
                return Err("reused service lease".into());
            }
            offers.insert(offer.lease, offer.clone());
        }
        let declined = self.core.accept(self.wire, &message).await?;
        if let Some(bus) = &self.core.bus
            && bus.attach(&self.port.policy, &message)
        {
            self.core.refresh_catalogs();
        }
        #[cfg(feature = "routing")]
        crate::routing::update_grants(
            self.core,
            self.wire,
            &message,
            self.port.status.borrow().ready,
        );
        self.offers = offers;
        if let Some(&n) = self.offers.keys().next_back() {
            self.highest_lease = self.highest_lease.max(n)
        }
        if self.catalog == 0 {
            let rows = lock(&self.port.desired).clone();
            self.pending = Some(self.propose(rows, &message.plugins)?);
        }
        self.catalog = f.serial;
        self.port.status.send_modify(|s| {
            s.services = message.services.iter().map(Into::into).collect();
            s.listeners = message
                .topics
                .iter()
                .filter(|t| t.name != "bridge.paths")
                .map(|t| RemoteListener {
                    topic: t.name.clone(),
                    mode: t.mode.clone(),
                    path: vec![self.port.policy.id.clone()],
                })
                .chain(message.listeners.iter().map(|e| RemoteListener {
                    topic: e.topic.name.clone(),
                    mode: e.topic.mode.clone(),
                    path: e.path.clone(),
                }))
                .collect();
            s.plugins = message.plugins;
            s.declined = declined;
        });
        Ok(())
    }

    async fn activate(&mut self, f: Frame) -> Result<()> {
        if !self.newer(self.mounted, f.serial) {
            return Ok(());
        }
        let rows = f.parse()?;
        let result = self.core.deploy(self.wire, rows).await;
        // A successful deployment receipt cannot overtake the service catalog.
        self.core.advertise(self.wire, &mut self.publisher).await?;
        let ack = Ack {
            accepted: result.is_ok(),
            waiting: result.unwrap_or_default(),
        };
        if ack.accepted {
            self.acknowledged = f.serial;
            self.waiting.clone_from(&ack.waiting);
        }
        self.wire.control(Tag::Ack, f.serial, &ack)?;
        self.mounted = f.serial;
        Ok(())
    }

    fn receipt(&mut self, f: Frame) -> Result<()> {
        let ack: Ack = f.parse()?;
        if ack.waiting.iter().collect::<BTreeSet<_>>().len() != ack.waiting.len() {
            return Err("duplicate pending component".into());
        }
        if f.serial == self.port.status.borrow().revision && ack.accepted {
            // Previously accepted rows may temporarily lose a dependency.
            if ack
                .waiting
                .iter()
                .any(|name| !lock(&self.port.desired).contains_key(name))
            {
                return Err("unknown pending component".into());
            }
            self.port.status.send_modify(|s| s.waiting = ack.waiting);
            return Ok(());
        }
        let pending = self.pending.take().ok_or("unexpected deployment receipt")?;
        if f.serial != pending.serial
            || ack
                .waiting
                .iter()
                .any(|name| !pending.rows.contains_key(name))
        {
            return Err("unexpected deployment revision or component".into());
        }
        if ack.accepted {
            *lock(&self.port.desired) = pending.rows
        }
        #[cfg(feature = "routing")]
        let opening = !self.port.status.borrow().ready;
        self.port.status.send_modify(|s| {
            s.ready = true;
            s.rejected = !ack.accepted;
            if ack.accepted {
                s.unavailable = pending.missing;
                s.revision = f.serial;
                s.waiting = ack.waiting;
            }
        });
        #[cfg(feature = "routing")]
        if opening {
            self.core.members.link_changed(self.wire, None);
        }
        if let Some(reply) = pending.ack {
            let _ = reply.send(if ack.accepted {
                Ok(self.port.status.borrow().clone())
            } else {
                Err("peer rejected component selection".into())
            });
        }
        Ok(())
    }

    async fn receive(&mut self, f: Frame) -> Result<()> {
        if self.catalog == 0 && f.tag != Tag::Catalog {
            return Err("missing initial catalog".into());
        }
        match f.tag {
            Tag::Catalog => self.announcement(f).await,
            Tag::Desired => self.activate(f).await,
            Tag::Ack => self.receipt(f),
            _ => Err("unexpected control frame".into()),
        }
    }
}

pub(super) async fn coordinate(
    node: &Node,
    wire: &Arc<Wire>,
    mut frames: mpsc::Receiver<Frame>,
    mut changes: mpsc::Receiver<Edit>,
) -> Result<()> {
    let core = &node.0;
    let port = core.port(&wire.peer.id)?;
    let mut notifications = core.observe()?;
    let duration = wire.limits.timeout;
    let mut coordinator = Coordinator {
        core,
        wire,
        port: &port,
        publisher: Publisher::new(),
        catalog: 0,
        highest_lease: 0,
        offers: BTreeMap::new(),
        mounted: 0,
        acknowledged: 0,
        waiting: vec![],
        serial: 0,
        pending: None,
        deadline: Instant::now() + duration,
    };
    timeout(duration, core.advertise(wire, &mut coordinator.publisher)).await??;
    loop {
        let syncing = coordinator.pending.is_some() || coordinator.catalog == 0;
        tokio::select! {
            _ = tokio::time::sleep_until(coordinator.deadline), if syncing => {
                return Err("peer synchronization timed out".into())
            }
            changed = notifications.changed() => {
                changed?;
                timeout(duration,coordinator.advertise_changes()).await??;
            }
            Some(edit) = changes.recv(), if !syncing => coordinator.edit(edit),
            Some(frame) = frames.recv() => timeout(duration,coordinator.receive(frame)).await??,
        }
    }
}
