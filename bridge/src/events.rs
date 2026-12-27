//! Typed bus extension. A peer has one kernel-owned outgoing listener per
//! selected topic, and one guarded inbox. A relayed event visits a node once.
mod continuation;
mod paths;
pub(crate) use paths::marker;

use super::*;
use crate::channel::{Outgoing, Wire};
use crate::protocol::{Catalog, Frame, ListenerRoute, Tag, Topic};
pub(crate) use continuation::Steps;
use paths::{Route, Table};
use plugin_sdk::{
    Call, Ctx, Event, Manifest, ServiceFuture,
    channel::{
        Endpoint, Remote,
        events::{AsyncNext, EventCodec, EventPort, NamedEventCodec, Next, Reply, Resume},
    },
    envelope::{Body, Envelope},
    events::{AsyncWaterfall, Bail, Emit, Parallel, Serial, Waterfall},
    host,
};
use serde::{Serialize, de::DeserializeOwned};

pub(crate) const HUB: Id = "bridge.events";
pub(crate) const INBOX: u64 = u64::MAX;

#[derive(Serialize, serde::Deserialize)]
#[serde(
    tag = "action",
    content = "value",
    rename_all = "camelCase",
    deny_unknown_fields
)]
enum Decision {
    Continue,
    Stop(Value),
}
#[derive(Clone, Copy)]
enum Codec {
    Static(EventCodec),
    #[cfg_attr(not(feature = "routing"), allow(dead_code))]
    Named(NamedEventCodec),
}

impl Codec {
    fn marker(self) -> std::any::TypeId {
        match self {
            Self::Static(c) => c.marker,
            Self::Named(c) => c.marker,
        }
    }
    fn id(self) -> kernel::TopicId {
        match self {
            Self::Static(c) => kernel::TopicId {
                name: c.topic,
                major: c.major,
            },
            Self::Named(c) => c.contract.id(),
        }
    }
    fn declare(self, m: Manifest, send: bool) -> Manifest {
        match self {
            Self::Static(c) => (c.declare)(m, send, !send),
            Self::Named(c) if send => m.observes_contract(c.contract),
            Self::Named(c) => m.emits_contract(c.contract),
        }
    }
    fn attach(self, ctx: &mut Ctx<'_, plugin_sdk::Setup>, port: Arc<dyn EventPort>) -> Result<()> {
        match self {
            Self::Static(c) => (c.attach)(ctx, port),
            Self::Named(c) => c.attach(ctx, port),
        }
    }
    fn invoke<'a>(
        self,
        ctx: &'a Ctx<'a, Call>,
        value: Value,
        next: Option<&'a dyn Resume>,
    ) -> ServiceFuture<'a, Reply> {
        match self {
            Self::Static(c) => (c.invoke)(ctx, value, next),
            Self::Named(c) => c.invoke(ctx, value, next),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Definition {
    topic: Topic,
    codec: Codec,
}

impl Definition {
    fn new(codec: EventCodec) -> Self {
        Self {
            topic: Topic {
                name: codec.topic.to_owned(),
                major: codec.major,
                minor: codec.minor,
                mode: codec.mode.into(),
            },
            codec: Codec::Static(codec),
        }
    }

    #[cfg(feature = "routing")]
    pub(crate) fn named(name: &str, codec: NamedEventCodec) -> Self {
        Self {
            topic: Topic {
                name: name.to_owned(),
                major: codec.contract.id().major,
                minor: codec.minor,
                mode: codec.mode.into(),
            },
            codec: Codec::Named(codec),
        }
    }
}

impl Peer {
    pub(crate) fn discover_events(&mut self, k: &KernelBuilder) -> Result<()> {
        let mut known = BTreeMap::new();
        for manifest in k.manifests() {
            for (send, names) in [(true, &manifest.emits), (false, &manifest.observes)] {
                for contract in names {
                    let Some(&codec) = contract.codec::<EventCodec>() else {
                        continue;
                    };
                    if self.private.contains(codec.topic) {
                        continue;
                    }
                    let def = Definition::new(codec);
                    if let Some(marker) = known.insert(codec.topic, codec.marker)
                        && marker != codec.marker
                    {
                        return Err("conflicting event types in discovery".into());
                    }
                    let grants = if send { &self.send } else { &self.receive };
                    if !grants.contains(&def.topic) {
                        self.event(def, send)?;
                    }
                }
            }
        }
        Ok(())
    }
    pub(crate) fn event(&mut self, def: Definition, send: bool) -> Result<&mut Self> {
        if !valid(&def.topic.name) || def.topic.name == paths::marker().name {
            return Err("invalid or reserved event name".into());
        }
        let topics = if send {
            &mut self.send
        } else {
            &mut self.receive
        };
        if !topics.insert(def.topic.clone()) {
            return Err("duplicate event grant".into());
        }
        self.topics.push(def);
        Ok(self)
    }
    pub fn send_event<E: Event<Mode = Emit>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), true)
    }
    pub fn receive_event<E: Event<Mode = Emit>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), false)
    }
    pub fn send_parallel<E: Event<Mode = Parallel>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), true)
    }
    pub fn receive_parallel<E: Event<Mode = Parallel>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), false)
    }
    pub fn send_waterfall<E: Event<Mode = AsyncWaterfall>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
        E::Value: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), true)
    }
    pub fn receive_waterfall<E: Event<Mode = AsyncWaterfall>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
        E::Value: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), false)
    }
    pub fn send_serial<E: Event<Mode = Serial>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
        E::Value: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), true)
    }
    pub fn receive_serial<E: Event<Mode = Serial>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
        E::Value: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), false)
    }
    pub fn send_bail<E: Event<Mode = Bail>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
        E::Value: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), true)
    }
    pub fn receive_bail<E: Event<Mode = Bail>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
        E::Value: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), false)
    }
    pub fn send_sync_waterfall<E: Event<Mode = Waterfall>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
        E::Value: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), true)
    }
    pub fn receive_sync_waterfall<E: Event<Mode = Waterfall>>(&mut self) -> Result<&mut Self>
    where
        E::Payload: Serialize + DeserializeOwned,
        E::Value: Serialize + DeserializeOwned,
    {
        self.event(Definition::new(EventCodec::of::<E>()), false)
    }
}

#[plugin_sdk::service(key = "bridge.inbox", version = "1.0", accessor = "bridge_inbox", wire)]
trait Inbox {
    async fn deliver(&self, ctx: &Ctx<'_, Call>, message: Value) -> Result<Value>;
    async fn proceed(&self, ticket: String) -> Result<Value>;
}
struct Caller(Arc<Wire>, String);
impl Resume for Caller {
    fn resume<'a>(&'a self, ctx: &'a Ctx<'a, Call>) -> AsyncNext<'a> {
        Box::pin(continuation::proceed(self.0.clone(), self.1.clone(), ctx))
    }
    fn resume_sync(&self, ctx: &Ctx<'_, Call>) -> Result<Value> {
        self.0
            .drive(continuation::proceed(self.0.clone(), self.1.clone(), ctx))
    }
}

struct Listener {
    bus: Bus,
    slot: Id,
    allowed: BTreeMap<String, Definition>,
}
impl Inbox for Listener {
    async fn proceed(&self, ticket: String) -> Result<Value> {
        let wire = self.bus.live(self.slot)?;
        wire.steps.proceed(ticket).await
    }
    async fn deliver(&self, ctx: &Ctx<'_, Call>, message: Value) -> Result<Value> {
        let wire = self.bus.live(self.slot)?;
        let (msg, route) = split(message)?;
        wire.peer.check(&msg)?;
        let (major, minor) = msg.contract_version()?;
        let (name, phase, payload, ticket) = match msg.body {
            Body::Event {
                topic,
                sequence,
                payload,
            } => (
                topic,
                if sequence.is_some() {
                    "emit"
                } else {
                    "parallel"
                }
                .into(),
                payload,
                None,
            ),
            Body::Hook {
                request_id,
                hook,
                phase,
                payload,
            } if matches!(phase.as_str(), "bail" | "serial" | "waterfall") => {
                (hook, phase, payload, Some(request_id))
            }
            _ => return Err("expected a typed event".into()),
        };
        let t = Topic {
            name,
            major,
            minor,
            mode: phase,
        };
        let resume = ticket
            .filter(|_| t.mode == "waterfall")
            .map(|id| Caller(wire.clone(), id));
        if !route.is_empty() {
            let dest = lock(&self.bus.table).forward(&wire.peer.id, &t, route)?;
            return match t.mode.as_str() {
                "emit" => {
                    notify(dest, &t, payload)?;
                    Ok(Value::Null)
                }
                "waterfall" => {
                    let previous = resume.ok_or("missing next")?;
                    continuation::around(
                        dest,
                        t,
                        payload,
                        ctx,
                        continuation::proceed::<Value>(previous.0, previous.1, ctx),
                    )
                    .await
                }
                _ => send(dest, &t, payload, ctx).await,
            };
        }
        let def = self
            .allowed
            .get(&t.name)
            .filter(|d| d.topic.accepts(&t))
            .ok_or("ungranted event")?;
        let exclude = self.bus.senders.clone();
        let receiver = ctx.filter(move |c| !exclude.contains(c.component()));
        let result = def
            .codec
            .invoke(
                &receiver,
                payload,
                resume.as_ref().map(|r| r as &dyn Resume),
            )
            .await?;
        match t.mode.as_str() {
            "serial" | "bail" => Ok(serde_json::to_value(match result {
                Some(value) => Decision::Stop(serde_json::to_value(value)?),
                None => Decision::Continue,
            })?),
            "waterfall" => result.ok_or_else(|| "missing waterfall result".into()),
            _ => Ok(Value::Null),
        }
    }
}
fn split(mut value: Value) -> Result<(Envelope, Vec<String>)> {
    let route = match value.as_object_mut().and_then(|m| m.remove("route")) {
        Some(path) => serde_json::from_value(path)?,
        None => vec![],
    };
    let msg: Envelope = serde_json::from_value(value)?;
    msg.validate()?;
    Ok((msg, route))
}
fn packet(dest: &Route, t: &Topic, body: Body) -> Result<Value> {
    let msg = dest
        .wire
        .local
        .message(format!("{}.{}", t.major, t.minor), body);
    msg.validate()?;
    let mut value = serde_json::to_value(msg)?;
    if !dest.tail.is_empty() {
        value["route"] = serde_json::to_value(&dest.tail)?;
    }
    Ok(value)
}
fn notify(dest: Route, t: &Topic, payload: Value) -> Result<()> {
    let mut seq = lock(&dest.wire.notify);
    let n = seq.checked_add(1).ok_or("event numbers exhausted")?;
    let message = packet(
        &dest,
        t,
        Body::Event {
            topic: t.name.clone(),
            sequence: Some(n),
            payload,
        },
    )?;
    dest.wire
        .transmit(Frame::new(Tag::Notify, n, 0, serde_json::to_vec(&message)?))?;
    *seq = n;
    Ok(())
}
async fn forward(dest: Route, topic: &Topic, body: Body, ctx: &Ctx<'_, Call>) -> Result<Value> {
    let event = packet(&dest, topic, body)?;
    let wire = dest.wire;
    let grant = Outgoing {
        wire: wire.clone(),
        lease: INBOX,
        methods: Arc::new(BTreeSet::from(["deliver".into()])),
    };
    let client = Remote::<InboxService>::new(wire.local.identity()?, wire.peer.identity()?, grant)
        .named(&wire.local.id);
    client.request("deliver", event, Some(ctx)).await
}
async fn send(dest: Route, t: &Topic, payload: Value, ctx: &Ctx<'_, Call>) -> Result<Value> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static ID: AtomicU64 = AtomicU64::new(1);
    let body = match t.mode.as_str() {
        "parallel" => Body::Event {
            topic: t.name.clone(),
            sequence: None,
            payload,
        },
        "bail" | "serial" => {
            let call = ID
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |x| x.checked_add(1))
                .map_err(|_| "hook ids exhausted")?;
            Body::Hook {
                request_id: format!("{}-{call}", t.mode),
                hook: t.name.clone(),
                phase: t.mode.clone(),
                payload,
            }
        }
        _ => return Err("unexpected event dispatch".into()),
    };
    forward(dest, t, body, ctx).await
}

struct Forwarder {
    bus: Bus,
    peer: String,
    epoch: u64,
    topic: Topic,
}
impl Forwarder {
    fn destinations(&self) -> Vec<Route> {
        lock(&self.bus.table).destinations(&self.topic, &self.peer, self.epoch)
    }
}
impl EventPort for Forwarder {
    fn notify(&self, payload: Value) -> Result<()> {
        let mut first = None;
        for dest in self.destinations() {
            if let Err(e) = notify(dest, &self.topic, payload.clone()) {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }
    fn call<'a>(
        self: Arc<Self>,
        ctx: &'a Ctx<'a, Call>,
        payload: Value,
        next: Option<AsyncNext<'a>>,
    ) -> ServiceFuture<'a, Reply> {
        let routes = self.destinations();
        Box::pin(async move {
            if let Some(mut next) = next {
                for dest in routes.into_iter().rev() {
                    next = Box::pin(continuation::around(
                        dest,
                        self.topic.clone(),
                        payload.clone(),
                        ctx,
                        next,
                    ));
                }
                return Ok(Some(next.await?));
            }
            if self.topic.mode == "parallel" {
                use futures_util::{StreamExt, stream::FuturesUnordered};
                let mut jobs = FuturesUnordered::new();
                for dest in routes {
                    jobs.push(send(dest, &self.topic, payload.clone(), ctx));
                }
                let mut first = None;
                while let Some(r) = jobs.next().await {
                    if let Err(e) = r {
                        first.get_or_insert(e);
                    }
                }
                if let Some(e) = first {
                    return Err(e);
                }
            } else {
                for dest in routes {
                    let answer = send(dest, &self.topic, payload.clone(), ctx).await?;
                    if let Decision::Stop(v) = serde_json::from_value(answer)? {
                        return Ok(Some(v));
                    }
                }
            }
            Ok(None)
        })
    }
    fn call_sync(&self, ctx: &Ctx<'_, Call>, payload: Value, next: Option<Next<'_>>) -> Reply {
        let routes = self.destinations();
        if let Some(next) = next {
            let mut next: Next<'_> = next;
            for dest in routes.into_iter().rev() {
                let data = payload.clone();
                let t = self.topic.clone();
                next =
                    Box::new(move || {
                        dest.wire.clone().drive(continuation::around(
                            dest,
                            t,
                            data,
                            ctx,
                            async move { next() },
                        ))
                    });
            }
            return Ok(Some(next()?));
        }
        for dest in routes {
            let answer = dest
                .wire
                .clone()
                .drive(send(dest, &self.topic, payload.clone(), ctx))?;
            if let Decision::Stop(v) = serde_json::from_value(answer)? {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }
}

#[derive(Default)]
pub(crate) struct Changes(pub tokio::sync::Notify);
impl std::task::Wake for Changes {
    fn wake(self: Arc<Self>) {
        self.0.notify_one()
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one()
    }
}
#[derive(Clone, Default)]
pub(crate) struct Bus {
    pub changes: Arc<Changes>,
    table: Arc<Mutex<Table>>,
    known: Arc<BTreeSet<Id>>,
    pub senders: Arc<BTreeSet<Id>>,
}
#[derive(Eq, PartialEq)]
struct Active {
    peer: String,
    epoch: u64,
    topics: BTreeSet<Topic>,
}

impl Node {
    /// The local dispatch identity of the listeners reached via this peer.
    /// Pass it to the existing ctx.filter predicate to select a connection.
    pub fn event_component(&self, peer: &str) -> Result<Id> {
        let p = &self.0.port(peer)?.policy;
        if p.send.is_empty() {
            return Err("no event sender configured".into());
        }
        Ok(p.inbox)
    }
}
impl Bus {
    pub fn install(b: &mut KernelBuilder, peers: &[&Peer], limits: Limits) -> Result<Option<Self>> {
        if !peers.iter().any(|p| p.transit || !p.topics.is_empty()) {
            return Ok(None);
        }
        let bus = Self {
            senders: Arc::new(
                peers
                    .iter()
                    .filter(|p| !p.send.is_empty())
                    .map(|p| p.inbox)
                    .collect(),
            ),
            known: Arc::new(
                b.manifests()
                    .flat_map(|m| {
                        m.exports
                            .iter()
                            .map(|e| e.id().name)
                            .chain(m.imports.iter().map(|i| i.id().name))
                    })
                    .collect(),
            ),
            ..Default::default()
        };
        let mut defs = BTreeMap::new();
        let mut inbound = BTreeMap::new();
        let mut m = Manifest::new(HUB).scheduled(limits.schedule()?);
        for p in peers {
            let mut send = BTreeMap::new();
            let mut receive = BTreeMap::new();
            for def in &p.topics {
                let d = defs.entry(def.topic.name.clone()).or_insert(def.clone());
                if d.codec.marker() != def.codec.marker() || d.codec.id() != def.codec.id() {
                    return Err("incompatible event types with same name".into());
                }
                if p.send.contains(&def.topic) {
                    send.insert(def.topic.clone(), def.codec);
                }
                if p.receive.contains(&def.topic) {
                    receive.insert(def.topic.name.clone(), def.clone());
                }
            }
            if p.transit || !receive.is_empty() || p.send.iter().any(|t| t.mode == "waterfall") {
                m = m.provide_named::<InboxService>(p.inbox, 0);
                inbound.insert(p.inbox, receive);
            }
            if !send.is_empty() {
                let mut sender = Manifest::new(p.inbox).scheduled(limits.schedule()?);
                for codec in send.values() {
                    sender = codec.declare(sender, true);
                }
                let owner = bus.clone();
                host::register_with::<Active>(b, sender, move |c, active| {
                    for topic in &active.topics {
                        let codec = send.get(topic).ok_or("undeclared sender")?;
                        let endpoint = Forwarder {
                            bus: owner.clone(),
                            peer: active.peer.clone(),
                            epoch: active.epoch,
                            topic: topic.clone(),
                        };
                        codec.attach(c, Arc::new(endpoint))?;
                    }
                    Ok(())
                })?;
            }
        }
        for def in defs.values() {
            if peers.iter().any(|p| p.receive.contains(&def.topic)) {
                m = def.codec.declare(m, false);
            }
        }
        let transit = peers.iter().any(|p| p.transit);
        if transit {
            m = m.provide::<crate::relay::TransitService>(0);
        }
        let owner = bus.clone();
        host::register(b, m, move |c| {
            if transit {
                c.provide::<crate::relay::TransitService>(owner.clone())?;
            }
            for (&slot, allowed) in &inbound {
                c.provide_named::<InboxService>(
                    slot,
                    Listener {
                        bus: owner.clone(),
                        slot,
                        allowed: allowed.clone(),
                    },
                )?;
            }
            Ok(())
        })?;
        Ok(Some(bus))
    }
    pub fn bind(&self, node: &Node, wire: &Arc<Wire>) -> Result<()> {
        let p = &node.0.port(&wire.peer.id)?.policy;
        let mut methods = Vec::new();
        if p.transit || p.receive.iter().any(|t| t.mode != "emit") {
            methods.push("deliver");
        }
        if p.transit || p.send.iter().any(|t| t.mode == "waterfall") {
            methods.push("proceed");
        }
        if !methods.is_empty() {
            let h = node
                .kernel()
                .service_named::<InboxService>(node.scope(), p.inbox)
                .ok_or("missing inbox")?;
            let endpoint =
                Endpoint::bind(h, wire.local.identity()?, wire.peer.identity()?, &methods)?
                    .wire_name(&wire.peer.id)?;
            *lock(&wire.inbox) = Some(Arc::new(endpoint));
        }
        lock(&self.table).insert(wire, p);
        Ok(())
    }
    pub fn attach(&self, p: &Peer, c: &Catalog) -> bool {
        lock(&self.table).update(p, c, &self.known)
    }
    pub fn detach(&self, w: &Wire) {
        lock(&self.table).detach(w);
    }
    pub fn relay_offers(&self, recipient: &str) -> Vec<(protocol::Offer, u64)> {
        lock(&self.table).relay_offers(recipient)
    }
    pub fn approved(&self, peer: &str, epoch: u64, lease: u64) -> Result<Arc<Wire>> {
        lock(&self.table).approved(peer, epoch, lease)
    }
    fn live(&self, slot: Id) -> Result<Arc<Wire>> {
        lock(&self.table)
            .live_slot(slot)
            .ok_or_else(|| "event sender offline".into())
    }
    pub fn select(p: &Peer, c: &Catalog) -> BTreeSet<Topic> {
        p.send
            .iter()
            .filter(|&t| {
                c.topics.iter().any(|s| s.accepts(t))
                    || (p.discover
                        && c.topics.contains(&paths::marker())
                        && c.listeners.iter().any(|r| r.topic.accepts(t)))
            })
            .cloned()
            .collect()
    }
    pub fn selection(
        id: Id,
        peer: &str,
        epoch: u64,
        topics: &BTreeSet<Topic>,
    ) -> ComponentSelection<'static> {
        ComponentSelection::configured_value(
            id,
            Active {
                peer: peer.to_owned(),
                epoch,
                topics: topics.clone(),
            },
        )
    }
    pub fn catalog(
        &self,
        core: &assembly::Core,
        p: &Peer,
        view: &kernel::RegistrySnapshot,
    ) -> Result<(Vec<Topic>, Vec<ListenerRoute>)> {
        let mut local = BTreeSet::new();
        let waker = std::task::Waker::from(self.changes.clone());
        for def in &p.topics {
            if p.receive.contains(&def.topic) && !local.contains(&def.topic) {
                let id = def.codec.id();
                if (!p.discover && matches!(def.codec, Codec::Static(_)))
                    || core
                        .kernel
                        .watch_listener_components_at(view, id, Some(&waker))?
                        .iter()
                        .any(|id| !self.senders.contains(id))
                {
                    local.insert(def.topic.clone());
                }
            }
        }
        if p.discover {
            local.insert(paths::marker());
        }
        let paths = lock(&self.table).advertise(&core.id, &p.id);
        Ok((local.into_iter().collect(), paths))
    }
    pub async fn deliver(&self, node: &Node, wire: &Wire, frame: Frame) -> Result<()> {
        // Notifications can wait in a bounded queue after frame admission.
        if !wire.admitting() {
            return Err("event source withdrawn".into());
        }
        let raw: Value = serde_json::from_slice(&frame.data)?;
        let (msg, _) = split(raw.clone())?;
        wire.peer.check(&msg)?;
        if !matches!(&msg.body,Body::Event{sequence:Some(n),..}if *n==frame.serial) {
            return Err("invalid notification".into());
        }
        let h = node
            .kernel()
            .service_named::<InboxService>(node.scope(), node.0.port(&wire.peer.id)?.policy.inbox)
            .ok_or("ungranted sender")?;
        let options = host::CallOptions::default()
            .at_least_bytes(frame.data.len())
            .with_deadline(std::time::Instant::now() + wire.limits.timeout);
        InboxService::bind_with(&h, options).deliver(raw).await?;
        Ok(())
    }
}
