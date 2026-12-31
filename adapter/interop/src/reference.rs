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
    /// Monotonic owner signal state. Omitted unless a signal is aborted.
    #[serde(default)]
    pub aborted: bool,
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RetiredRangeKey {
    owner: String,
    owner_epoch: u64,
    prefix: String,
}

#[derive(Default)]
struct ReferenceState {
    grants: HashMap<ReferenceKey, GrantRecord>,
    retired: HashSet<ReferenceKey>,
    retired_ranges: HashMap<RetiredRangeKey, Vec<(u64, u64)>>,
    aborted_signals: HashSet<ReferenceKey>,
}

fn parse_reference_tag(tag: &Value) -> std::result::Result<Reference, ()> {
    let reference: Reference = serde_json::from_value(tag.clone()).map_err(|_| ())?;
    if reference.kind != ReferenceKind::Signal && tag.get("aborted").is_some() {
        return Err(());
    }
    Ok(reference)
}

fn upgrade_signal_tags(value: &mut Value, state: &ReferenceState) {
    match value {
        Value::Array(values) => {
            for value in values {
                upgrade_signal_tags(value, state);
            }
        }
        Value::Object(fields) => {
            if let Some(Value::Object(tag)) = fields.get_mut("$aiosRef")
                && tag.get("kind").and_then(Value::as_str) == Some("signal")
            {
                let key = (
                    tag.get("owner").and_then(Value::as_str),
                    tag.get("ownerEpoch").and_then(Value::as_u64),
                    tag.get("token").and_then(Value::as_str),
                );
                if let (Some(owner), Some(owner_epoch), Some(token)) = key {
                    let reference_key = ReferenceKey {
                        owner: owner.to_owned(),
                        owner_epoch,
                        token: token.to_owned(),
                    };
                    if state.aborted_signals.contains(&reference_key) {
                        tag.insert("aborted".into(), Value::Bool(true));
                    }
                }
            }
            for value in fields.values_mut() {
                upgrade_signal_tags(value, state);
            }
        }
        _ => {}
    }
}

impl ReferenceState {
    fn is_retired(&self, key: &ReferenceKey) -> bool {
        self.retired.contains(key)
            || sequential_token(key).is_some_and(|(prefix, sequence)| {
                self.retired_ranges
                    .get(&RetiredRangeKey {
                        owner: key.owner.clone(),
                        owner_epoch: key.owner_epoch,
                        prefix,
                    })
                    .is_some_and(|ranges| {
                        ranges
                            .iter()
                            .any(|(start, end)| (*start..=*end).contains(&sequence))
                    })
            })
    }

    fn retire(&mut self, key: &ReferenceKey) {
        if let Some((prefix, sequence)) = sequential_token(key) {
            let ranges = self
                .retired_ranges
                .entry(RetiredRangeKey {
                    owner: key.owner.clone(),
                    owner_epoch: key.owner_epoch,
                    prefix,
                })
                .or_default();
            let mut start = sequence;
            let mut end = sequence;
            ranges.retain(|(other_start, other_end)| {
                if other_end.saturating_add(1) < start || end.saturating_add(1) < *other_start {
                    return true;
                }
                start = start.min(*other_start);
                end = end.max(*other_end);
                false
            });
            ranges.push((start, end));
            ranges.sort_unstable();
        } else {
            self.retired.insert(key.clone());
        }
    }
}

fn sequential_token(key: &ReferenceKey) -> Option<(String, u64)> {
    let (prefix, sequence) = key.token.rsplit_once(':')?;
    if prefix.is_empty() {
        return None;
    }
    let numeric = sequence.parse::<u64>().ok()?;
    (numeric > 0 && sequence == numeric.to_string()).then(|| (prefix.to_owned(), numeric))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceStats {
    pub grants: usize,
    pub retired: usize,
    pub retired_ranges: usize,
}

#[derive(Default)]
pub struct ReferenceGrants {
    state: Mutex<ReferenceState>,
}

impl ReferenceGrants {
    pub fn stats(&self) -> ReferenceStats {
        let state = self.state.lock().expect("reference grants poisoned");
        ReferenceStats {
            grants: state.grants.len(),
            retired: state.retired.len(),
            retired_ranges: state.retired_ranges.values().map(Vec::len).sum(),
        }
    }

    fn grant(&self, reference: &Reference, grantee: &str) -> Result<()> {
        let mut state = self.state.lock().expect("reference grants poisoned");
        let key = reference.key();
        if state.is_retired(&key) {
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
        if reference.aborted {
            state.aborted_signals.insert(key.clone());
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
        !state.is_retired(&reference.key())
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
                    let reference: Reference = parse_reference_tag(tag).map_err(|_| {
                        InteropError::permission("malformed or reserved reference tag")
                    })?;
                    self.authorize_reference(&reference, sender, receiver, current_epoch)?;
                    if tag.get("kind").and_then(Value::as_str) == Some("handle")
                        && let Some(snapshot) = tag.get("snapshot").and_then(Value::as_object)
                    {
                        for entry in snapshot.values() {
                            if let Some(child_tag) = entry.get("r") {
                                let child: Reference =
                                    parse_reference_tag(child_tag).map_err(|_| {
                                        InteropError::permission("malformed snapshot reference tag")
                                    })?;
                                if !matches!(
                                    child.kind,
                                    ReferenceKind::Signal | ReferenceKind::Handle
                                ) {
                                    return Err(InteropError::permission(
                                        "unsupported snapshot reference kind",
                                    ));
                                }
                                self.authorize_reference(&child, sender, receiver, current_epoch)?;
                            }
                        }
                    }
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
        if reference.kind != ReferenceKind::Signal && reference.aborted {
            return Err(InteropError::permission("invalid reference metadata"));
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
        if reference.kind != ReferenceKind::Signal && reference.aborted {
            return Err(InteropError::permission("invalid reference metadata"));
        }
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
        let key = reference.key();
        state.retire(&key);
        state.grants.remove(&key);
        state.aborted_signals.remove(&key);
    }

    /// Record authoritative owner-side abort state even before the signal has
    /// any grantee. Callers must only invoke this for the signal owner.
    pub fn record_owner_signal_abort(&self, reference: &Reference) {
        if reference.kind != ReferenceKind::Signal {
            return;
        }
        let mut state = self.state.lock().expect("reference grants poisoned");
        let key = reference.key();
        if state.is_retired(&key) {
            return;
        }
        state.aborted_signals.insert(key);
    }

    /// Upgrade authorized signal tags to the monotonic owner-aborted state.
    pub fn upgrade_aborted_signals(&self, value: &mut Value) {
        let state = self.state.lock().expect("reference grants poisoned");
        upgrade_signal_tags(value, &state);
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
        state.retired_ranges.retain(|key, _| key.owner != worker);
        state.aborted_signals.retain(|key| key.owner != worker);
    }
}

pub fn reference_from_value(value: &Value) -> Result<Reference> {
    // `reference` control fields carry the tag directly; values nested in
    // business arguments use the explicit $aiosRef wrapper.
    let tag = value.get("$aiosRef").unwrap_or(value);
    parse_reference_tag(tag).map_err(|_| InteropError::invalid("expected a valid reference tag"))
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

    #[test]
    fn noncanonical_sequence_spellings_keep_exact_identity() {
        let grants = ReferenceGrants::default();
        let reference = |token: &str| Reference {
            kind: ReferenceKind::Signal,
            owner: "a".into(),
            owner_epoch: 1,
            token: token.into(),
            sync: false,
            aborted: false,
        };
        let canonical = reference("codec:1");
        let leading_zero = reference("codec:01");
        grants.grant(&canonical, "b").unwrap();
        grants.grant(&leading_zero, "b").unwrap();
        assert!(!grants.release(&canonical, "b"));
        grants.complete_release(&canonical);
        assert!(grants.contains(&leading_zero, "b"));
        grants.grant(&leading_zero, "c").unwrap();
        assert!(grants.release(&leading_zero, "b"));
        assert!(!grants.release(&leading_zero, "c"));
        grants.complete_release(&leading_zero);
        assert!(!grants.contains(&leading_zero, "b"));
        assert_eq!(grants.stats().retired, 1);
        assert_eq!(grants.stats().retired_ranges, 1);
    }

    #[test]
    fn sequential_tombstones_coalesce_without_reopening_old_tags() {
        let grants = ReferenceGrants::default();
        let reference = |token: &str| Reference {
            kind: ReferenceKind::Signal,
            owner: "a".into(),
            owner_epoch: 1,
            token: token.into(),
            sync: false,
            aborted: false,
        };
        for token in ["codec:1", "codec:2", "codec:4"] {
            let tag = reference(token);
            grants.grant(&tag, "b").unwrap();
            assert!(!grants.release(&tag, "b"));
            grants.complete_release(&tag);
        }
        assert_eq!(grants.stats().retired_ranges, 2);
        assert_eq!(grants.stats().retired, 0);
        for token in ["codec:1", "codec:2", "codec:4"] {
            assert!(grants.grant(&reference(token), "c").is_err());
        }
        let third = reference("codec:3");
        grants.grant(&third, "b").unwrap();
        assert!(!grants.release(&third, "b"));
        grants.complete_release(&third);
        assert_eq!(grants.stats().retired_ranges, 1);
        assert!(grants.grant(&third, "c").is_err());
        let fifth = reference("codec:5");
        grants.grant(&fifth, "c").unwrap();
        grants.revoke_worker("a");
        assert_eq!(grants.stats().grants, 0);
        assert_eq!(grants.stats().retired_ranges, 0);
    }

    #[test]
    fn aborted_metadata_is_signal_only_and_boolean() {
        let base = |kind: &str| {
            json!({
                "kind": kind,
                "owner": "a",
                "ownerEpoch": 1,
                "token": "sig-1",
                "sync": false,
            })
        };
        for kind in ["callback", "handle", "promise"] {
            for value in [json!(true), json!(false), json!("true"), json!(null)] {
                let mut tag = base(kind);
                tag["aborted"] = value;
                assert!(reference_from_value(&tag).is_err(), "{tag} must fail");
            }
        }
        for value in [json!("yes"), json!(1), json!(null)] {
            let mut tag = base("signal");
            tag["aborted"] = value;
            assert!(reference_from_value(&tag).is_err(), "{tag} must fail");
        }
        let plain = reference_from_value(&base("signal")).unwrap();
        assert!(!plain.aborted);
        let mut aborted_tag = base("signal");
        aborted_tag["aborted"] = json!(true);
        assert!(reference_from_value(&aborted_tag).unwrap().aborted);
    }

    #[test]
    fn owner_abort_state_upgrades_old_tags_until_retirement_or_revoke() {
        let grants = ReferenceGrants::default();
        let epoch = |_: &str| Some(1);
        let tag = |token: &str, aborted: Option<bool>| {
            let mut tag = json!({
                "kind": "signal",
                "owner": "a",
                "ownerEpoch": 1,
                "token": token,
                "sync": false,
            });
            if let Some(value) = aborted {
                tag["aborted"] = json!(value);
            }
            tag
        };
        let reference = reference_from_value(&tag("sig-old", None)).unwrap();
        // Pre-grant owner abort: no grant record exists yet.
        grants.record_owner_signal_abort(&reference);

        // Old payload encoded before abort still grants and upgrades on send.
        let mut old_payload =
            json!({ "options": { "signal": { "$aiosRef": tag("sig-old", None) } } });
        grants
            .authorize_payload(&old_payload, "a", "b", &epoch)
            .unwrap();
        grants.upgrade_aborted_signals(&mut old_payload);
        assert_eq!(
            old_payload["options"]["signal"]["$aiosRef"]["aborted"],
            json!(true)
        );
        // Subsequent exports carrying aborted=true keep the same identity grant.
        let mut later = json!({ "$aiosRef": tag("sig-old", Some(true)) });
        grants.authorize_payload(&later, "a", "b", &epoch).unwrap();
        grants.upgrade_aborted_signals(&mut later);
        assert_eq!(later["$aiosRef"]["aborted"], json!(true));

        // A non-owner signalAbort must not mark authoritative state.
        let other = reference_from_value(&tag("sig-other", None)).unwrap();
        grants.grant(&other, "b").unwrap();
        let mut other_payload = json!({ "$aiosRef": tag("sig-other", None) });
        grants.upgrade_aborted_signals(&mut other_payload);
        assert_eq!(other_payload["$aiosRef"].get("aborted"), None);

        // complete_release and revoke_worker clean recorded abort state.
        assert!(!grants.release(&reference, "b"));
        grants.complete_release(&reference);
        let mut after_release = json!({ "$aiosRef": tag("sig-old", None) });
        grants.upgrade_aborted_signals(&mut after_release);
        assert_eq!(after_release["$aiosRef"].get("aborted"), None);

        // A late owner signalAbort after complete_release cannot resurrect
        // aborted state for a retired key.
        grants.record_owner_signal_abort(&reference);
        let mut after_late_abort = json!({ "$aiosRef": tag("sig-old", None) });
        grants.upgrade_aborted_signals(&mut after_late_abort);
        assert_eq!(after_late_abort["$aiosRef"].get("aborted"), None);

        grants.record_owner_signal_abort(&other);
        grants.revoke_worker("a");
        let mut after_revoke = json!({ "$aiosRef": tag("sig-other", None) });
        grants.upgrade_aborted_signals(&mut after_revoke);
        assert_eq!(after_revoke["$aiosRef"].get("aborted"), None);
    }
}
