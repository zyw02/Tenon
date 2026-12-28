use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InstanceId(String);

impl InstanceId {
    /// An opaque locator, never an authorization or network address.
    #[doc(hidden)]
    pub fn from_host(value: String) -> Self {
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub instance: InstanceId,
    pub draining: bool,
    pub running: usize,
    pub queued: usize,
    pub available: usize,
    /// Cumulative service-queue handoffs. Zero for older providers.
    #[serde(default)]
    pub queue_handoffs: u64,
    /// Cumulative wait for those handoffs, measured on the provider.
    #[serde(default)]
    pub queue_wait_us: u64,
    /// Longest completed wait for this provider, not a recent percentile.
    #[serde(default)]
    pub peak_queue_wait_us: u64,
}

impl Candidate {
    /// Average wait of newly granted queued calls between observations.
    /// Missing, reset or saturated counters cannot establish a fresh sample.
    pub fn mean_queue_wait_since(&self, earlier: &Self) -> Option<std::time::Duration> {
        if self.instance != earlier.instance
            || self.queue_wait_us == u64::MAX
            || self.queue_handoffs == u64::MAX
        {
            return None;
        }
        let count = self.queue_handoffs.checked_sub(earlier.queue_handoffs)?;
        let elapsed = self.queue_wait_us.checked_sub(earlier.queue_wait_us)?;
        Some(std::time::Duration::from_micros(
            elapsed.checked_div(count)?,
        ))
    }
}

/// Full observation of one authorized pool. An empty view is valid.
/// Revisions change on membership, drain or probe-status changes within
/// one discovery service activation. Compare
/// instance IDs across nodes, never revision numbers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: u64,
    pub candidates: Vec<Candidate>,
    /// Granted, connected endpoints whose probes did not answer. A missing
    /// response cannot establish that the instance has been withdrawn.
    #[serde(default)]
    pub unconfirmed: usize,
    /// Missing on snapshots from older SDKs or custom discovery services.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<SnapshotObservation>,
}

/// How well one read covered the authorized pool. These counts describe
/// configured imports, not global topology or confirmed instances.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotCoverage {
    /// Authorized peers whose connection or initial catalog is not ready.
    pub connecting: usize,
    /// Sent probes which produced no usable response.
    pub unanswered: usize,
    /// Eligible endpoints left unprobed under their current grant.
    pub deferred: usize,
}

impl SnapshotCoverage {
    pub fn complete(&self) -> bool {
        self.connecting == 0 && self.unanswered == 0 && self.deferred == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotObservation {
    // Together with Snapshot::revision, identifies a cursor in one local
    // router activation. This is neither a locator nor an authorization.
    origin: String,
    pub coverage: SnapshotCoverage,
    /// The watch started behind this view or supplied a foreign cursor.
    /// The returned candidates are always a full read, including on resync.
    #[serde(default)]
    pub resynced: bool,
}

impl SnapshotObservation {
    #[doc(hidden)]
    pub fn from_host(origin: &str, coverage: SnapshotCoverage) -> Self {
        Self {
            origin: origin.to_owned(),
            coverage,
            resynced: false,
        }
    }
}

impl Snapshot {
    /// Whether every endpoint in the authorized sample was accounted for.
    /// Legacy views without coverage cannot establish this.
    pub fn complete(&self) -> bool {
        self.unconfirmed == 0
            && self
                .observation
                .as_ref()
                .is_some_and(|details| details.coverage.complete())
    }

    /// A cursor is valid only in the original router activation and revision.
    pub fn same_cursor(&self, other: &Self) -> bool {
        self.revision == other.revision
            && self
                .observation
                .as_ref()
                .zip(other.observation.as_ref())
                .is_some_and(|(a, b)| a.origin == b.origin)
    }

    /// Draining instances remain visible until withdrawn.
    pub fn accepting(&self) -> impl Iterator<Item = &Candidate> {
        self.candidates
            .iter()
            .filter(|candidate| !candidate.draining)
    }

    /// Load counters are observations, not membership changes.
    pub fn same_members(&self, other: &Self) -> bool {
        self.unconfirmed == other.unconfirmed
            && self
                .observation
                .as_ref()
                .zip(other.observation.as_ref())
                .is_none_or(|(a, b)| a.coverage == b.coverage)
            && self.candidates.len() == other.candidates.len()
            && self
                .candidates
                .iter()
                .zip(&other.candidates)
                .all(|(a, b)| a.instance == b.instance && a.draining == b.draining)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteError {
    Denied,
    Unsupported,
    Unavailable,
    Draining,
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "routing: {self:?}")
    }
}
impl std::error::Error for RouteError {}

/// A node observed by a source plugin. The deployment validates identity,
/// credentials and pool grants independently of these untrusted hints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRecord {
    pub id: String,
    pub incarnation: String,
    pub address: Option<String>,
    pub draining: bool,
}

impl NodeRecord {
    pub fn new(id: impl Into<String>, incarnation: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            incarnation: incarnation.into(),
            address: None,
            draining: false,
        }
    }
}

/// Full replacement, including withdrawals. Positive revisions are local
/// to this source activation, independent of transport or API-server versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSnapshot {
    pub revision: u64,
    pub nodes: Vec<NodeRecord>,
}

/// Machine-readable classifications for one completed call. These are
/// observations, not a policy for retrying side effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureKind {
    Route(RouteError),
    Affinity(crate::affinity_values::AffinityError),
    Busy,
    QueueFull,
    DeadlineExceeded,
    Cancelled,
    /// An authenticated peer explicitly declined before dispatch.
    NotStarted,
    /// Delivery may have happened. Reconcile before issuing another write.
    OutcomeUnknown,
    /// An unclassified error conveys no guarantee about execution.
    Other,
}

/// An owned failure. Neither a plugin error string nor a remote message
/// is interpreted as a discriminant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
}

/// Evidence about the execution of a failed invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecutionCertainty {
    ConfirmedNotStarted,
    Unknown,
}

/// Why an invocation returned a failure, independently of whether it ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TerminationReason {
    DeadlineExceeded,
    Cancelled,
    Overloaded,
    Rejected,
    /// The compatibility classification did not retain a specific reason.
    Unspecified,
}

impl Failure {
    /// A local interruption, adapter error or missing receipt does not
    /// establish that the service body was never entered.
    pub fn execution(&self) -> ExecutionCertainty {
        match self.kind {
            FailureKind::NotStarted => ExecutionCertainty::ConfirmedNotStarted,
            _ => ExecutionCertainty::Unknown,
        }
    }

    /// A reason describes the end of the wait. A timeout or cancellation
    /// may coexist with an unknown execution outcome.
    pub fn termination(&self) -> TerminationReason {
        match self.kind {
            FailureKind::DeadlineExceeded => TerminationReason::DeadlineExceeded,
            FailureKind::Cancelled => TerminationReason::Cancelled,
            FailureKind::Busy | FailureKind::QueueFull => TerminationReason::Overloaded,
            FailureKind::NotStarted => TerminationReason::Rejected,
            _ => TerminationReason::Unspecified,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            kind: FailureKind::Other,
            message,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        failure.message
    }
}

pub type Classified<T> = std::result::Result<T, Failure>;

#[cfg(test)]
#[test]
fn waiting_reason_does_not_supply_execution_evidence() {
    for (kind, termination, execution) in [
        (
            FailureKind::DeadlineExceeded,
            TerminationReason::DeadlineExceeded,
            ExecutionCertainty::Unknown,
        ),
        (
            FailureKind::Cancelled,
            TerminationReason::Cancelled,
            ExecutionCertainty::Unknown,
        ),
        (
            FailureKind::OutcomeUnknown,
            TerminationReason::Unspecified,
            ExecutionCertainty::Unknown,
        ),
        (
            FailureKind::NotStarted,
            TerminationReason::Rejected,
            ExecutionCertainty::ConfirmedNotStarted,
        ),
        (
            FailureKind::Other,
            TerminationReason::Unspecified,
            ExecutionCertainty::Unknown,
        ),
    ] {
        let failure = Failure {
            kind,
            message: "not started".into(),
        };
        assert_eq!(failure.termination(), termination);
        assert_eq!(failure.execution(), execution);
    }
}
