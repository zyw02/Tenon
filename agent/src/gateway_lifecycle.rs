use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use crate::{Result, slot};

slot!(
    GatewayLifecycleSlot,
    "gateway.lifecycle",
    Arc<GatewayLifecycle>
);
pub(crate) const COMPONENT: &str = "gateway-lifecycle";

#[derive(Default)]
pub struct GatewayLifecycle {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next: u64,
    ready: BTreeMap<u64, Arc<LiveGateway>>,
    observers: BTreeMap<u64, Sender<GatewayEvent>>,
}

impl State {
    fn allocate(&mut self) -> Result<u64> {
        self.next = self
            .next
            .checked_add(1)
            .ok_or("Gateway lifecycle IDs exhausted")?;
        Ok(self.next)
    }

    fn broadcast(&mut self, event: GatewayEvent) {
        self.observers
            .retain(|_, observer| observer.send(event.clone()).is_ok());
    }
}

pub(crate) struct LiveGateway {
    pub id: u64,
    pub port: u16,
    draining: AtomicBool,
}

impl LiveGateway {
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
pub(crate) enum GatewayEvent {
    Started(Arc<LiveGateway>),
    Draining(u64),
    Stopped { id: u64, reason: String },
}

impl GatewayLifecycle {
    pub(crate) fn observe(self: &Arc<Self>) -> Result<GatewayObserver> {
        let (send, receive) = mpsc::channel();
        let mut state = self.state.lock().expect("Gateway lifecycle");
        let id = state.allocate()?;
        for gateway in state
            .ready
            .values()
            .filter(|gateway| !gateway.is_draining())
        {
            send.send(GatewayEvent::Started(gateway.clone()))?;
        }
        state.observers.insert(id, send);
        Ok(GatewayObserver {
            owner: self.clone(),
            id,
            receive,
        })
    }

    pub(crate) fn started(self: &Arc<Self>, port: u16) -> Result<GatewayLease> {
        if port == 0 {
            return Err("Gateway readiness needs a listening port".into());
        }
        let mut state = self.state.lock().expect("Gateway lifecycle");
        let id = state.allocate()?;
        let gateway = Arc::new(LiveGateway {
            id,
            port,
            draining: AtomicBool::new(false),
        });
        state.ready.insert(id, gateway.clone());
        state.broadcast(GatewayEvent::Started(gateway.clone()));
        Ok(GatewayLease {
            owner: self.clone(),
            gateway,
            stopped: false,
        })
    }
}

pub(crate) struct GatewayObserver {
    owner: Arc<GatewayLifecycle>,
    id: u64,
    pub receive: Receiver<GatewayEvent>,
}

impl Drop for GatewayObserver {
    fn drop(&mut self) {
        self.owner
            .state
            .lock()
            .expect("Gateway lifecycle")
            .observers
            .remove(&self.id);
    }
}

pub(crate) struct GatewayLease {
    owner: Arc<GatewayLifecycle>,
    gateway: Arc<LiveGateway>,
    stopped: bool,
}

impl GatewayLease {
    pub fn drain(&self) {
        let mut state = self.owner.state.lock().expect("Gateway lifecycle");
        if !self.gateway.draining.swap(true, Ordering::AcqRel) {
            state.broadcast(GatewayEvent::Draining(self.gateway.id));
        }
    }

    pub fn stop(&mut self, reason: String) {
        if self.stopped {
            return;
        }
        self.drain();
        let mut state = self.owner.state.lock().expect("Gateway lifecycle");
        state.ready.remove(&self.gateway.id);
        state.broadcast(GatewayEvent::Stopped {
            id: self.gateway.id,
            reason,
        });
        self.stopped = true;
    }
}

impl Drop for GatewayLease {
    fn drop(&mut self) {
        self.stop("Gateway connection closed".into());
    }
}
