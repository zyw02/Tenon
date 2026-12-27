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
}

impl Snapshot {
    /// Draining instances remain visible until withdrawn.
    pub fn accepting(&self) -> impl Iterator<Item = &Candidate> {
        self.candidates
            .iter()
            .filter(|candidate| !candidate.draining)
    }

    /// Load counters are observations, not membership changes.
    pub fn same_members(&self, other: &Self) -> bool {
        self.unconfirmed == other.unconfirmed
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
