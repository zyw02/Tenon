use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Weak};

use crate::Catalog;

#[derive(Default)]
pub(crate) struct Availability {
    usable: Option<BTreeSet<&'static str>>,
    faults: BTreeMap<&'static str, Fault>,
    changes: BTreeMap<&'static str, Arc<()>>,
    last_change: Option<Arc<()>>,
}

#[derive(PartialEq, Eq)]
enum Fault {
    Task,
    Revoked,
}

#[derive(Clone)]
pub(crate) struct AvailabilityBasis {
    // Retain change identities so loss followed by recovery cannot look unchanged.
    components: Arc<[ComponentAvailability]>,
    last_change: Option<Arc<()>>,
}

type ComponentAvailability = (&'static str, Option<Arc<()>>);

impl Availability {
    pub(crate) fn has_faults(&self) -> bool {
        !self.faults.is_empty()
    }

    pub(crate) fn faulted(&self, id: &str) -> bool {
        self.faults.contains_key(id)
    }

    pub(crate) fn revoked(&self, id: &str) -> bool {
        self.faults.get(id) == Some(&Fault::Revoked)
    }

    pub(crate) fn revoke(&mut self, id: &'static str) {
        self.faults.insert(id, Fault::Revoked);
        self.invalidate(id);
    }

    pub(crate) fn release_removed(&mut self, selected: impl Fn(&str) -> bool) {
        self.faults
            .retain(|id, fault| crate::rules::keep_hold(*fault == Fault::Revoked, selected(id)));
    }

    pub(crate) fn fail(&mut self, id: &'static str) {
        self.faults.entry(id).or_insert(Fault::Task);
        self.invalidate(id);
    }

    fn invalidate(&mut self, id: &'static str) {
        let token = Arc::new(());
        self.changes.insert(id, token.clone());
        self.last_change = Some(token);
    }

    pub(crate) fn usable(&self) -> Option<&BTreeSet<&'static str>> {
        self.usable.as_ref()
    }

    pub(crate) fn forget_components(&mut self, removed: &BTreeSet<&'static str>) {
        for id in removed {
            if !self.revoked(id) {
                self.faults.remove(id);
            }
            self.changes.remove(id);
            if let Some(usable) = &mut self.usable {
                usable.remove(id);
            }
        }
    }

    pub(crate) fn record(&mut self, usable: BTreeSet<&'static str>, catalog: &Catalog) {
        let mut changed: Vec<_> = match &self.usable {
            Some(previous) => previous.symmetric_difference(&usable).copied().collect(),
            None => catalog
                .manifests()
                .map(|manifest| manifest.id)
                .filter(|id| !usable.contains(id))
                .collect(),
        };
        // A new complete observation supersedes instance faults, even if
        // it repeats exactly the last externally reported availability.
        // A healthy component cannot restore an expired host authorization.
        self.faults.retain(|&id, fault| {
            if *fault == Fault::Revoked {
                true
            } else {
                changed.push(id);
                false
            }
        });
        if !changed.is_empty() {
            let identity = Arc::new(());
            for id in changed {
                self.changes.insert(id, identity.clone());
            }
            self.last_change = Some(identity);
        }
        self.usable = Some(usable);
    }

    pub(crate) fn capture(&self, components: &[&'static str]) -> AvailabilityBasis {
        AvailabilityBasis {
            components: components
                .iter()
                .map(|&id| (id, self.changes.get(id).cloned()))
                .collect(),
            last_change: self.last_change.clone(),
        }
    }

    pub(crate) fn changed_component(&self, basis: &AvailabilityBasis) -> Option<&'static str> {
        if same_change(self.last_change.as_ref(), basis.last_change.as_ref()) {
            return None;
        }
        basis.components.iter().find_map(|(id, captured)| {
            (!same_change(self.changes.get(id), captured.as_ref())).then_some(*id)
        })
    }
}

fn same_change(left: Option<&Arc<()>>, right: Option<&Arc<()>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        (None, None) => true,
        _ => false,
    }
}

/// A single-use slot for one asynchronous availability observation.
#[derive(Debug)]
#[must_use = "report the observation to apply it"]
pub struct AvailabilityObservation {
    pub(crate) scope: String,
    pub(crate) incarnation: Weak<()>,
    pub(crate) sequence: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub enum AvailabilityError {
    Reconcile(Box<crate::ReconcileError>),
    StaleScope,
    StaleObservation,
    ObservationExhausted,
    RevisionExhausted,
}

impl fmt::Display for AvailabilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reconcile(error) => write!(f, "availability recorded, assembly failed: {error}"),
            Self::StaleScope => f.write_str("the observed scope is no longer present"),
            Self::StaleObservation => f.write_str("a newer availability report already applies"),
            Self::ObservationExhausted => {
                f.write_str("the scope has no remaining observation sequence numbers")
            }
            Self::RevisionExhausted => f.write_str("the scope has no remaining revision numbers"),
        }
    }
}

impl Error for AvailabilityError {}
