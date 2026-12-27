use crate::routing_values::InstanceId;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Principal {
    pub issuer: String,
    pub subject: String,
    pub isolation: String,
    /// Unix seconds. The issuing plugin supplies the authenticated expiry.
    pub expires_at: u64,
}

impl Principal {
    #[doc(hidden)]
    pub fn valid_at(&self, now: u64) -> bool {
        bounded(&self.issuer, 128)
            && bounded(&self.subject, 256)
            && bounded(&self.isolation, 128)
            && self.expires_at > now
    }
}

pub(crate) fn bounded(value: &str, bound: usize) -> bool {
    !value.is_empty() && value.len() <= bound && !value.chars().any(char::is_control)
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingKey {
    pub isolation: String,
    /// Canonical service address, including its major version and logical name.
    pub service: String,
    /// Stable deployment target shared by all entry replicas.
    pub target: String,
    pub key: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub key: BindingKey,
    pub instance: InstanceId,
    pub generation: NonZeroU64,
}

/// Errors distinguish confirmed absence from a failed authority query.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AffinityError {
    Denied,
    Unsupported,
    Unavailable,
    Stale,
    Closed,
    /// The key exists but neither the previous nor a new owner may enter.
    InTransition,
    /// The generation cannot advance without wrapping.
    Exhausted,
    /// The directory has durably stopped assigning work to this activation.
    Retired,
}
impl std::fmt::Display for AffinityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "affinity: {self:?}")
    }
}
impl std::error::Error for AffinityError {}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BindingState {
    Vacant,
    Active(Binding),
    Closed,
    /// Further admissions are fenced. Earlier invocations may still run.
    Draining(Binding),
    /// The original activation confirmed quiescence for this exact binding.
    Ready(Binding),
}

/// Private directory operations. Only the original gateway may attest
/// quiescence. Only the selected destination may activate itself.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum HandoffStep {
    Freeze,
    Quiesce,
    Activate(InstanceId),
}

/// Keep definite refusals inside the wire reply. Losing the outer RPC
/// result can never be interpreted as a failed compare-and-set.
pub type HandoffResult = std::result::Result<BindingState, AffinityError>;

/// An explicit recovery request to the configured binding authority. The
/// evidence is an opaque reference, never a checkpoint or a permission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryRequest {
    pub authority: String,
    pub expected: Binding,
    pub destination: InstanceId,
    pub evidence: String,
}

pub type RecoveryResult = std::result::Result<Binding, AffinityError>;

impl RecoveryRequest {
    #[doc(hidden)]
    pub fn valid(&self) -> bool {
        bounded(&self.authority, 128)
            && bounded(self.expected.instance.as_str(), 192)
            && bounded(self.destination.as_str(), 192)
            && bounded(&self.evidence, 512)
            && self.destination != self.expected.instance
    }
}

impl Binding {
    pub fn successor(&self, instance: InstanceId) -> std::result::Result<Self, AffinityError> {
        let generation = crate::affinity_rules::successor(self.generation.get())
            .and_then(NonZeroU64::new)
            .ok_or(AffinityError::Exhausted)?;
        Ok(Self {
            key: self.key.clone(),
            instance,
            generation,
        })
    }
}

impl BindingState {
    /// Compute a successor only after the authority has checked checkpoint,
    /// old-write fence and its own continuity for this exact request. Read
    /// the state and the destination seal, and persist `Active(successor)`,
    /// in the same transaction as all other ownership changes.
    pub fn recover(&self, request: &RecoveryRequest, destination_sealed: bool) -> RecoveryResult {
        if !request.valid() {
            return Err(AffinityError::Denied);
        }
        match self {
            Self::Active(current) | Self::Draining(current) if current == &request.expected => {
                if destination_sealed {
                    return Err(AffinityError::Retired);
                }
                current.successor(request.destination.clone())
            }
            Self::Closed => Err(AffinityError::Closed),
            _ => Err(AffinityError::Stale),
        }
    }

    /// A directory plugin applies this rule inside the *same* transaction
    /// as lookup, claim, close and seal. `retired` tests the destination of
    /// Activate. There is no automatic redirect or exclusive-owner timeout.
    pub fn advance(&self, expected: &Binding, step: &HandoffStep, retired: bool) -> HandoffResult {
        use crate::affinity_rules::{Decision, Phase, Step, transition};
        let (phase, current) = match self {
            Self::Closed => return Err(AffinityError::Closed),
            Self::Vacant => return Err(AffinityError::Stale),
            Self::Active(b) => (Phase::Active, b),
            Self::Draining(b) => (Phase::Draining, b),
            Self::Ready(b) => (Phase::Ready, b),
        };
        let action = match step {
            HandoffStep::Freeze => Step::Freeze,
            HandoffStep::Quiesce => Step::Quiesce,
            HandoffStep::Activate(_) => Step::Activate,
        };
        let decision = transition(
            phase,
            action,
            current.key == expected.key,
            current.instance == expected.instance,
            current.generation.get(),
            expected.generation.get(),
            retired,
        );
        match decision {
            Decision::Draining => Ok(Self::Draining(current.clone())),
            Decision::Ready => Ok(Self::Ready(current.clone())),
            Decision::Activate => {
                let HandoffStep::Activate(id) = step else {
                    return Err(AffinityError::Stale);
                };
                Ok(Self::Active(current.successor(id.clone())?))
            }
            Decision::Exhausted => Err(AffinityError::Exhausted),
            Decision::Retired => Err(AffinityError::Retired),
            Decision::Stale => Err(AffinityError::Stale),
        }
    }
}

/// An atomic inventory taken after permanently sealing one opaque
/// activation. No tenant or business keys are exposed to host operators.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retirement {
    pub instance: InstanceId,
    pub active: u64,
    pub draining: u64,
    pub ready: u64,
}
