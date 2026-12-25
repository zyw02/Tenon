use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use serde::Deserialize;
use serde_json::Value;

use crate::{InteropError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReferenceKey {
    pub owner: String,
    pub owner_epoch: u64,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Reference {
    pub kind: ReferenceKind,
    pub owner: String,
    #[serde(rename = "ownerEpoch")]
    pub owner_epoch: u64,
    pub token: String,
    #[serde(default)]
    pub sync: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    Callback,
    Handle,
    Promise,
    Signal,
}

impl Reference {
    pub fn key(&self) -> ReferenceKey {
        ReferenceKey {
            owner: self.owner.clone(),
            owner_epoch: self.owner_epoch,
            token: self.token.clone(),
        }
    }
}

struct GrantRecord {
    kind: ReferenceKind,
    sync: bool,
    grantees: HashSet<String>,
    releasing: bool,
}

impl GrantRecord {
    fn new(reference: &Reference) -> Self {
        Self {
            kind: reference.kind,
            sync: reference.sync,
            grantees: HashSet::new(),
            releasing: false,
        }
    }

    fn matches(&self, reference: &Reference) -> bool {
        self.kind == reference.kind && self.sync == reference.sync
    }
}

#[derive(Default)]
struct ReferenceState {
    grants: HashMap<ReferenceKey, GrantRecord>,
    retired: HashSet<ReferenceKey>,
}

#[derive(Default)]
pub struct ReferenceGrants {
    state: Mutex<ReferenceState>,
}

impl ReferenceGrants {
    fn grant(&self, reference: &Reference, grantee: &str) -> Result<()> {
        let mut state = self.state.lock().expect("reference grants poisoned");
        let key = reference.key();
        if state.retired.contains(&key) {
            return Err(InteropError::permission("reference was destroyed"));
        }
        if state
            .grants
            .get(&key)
            .is_some_and(|record| !record.matches(reference))
        {
            return Err(InteropError::permission(
                "reference identity was re-used with different metadata",
            ));
        }
        if state
            .grants
            .get(&key)
            .is_some_and(|record| record.releasing)
        {
            return Err(InteropError::permission(
                "reference is being released and cannot be exported again",
            ));
        }
        state
            .grants
            .entry(key)
            .or_insert_with(|| GrantRecord::new(reference))
            .grantees
            .insert(grantee.into());
        Ok(())
    }

    pub fn contains(&self, reference: &Reference, grantee: &str) -> bool {
        let state = self.state.lock().expect("reference grants poisoned");
        !state.retired.contains(&reference.key())
            && state.grants.get(&reference.key()).is_some_and(|record| {
                record.matches(reference) && record.grantees.contains(grantee)
            })
    }

    /// Authorize every tag in a routed payload. Only a fresh export from its
    /// owner, or a granted return to its owner, is representable in M0.
    pub fn authorize_payload<F>(
        &self,
        value: &Value,
        sender: &str,
        receiver: &str,
        current_epoch: &F,
    ) -> Result<()>
    where
        F: Fn(&str) -> Option<u64>,
    {
        match value {
            Value::Array(values) => {
                for value in values {
                    self.authorize_payload(value, sender, receiver, current_epoch)?;
                }
            }
            Value::Object(fields) => {
                if let Some(tag) = fields.get("$aiosRef") {
                    let reference: Reference =
                        serde_json::from_value(tag.clone()).map_err(|_| {
                            InteropError::permission("malformed or reserved reference tag")
                        })?;
                    self.authorize_reference(&reference, sender, receiver, current_epoch)?;
                }
                for value in fields.values() {
                    self.authorize_payload(value, sender, receiver, current_epoch)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn authorize_reference<F>(
        &self,
        reference: &Reference,
        sender: &str,
        receiver: &str,
        current_epoch: &F,
    ) -> Result<()>
    where
        F: Fn(&str) -> Option<u64>,
    {
        if reference.owner_epoch == 0 || reference.token.is_empty() {
            return Err(InteropError::permission("invalid reference identity"));
        }
        if current_epoch(&reference.owner) != Some(reference.owner_epoch) {
            return Err(InteropError::new(
                "binding_retired",
                "reference owner epoch is no longer live",
            ));
        }
        if sender == reference.owner {
            return self.grant(reference, receiver);
        }
        if receiver == reference.owner && self.contains(reference, sender) {
            return Ok(());
        }
        Err(InteropError::permission(
            "reference export requires ownership or an existing return grant",
        ))
    }

    pub fn authorize_invoke<F>(
        &self,
        reference: &Reference,
        consumer: &str,
        current_epoch: &F,
    ) -> Result<()>
    where
        F: Fn(&str) -> Option<u64>,
    {
        if current_epoch(&reference.owner) != Some(reference.owner_epoch) {
            return Err(InteropError::new(
                "binding_retired",
                "reference owner epoch is no longer live",
            ));
        }
        if consumer == reference.owner || self.contains(reference, consumer) {
            Ok(())
        } else {
            Err(InteropError::permission(
                "reference was not granted to caller or its metadata was forged",
            ))
        }
    }

    pub fn grantees(&self, reference: &Reference) -> Vec<String> {
        let mut grantees: Vec<_> = self
            .state
            .lock()
            .expect("reference grants poisoned")
            .grants
            .get(&reference.key())
            .map(|record| record.grantees.iter().cloned().collect())
            .unwrap_or_default();
        grantees.sort();
        grantees
    }

    /// Return whether another grantee still needs the owner's local object.
    pub fn release(&self, reference: &Reference, caller: &str) -> bool {
        let mut state = self.state.lock().expect("reference grants poisoned");
        if let Some(record) = state.grants.get_mut(&reference.key()) {
            if caller == reference.owner {
                record.grantees.clear();
            } else {
                record.grantees.remove(caller);
            }
            record.releasing = record.grantees.is_empty();
            return !record.grantees.is_empty();
        }
        false
    }

    /// Atomically retire the tag and remove its grant. Both changes share one
    /// lock, so a concurrent grant cannot pass between them.
    pub fn complete_release(&self, reference: &Reference) {
        let mut state = self.state.lock().expect("reference grants poisoned");
        state.retired.insert(reference.key());
        state.grants.remove(&reference.key());
    }

    /// Reopen a release only when the owner definitely did not execute it.
    pub fn cancel_release(&self, reference: &Reference) {
        if let Some(record) = self
            .state
            .lock()
            .expect("reference grants poisoned")
            .grants
            .get_mut(&reference.key())
        {
            record.releasing = false;
        }
    }

    pub fn revoke_worker(&self, worker: &str) {
        let mut state = self.state.lock().expect("reference grants poisoned");
        state.grants.retain(|key, record| {
            record.grantees.remove(worker);
            key.owner != worker && !record.grantees.is_empty()
        });
        state.retired.retain(|key| key.owner != worker);
    }
}

pub fn reference_from_value(value: &Value) -> Result<Reference> {
    // `reference` control fields carry the tag directly; values nested in
    // business arguments use the explicit $aiosRef wrapper.
    let tag = value.get("$aiosRef").unwrap_or(value);
    serde_json::from_value(tag.clone())
        .map_err(|_| InteropError::invalid("expected a reference tag"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn control_tags_accept_direct_and_wrapped_forms() {
        let direct = json!({
            "kind": "callback",
            "owner": "a",
            "ownerEpoch": 1,
            "token": "tool-1",
            "sync": false,
        });
        let wrapped = json!({ "$aiosRef": direct });
        assert_eq!(
            reference_from_value(&direct).unwrap(),
            reference_from_value(&wrapped).unwrap()
        );
    }

    #[test]
    fn completed_release_cannot_be_granted_again() {
        let reference: Reference = serde_json::from_value(json!({
            "kind": "callback",
            "owner": "a",
            "ownerEpoch": 1,
            "token": "tool-1",
            "sync": false,
        }))
        .unwrap();
        let grants = ReferenceGrants::default();
        grants.grant(&reference, "b").unwrap();
        assert!(!grants.release(&reference, "b"));
        grants.complete_release(&reference);
        assert!(grants.grant(&reference, "c").is_err());
        assert!(!grants.contains(&reference, "b"));
    }
}
