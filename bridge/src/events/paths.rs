//! A listener has one origin. Choose a single shortest live path for it,
//! even in a diamond, and consume that exact path at each hop. No floods.
use super::*;
use crate::protocol::{ListenerRoute, MAX_HOPS};
use std::sync::Weak;

pub(crate) fn marker() -> Topic {
    Topic {
        name: "bridge.paths".into(),
        major: 1,
        minor: 0,
        mode: "emit".into(),
    }
}
impl Topic {
    pub(super) fn accepts(&self, request: &Topic) -> bool {
        self.name == request.name
            && self.major == request.major
            && self.minor >= request.minor
            && self.mode == request.mode
    }
}
impl ListenerRoute {
    pub(crate) fn valid_for(&self, from: &str, local: &str) -> bool {
        let unique = self.path.iter().collect::<BTreeSet<_>>();
        (2..=MAX_HOPS).contains(&self.path.len())
            && self.path.last().is_some_and(|p| p == from)
            && unique.len() == self.path.len()
            && self.path.iter().all(|p| valid(p) && p != local)
            && valid(&self.topic.name)
            && self.topic.name != marker().name
            && matches!(
                self.topic.mode.as_str(),
                "emit" | "parallel" | "serial" | "bail" | "waterfall"
            )
    }
}
#[derive(Clone)]
pub(super) struct Route {
    pub wire: Arc<Wire>,
    // Origin first, next hop last. The immediate destination is implicit.
    pub tail: Vec<String>,
}
#[derive(Default)]
pub(super) struct Table {
    links: BTreeMap<String, Destination>,
    slots: BTreeMap<Id, String>,
    by_name: BTreeMap<String, Vec<ListenerRoute>>,
}
struct Destination {
    inbox: Id,
    wire: Weak<Wire>,
    extended: bool,
    transit: bool,
    private: BTreeSet<String>,
    entries: Vec<ListenerRoute>,
    offers: BTreeMap<u64, protocol::Offer>,
}
impl Table {
    pub(super) fn insert(&mut self, wire: &Arc<Wire>, p: &Peer) {
        if !p.inbox.is_empty() {
            self.slots.insert(p.inbox, p.id.clone());
        }
        self.links.insert(
            p.id.clone(),
            Destination {
                inbox: p.inbox,
                wire: Arc::downgrade(wire),
                transit: p.transit,
                private: p.private.clone(),
                extended: false,
                entries: Vec::new(),
                offers: Default::default(),
            },
        );
    }
    pub(super) fn detach(&mut self, wire: &Wire) {
        if self
            .links
            .get(&wire.peer.id)
            .is_some_and(|d| std::ptr::eq(d.wire.as_ptr(), wire))
        {
            let dest = self
                .links
                .remove(&wire.peer.id)
                .expect("matched live connection");
            if self.slots.get(dest.inbox) == Some(&wire.peer.id) {
                self.slots.remove(dest.inbox);
            }
            self.index();
        }
    }
    pub(super) fn update(&mut self, p: &Peer, c: &Catalog, known: &BTreeSet<Id>) -> bool {
        let (topics, listeners) = (&c.topics, &c.listeners);
        let Some(dest) = self.links.get_mut(&p.id) else {
            return false;
        };
        let extended = p.discover && topics.contains(&marker());
        let mut entries = Vec::new();
        let accepts = |t: &Topic| {
            !p.private.contains(&t.name) && (p.transit || p.send.iter().any(|s| t.accepts(s)))
        };
        for t in topics {
            if t != &marker() && accepts(t) {
                entries.push(ListenerRoute {
                    topic: t.clone(),
                    path: vec![p.id.clone()],
                });
            }
        }
        if extended {
            entries.extend(listeners.iter().filter(|e| accepts(&e.topic)).cloned());
        }
        entries.sort();
        let offers = c
            .services
            .iter()
            .filter(|s| {
                p.transit
                    && !known.contains(s.key.service.as_str())
                    && !p.private.contains(&s.key.service)
                    && p.permits_relay(&s.key.service)
                    && s.key.service != "aios.admission"
            })
            .map(|offer| (offer.lease, offer.clone()))
            .collect();
        if dest.extended == extended && dest.entries == entries && offers == dest.offers {
            return false;
        }
        dest.offers = offers;
        dest.extended = extended;
        dest.entries = entries;
        self.index();
        true
    }
    pub(super) fn relay_offers(&self, recipient: &str) -> Vec<(protocol::Offer, u64)> {
        let mut results = vec![];
        for (id, d) in &self.links {
            if let Some(wire) = self.live(id) {
                for offer in d.offers.values() {
                    if rules::forward(
                        d.transit,
                        offer.path.iter().any(|n| n == recipient),
                        offer.path.len(),
                        MAX_HOPS,
                    ) {
                        results.push((offer.clone(), wire.local.epoch));
                    }
                }
            }
        }
        results.sort_by_key(|(o, _)| o.path.len());
        results
    }
    pub(super) fn approved(&self, peer: &str, epoch: u64, lease: u64) -> Result<Arc<Wire>> {
        self.live(peer)
            .filter(|w| {
                rules::owns(w.local.epoch, epoch) && self.links[peer].offers.contains_key(&lease)
            })
            .ok_or_else(|| "upstream service withdrawn".into())
    }
    fn index(&mut self) {
        self.by_name.clear();
        for d in self.links.values() {
            for entry in &d.entries {
                self.by_name
                    .entry(entry.topic.name.clone())
                    .or_default()
                    .push(entry.clone());
            }
        }
        for entries in self.by_name.values_mut() {
            entries.sort_by(|a, b| (a.path.len(), &a.path).cmp(&(b.path.len(), &b.path)));
        }
    }
    pub(super) fn live_slot(&self, slot: Id) -> Option<Arc<Wire>> {
        self.live(self.slots.get(slot)?)
    }
    pub(super) fn live(&self, peer: &str) -> Option<Arc<Wire>> {
        self.links
            .get(peer)?
            .wire
            .upgrade()
            .filter(|w| !w.stop.is_cancelled() && !w.finish.is_cancelled() && w.admitting())
    }
    pub(super) fn advertise(&self, local: &str, recipient: &str) -> Vec<ListenerRoute> {
        let Some(peer) = self.links.get(recipient) else {
            return Vec::new();
        };
        if !peer.transit || !peer.extended {
            return Vec::new();
        }
        let mut selected = BTreeSet::new();
        let mut list = vec![];
        for (name, entries) in &self.by_name {
            if peer.private.contains(name) {
                continue;
            }
            for entry in entries {
                let via = entry.path.last().expect("nonempty");
                if rules::forward(
                    self.links.get(via).is_some_and(|p| p.transit),
                    entry.path.iter().any(|n| n == recipient),
                    entry.path.len(),
                    MAX_HOPS,
                ) && selected.insert((
                    &entry.path[0],
                    name,
                    entry.topic.major,
                    &entry.topic.mode,
                )) {
                    let mut advertised = entry.clone();
                    advertised.path.push(local.to_owned());
                    list.push(advertised);
                }
            }
        }
        list
    }
    pub(super) fn destinations(&self, t: &Topic, peer: &str, epoch: u64) -> Vec<Route> {
        let mut results = vec![];
        let mut seen = BTreeSet::new();
        if let Some(entries) = self.by_name.get(&t.name) {
            for e in entries {
                let Some(via) = e.path.last() else { continue };
                let live = self.live(via);
                if !rules::choose(
                    e.topic.accepts(t),
                    live.is_some(),
                    seen.contains(&e.path[0]),
                ) {
                    continue;
                }
                seen.insert(&e.path[0]);
                if via == peer
                    && let Some(wire) = live
                    && rules::owns(wire.local.epoch, epoch)
                {
                    results.push(Route {
                        wire,
                        tail: e.path[..e.path.len() - 1].to_vec(),
                    });
                }
            }
        }
        results
    }
    pub(super) fn forward(
        &self,
        sender: &str,
        topic: &Topic,
        mut path: Vec<String>,
    ) -> Result<Route> {
        let Some(here) = self.links.get(sender) else {
            return Err("missing sender".into());
        };
        let via = path.last().ok_or("empty listener path")?;
        let there = self.links.get(via).ok_or("unknown next hop")?;
        let allowed = rules::event_route(
            here.extended,
            here.transit,
            there.transit,
            here.private.contains(&topic.name),
            there
                .entries
                .iter()
                .any(|e| e.path == path && e.topic.accepts(topic)),
        );
        if !rules::forward(
            allowed,
            path.iter().any(|p| p == sender),
            path.len(),
            MAX_HOPS,
        ) {
            return Err("ungranted listener route".into());
        }
        let wire = self.live(via).ok_or("listener route is down")?;
        path.pop();
        Ok(Route { wire, tail: path })
    }
}
