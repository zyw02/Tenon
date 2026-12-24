//! Optional S3 JSON codec for hosts and bridges. Local service dispatch never
//! serializes a message. Valid syntax does not establish the sender's identity.
use crate::{Contract, Result};
use serde::{Deserialize, Serialize};
pub use serde_json::Value;

pub const PROTOCOL_VERSION: &str = "0.1";
const SAFE: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub protocol_version: String,
    pub source: String,
    pub scope_id: String,
    pub revision: u64,
    pub version: String,
    #[serde(flatten)]
    pub body: Body,
}

/// One validated incoming frame, including its unmodified transport charge.
///
/// A multiplexer can inspect the message before moving the whole frame into
/// an endpoint. Only the decoder can construct this value. Re-encoding a
/// parsed envelope could otherwise undercount whitespace and escaped fields.
#[derive(Debug)]
pub struct ReceivedEnvelope {
    // Keep a multiplexer task small while the frame is in transit. The
    // endpoint consumes this box before the first wait on a provider.
    message: Box<Envelope>,
    wire_len: usize,
}

impl ReceivedEnvelope {
    /// The transport must bound the size of a frame before decoding it.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            message: Box::new(Envelope::decode(bytes)?),
            wire_len: bytes.len(),
        })
    }

    pub fn message(&self) -> &Envelope {
        &self.message
    }

    pub fn wire_len(&self) -> usize {
        self.wire_len
    }

    pub fn into_message(self) -> Envelope {
        *self.message
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Body {
    Request {
        request_id: String,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        parent_request_id: Option<String>,
        key: String,
        method: String,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        name: Option<String>,
        /// Unix UTC milliseconds.
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        deadline: Option<u64>,
        payload: Value,
    },
    Response(Outcome),
    Cancel {
        request_id: String,
    },
    Event {
        topic: String,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        sequence: Option<u64>,
        payload: Value,
    },
    Hook {
        request_id: String,
        hook: String,
        phase: String,
        payload: Value,
    },
    Lifecycle {
        change: String,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        payload: Option<Value>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Outcome {
    Ok { request_id: String, payload: Value },
    Error { request_id: String, error: Failure },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub code: String,
    pub message: String,
    pub stage: Stage,
    // An unknown execution outcome is an explicit null, never "not started".
    #[serde(deserialize_with = "started")]
    pub started: Option<bool>,
}
// An omitted field and an explicit JSON null have different meanings.
// Optional counters and names reject null. Lifecycle payload preserves it.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}
fn started<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<bool>, D::Error> {
    Option::<bool>::deserialize(d)
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Admission,
    Queue,
    Execution,
    Cleanup,
}

fn field(s: &str) -> Result<()> {
    if s.trim().is_empty() {
        return Err("empty envelope field".into());
    }
    Ok(())
}
pub(crate) fn version(s: &str) -> Result<(u16, u16)> {
    // Canonical unsigned decimal without allocating a second string.
    let parse = |v: &str| {
        if v.len() > 5 || v.starts_with('+') || (v.len() > 1 && v.starts_with('0')) {
            return None;
        }
        v.parse::<u16>().ok()
    };
    s.split_once('.')
        .and_then(|(a, b)| parse(a).zip(parse(b)))
        .ok_or_else(|| "invalid contract version".into())
}
impl Envelope {
    /// Read one JSON message. The transport sets a bound on frame size.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let envelope: Self = serde_json::from_slice(bytes)?;
        envelope.validate()?;
        Ok(envelope)
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        Ok(serde_json::to_vec(self)?)
    }
    pub fn validate(&self) -> Result<()> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err("unsupported protocolVersion".into());
        }
        field(&self.source)?;
        field(&self.scope_id)?;
        version(&self.version)?;
        if self.revision > SAFE {
            return Err("revision exceeds JSON safe integer".into());
        }
        match &self.body {
            Body::Request {
                request_id,
                parent_request_id,
                key,
                method,
                name,
                deadline,
                ..
            } => {
                field(request_id)?;
                field(key)?;
                field(method)?;
                if let Some(x) = parent_request_id {
                    field(x)?;
                    if x == request_id {
                        return Err("request cannot be its own parent".into());
                    }
                }
                if let Some(x) = name {
                    field(x)?;
                }
                if deadline.is_some_and(|d| d > SAFE) {
                    return Err("invalid deadline".into());
                }
            }
            Body::Response(Outcome::Ok { request_id, .. }) | Body::Cancel { request_id } => {
                field(request_id)?
            }
            Body::Response(Outcome::Error { request_id, error }) => {
                field(request_id)?;
                field(&error.code)?;
                field(&error.message)?;
            }
            Body::Event {
                topic, sequence, ..
            } => {
                field(topic)?;
                if sequence.is_some_and(|n| n > SAFE) {
                    return Err("invalid sequence".into());
                }
            }
            Body::Hook {
                request_id,
                hook,
                phase,
                ..
            } => {
                field(request_id)?;
                field(hook)?;
                field(phase)?;
            }
            Body::Lifecycle { change, .. } => field(change)?,
        }
        Ok(())
    }
    /// Parsed contract version for adapters resolving type-erased metadata.
    pub fn contract_version(&self) -> Result<(u16, u16)> {
        version(&self.version)
    }
    /// Verify the method and version against a generated contract. The host
    /// remains responsible for name binding, caller grants and admission.
    pub fn check_service<S: Contract>(&self) -> Result<()> {
        self.validate()?;
        self.match_service::<S>()
    }
    pub(crate) fn match_service<S: Contract>(&self) -> Result<()> {
        let Body::Request { key, method, .. } = &self.body else {
            return Err("expected service request".into());
        };
        let (major, minor) = version(&self.version)?;
        if key != S::ID.name
            || major != S::ID.major
            || minor > S::MINOR
            || !S::METHODS.contains(&method.as_str())
        {
            return Err("unsupported service, method or version".into());
        }
        Ok(())
    }
    /// Check a one-way event. A decision or a continuation must not be
    /// silently converted to a notification at an adapter boundary.
    pub fn check_event<E: crate::Event>(&self) -> Result<()> {
        self.validate()?;
        let Body::Event {
            topic, sequence, ..
        } = &self.body
        else {
            return Err("expected event".into());
        };
        let mode = std::any::TypeId::of::<E::Mode>();
        let emit = mode == std::any::TypeId::of::<crate::events::Emit>();
        let parallel = mode == std::any::TypeId::of::<crate::events::Parallel>();
        if !(emit || parallel) || (sequence.is_some() && !emit) {
            return Err("event requires a compatible notification contract".into());
        }
        self.check_topic::<E>(topic)
    }

    /// Validate the contracted phase. A codec cannot substitute for a live
    /// continuation; transports that cannot preserve next must reject the call.
    pub fn check_hook<E: crate::Event>(&self, expected_phase: &str) -> Result<()> {
        self.validate()?;
        let Body::Hook { hook, phase, .. } = &self.body else {
            return Err("expected hook".into());
        };
        let mode = std::any::TypeId::of::<E::Mode>();
        use crate::events::{AsyncWaterfall, Bail, Serial, Waterfall};
        use std::any::TypeId;
        if phase != expected_phase
            || ![
                TypeId::of::<Bail>(),
                TypeId::of::<Serial>(),
                TypeId::of::<Waterfall>(),
                TypeId::of::<AsyncWaterfall>(),
            ]
            .contains(&mode)
        {
            return Err("unsupported hook or phase".into());
        }
        self.check_topic::<E>(hook)
    }

    fn check_topic<T: crate::Topic>(&self, name: &str) -> Result<()> {
        let (major, minor) = version(&self.version)?;
        if name != T::ID.name || major != T::ID.major || minor > T::MINOR {
            return Err("unsupported event name or version".into());
        }
        Ok(())
    }

    /// Match a cancellation against the original sender's request in the
    /// current connection. The transport must authenticate that sender first.
    pub fn check_cancel(&self, cancel: &Self) -> Result<()> {
        self.validate()?;
        cancel.validate()?;
        let expected = match &self.body {
            Body::Request { request_id, .. } | Body::Hook { request_id, .. } => request_id,
            _ => return Err("expected request or hook".into()),
        };
        let Body::Cancel { request_id } = &cancel.body else {
            return Err("expected cancellation".into());
        };
        if request_id != expected
            || cancel.version != self.version
            || cancel.scope_id != self.scope_id
            || cancel.source != self.source
            || cancel.revision != self.revision
        {
            return Err("unmatched cancellation".into());
        }
        Ok(())
    }

    /// Check correlation inside a connection whose peer was authenticated by
    /// the host. Revisions and source ids belong to their respective senders.
    pub fn check_response(&self, reply: &Self) -> Result<()> {
        self.validate()?;
        reply.validate()?;
        let expected = match &self.body {
            Body::Request { request_id, .. } | Body::Hook { request_id, .. } => request_id,
            _ => return Err("expected request or hook".into()),
        };
        let Body::Response(Outcome::Ok { request_id, .. } | Outcome::Error { request_id, .. }) =
            &reply.body
        else {
            return Err("expected response".into());
        };
        if expected != request_id || self.version != reply.version {
            return Err("unmatched response".into());
        }
        Ok(())
    }
}
