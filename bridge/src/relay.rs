//! An explicitly trusted transit node need not link every application type.
//! Both halves still use SDK endpoints. A grant is bound to the advertised
//! identity, contract, method, connection generation and upstream lease.
use super::*;
use crate::{
    catalog::Inbound,
    channel::{Address, Outgoing, Wire},
    events::Bus,
    protocol::Offer,
};
use plugin_sdk::{
    Call, Ctx, ServiceFuture,
    channel::{Endpoint, Exchange, Parent, Remote},
    envelope::{Body, Envelope, Failure, Outcome, ReceivedEnvelope, Stage},
};
use serde::{Deserialize, Serialize};
use std::time::Instant;
#[cfg(feature = "references")]
pub(crate) mod grants;

#[derive(Serialize, Deserialize)]
struct RelayCall {
    peer: String,
    epoch: u64,
    lease: u64,
    version: String,
    key: String,
    name: Option<String>,
    method: String,
    payload: Value,
}
#[plugin_sdk::service(key = "bridge.relay", accessor = "bridge_relay", version = "1.0", wire)]
pub(crate) trait Transit {
    async fn forward(&self, ctx: &Ctx<'_, Call>, entry: Value) -> Result<Value>;
}
impl Transit for Bus {
    async fn forward(&self, ctx: &Ctx<'_, Call>, entry: Value) -> Result<Value> {
        let call: RelayCall = serde_json::from_value(entry)?;
        let wire = self.approved(&call.peer, call.epoch, call.lease)?;
        let next = Forward {
            link: Outgoing {
                wire: wire.clone(),
                lease: call.lease,
                methods: Arc::new(BTreeSet::from([call.method.clone()])),
            },
            key: call.key,
            method: call.method,
            name: call.name,
            version: call.version,
            #[cfg(feature = "references")]
            grants: grants::REFERENCES.try_with(Clone::clone).ok().flatten(),
        };
        #[cfg(feature = "references")]
        let release = next.grants.is_some() && next.method == "release";
        let proxy =
            Remote::<TransitService>::new(wire.local.identity()?, wire.peer.identity()?, next);
        let result = proxy.request("forward", call.payload, Some(ctx)).await;
        #[cfg(feature = "references")]
        if release && result.as_ref().is_err_and(|e| grants::retryable(&**e)) {
            // A cleanup on the preceding hop can try this exact grant again
            // even when the next hop lost or declined the release.
            return Err(plugin_sdk::channel::OutcomeUnknown.into());
        }
        result
    }
}
struct Forward {
    link: Outgoing,
    key: String,
    method: String,
    name: Option<String>,
    version: String,
    #[cfg(feature = "references")]
    grants: Option<Arc<grants::Ledger>>,
}
impl Exchange for Forward {
    fn exchange<'a>(
        &'a self,
        mut request: Envelope,
        parent: Parent<'a>,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        Box::pin(async move {
            let Body::Request {
                key,
                method,
                name,
                #[cfg(feature = "references")]
                payload,
                ..
            } = &mut request.body
            else {
                return Err("relay expected a request".into());
            };
            key.clone_from(&self.key);
            method.clone_from(&self.method);
            name.clone_from(&self.name);
            let version = std::mem::replace(&mut request.version, self.version.clone());
            #[cfg(feature = "references")]
            let observation = self
                .grants
                .as_ref()
                .map(|grants| grants.observe(self, payload))
                .transpose()?
                .flatten();
            #[cfg(feature = "references")]
            let pending = self.link.observed(request, parent, observation);
            #[cfg(not(feature = "references"))]
            let pending = self.link.exchange(request, parent);
            let mut reply = pending.await?;
            if reply.version != self.version {
                return Err("relay version mismatch".into());
            }
            reply.version = version;
            Ok(reply)
        })
    }
    fn cancel(&self, mut cancel: Envelope) {
        cancel.version.clone_from(&self.version);
        self.link.cancel(cancel);
    }
}

pub(crate) struct Granted {
    endpoint: Endpoint<TransitService>,
    offer: Offer,
    peer: String,
    epoch: u64,
    local: Address,
    #[cfg(feature = "references")]
    pub(crate) grants: Option<Arc<grants::Ledger>>,
}
impl Granted {
    pub(crate) fn bind(
        core: &assembly::Core,
        w: &Wire,
        snapshot: &kernel::RegistrySnapshot,
        offer: Offer,
        epoch: u64,
    ) -> Result<Self> {
        let peer = offer.path.last().ok_or("missing upstream")?.clone();
        let h = core
            .kernel
            .service_at::<TransitService>(snapshot)?
            .ok_or("inactive relay")?;
        let endpoint = Endpoint::bind(h, w.local.identity()?, w.peer.identity()?, &["forward"])?;
        #[cfg(feature = "references")]
        let grants = (offer.key.service == crate::references::ReferencesService::KEY
            && offer.key.major == 1)
            .then(|| {
                Arc::new(grants::Ledger::new(
                    w,
                    offer.methods.get(crate::references::REAP_RESERVATION) == Some(&1),
                ))
            });
        Ok(Self {
            endpoint,
            local: w.local.clone(),
            offer,
            peer,
            epoch,
            #[cfg(feature = "references")]
            grants,
        })
    }
}
impl Inbound for Granted {
    fn run<'a>(
        &'a self,
        input: ReceivedEnvelope,
        parent: Option<&'a Parent<'_>>,
        deadline: Instant,
    ) -> ServiceFuture<'a, Result<Envelope>> {
        Box::pin(async move {
            let bytes = input.wire_len();
            let mut message = input.into_message();
            let (major, minor) = message.contract_version()?;
            let Body::Request {
                key,
                name,
                method,
                payload,
                request_id,
                ..
            } = &mut message.body
            else {
                return Err("expected a service call".into());
            };
            let reject = |code: &str| {
                self.local.message(
                    message.version.clone(),
                    Body::Response(Outcome::Error {
                        request_id: request_id.clone(),
                        error: Failure {
                            code: code.into(),
                            message: code.into(),
                            stage: Stage::Admission,
                            started: Some(false),
                        },
                    }),
                )
            };
            let Some(&arity) = self.offer.methods.get(method) else {
                return Ok(reject("unsupported"));
            };
            if *key != self.offer.key.service
                || *name != self.offer.key.name
                || major != self.offer.key.major
                || minor > self.offer.minor
            {
                return Ok(reject("unsupported"));
            }
            if (arity == 0 && !payload.is_null())
                || (arity > 1
                    && !payload
                        .as_array()
                        .is_some_and(|a| a.len() == usize::from(arity)))
            {
                return Ok(reject("invalid_payload"));
            }
            let original = std::mem::replace(&mut message.version, "1.0".into());
            *payload = serde_json::to_value(RelayCall {
                peer: self.peer.clone(),
                epoch: self.epoch,
                lease: self.offer.lease,
                version: original.clone(),
                key: std::mem::replace(key, TransitService::KEY.into()),
                name: name.take(),
                method: std::mem::replace(method, "forward".into()),
                payload: payload.take(),
            })?;
            let options = plugin_sdk::host::CallOptions::default()
                .with_deadline(deadline)
                .at_least_bytes(bytes);
            let mapped = ReceivedEnvelope::decode(&message.encode()?)?;
            let receive = async {
                match parent {
                    Some(p) => {
                        self.endpoint
                            .receive_callback_decoded(mapped, options, p)
                            .await
                    }
                    None => self.endpoint.receive_decoded(mapped, options).await,
                }
            };
            #[cfg(feature = "references")]
            let receive = grants::REFERENCES.scope(self.grants.clone(), receive);
            let mut reply = receive.await?;
            reply.version = original;
            Ok(reply)
        })
    }
    fn cancel(&self, msg: &[u8]) -> Result<bool> {
        let mut cancel = Envelope::decode(msg)?;
        cancel.version = "1.0".into();
        self.endpoint.cancel(&cancel.encode()?)
    }
    fn shutdown(&self) {
        #[cfg(feature = "references")]
        if let Some(grants) = &self.grants {
            grants.close();
        }
        self.endpoint.shutdown();
    }
    fn current(&self) -> bool {
        self.endpoint.load().is_ok()
    }
}
