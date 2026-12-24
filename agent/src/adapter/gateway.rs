use std::collections::BTreeSet;

use aios_kernel::TaskContext;
use serde_json::json;

use super::process::Peer;
use crate::gateway_lifecycle::{GatewayEvent, GatewayObserver};

pub(super) struct GatewayHooks {
    observer: GatewayObserver,
    started: BTreeSet<u64>,
}

impl GatewayHooks {
    pub fn new(observer: GatewayObserver) -> Self {
        Self {
            observer,
            started: BTreeSet::new(),
        }
    }

    pub fn dispatch_ready(&mut self, peer: &Peer, task: &TaskContext<'_>) {
        while !task.is_cancelled() {
            let Ok(event) = self.observer.receive.try_recv() else {
                break;
            };
            let result = match event {
                GatewayEvent::Started(gateway) if !gateway.is_draining() => {
                    self.started.insert(gateway.id);
                    peer.request_cancellable(
                        "hook.gateway_start",
                        json!({"id": gateway.id.to_string(), "port": gateway.port}),
                        || task.is_cancelled() || gateway.is_draining(),
                        |_, _| Err("Gateway observer cannot call host services".into()),
                    )
                }
                GatewayEvent::Draining(id) if self.started.contains(&id) => peer.request(
                    "hook.gateway_drain",
                    json!({"id": id.to_string()}),
                    || false,
                    |_, _| Err("Gateway observer cannot call host services".into()),
                ),
                GatewayEvent::Stopped { id, reason } if self.started.remove(&id) => {
                    Self::stop(peer, id, &reason);
                    continue;
                }
                _ => continue,
            };
            if let Err(error) = result {
                eprintln!("Gateway lifecycle observer failed: {error}");
            }
        }
    }

    pub fn retire(self, peer: &Peer) {
        for id in self.started {
            Self::stop(peer, id, "plugin replacement");
        }
    }

    fn stop(peer: &Peer, id: u64, reason: &str) {
        if let Err(error) = peer.request(
            "hook.gateway_stop",
            json!({"id": id.to_string(), "reason": reason}),
            || false,
            |_, _| Err("Gateway observer cannot call host services".into()),
        ) {
            eprintln!("Gateway stop observer failed: {error}");
        }
    }
}
