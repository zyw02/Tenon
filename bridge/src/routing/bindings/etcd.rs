//! Linearizable etcd v3 binding transactions. Keys and their per-activation
//! inventories are mutated in one commit. An operator provisions the guard;
//! the Bridge never initializes an empty namespace after storage loss.
use super::transport::{Client, Config};
use crate::{Result, valid};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use plugin_sdk::{
    affinity::{Binding, BindingKey, BindingState, HandoffResult, HandoffStep, Retirement},
    routing::InstanceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Instant;

const AUTHORITY: &[u8] = b"bridge-bindings-v1";
const INVALID: &str = "invalid etcd transaction reply";
const INCONSISTENT: &str = "inconsistent binding inventory";

pub(super) struct Etcd<'a> {
    config: &'a Config,
    client: Client,
    deadline: Instant,
    cancelled: &'a dyn Fn() -> bool,
}

// Keep the seal and all counts together. Even a zero count persists so a
// retired instance can never acquire a new binding after the last release.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    sealed: bool,
    counts: Retirement,
}

impl Inventory {
    fn adjust(&mut self, state: &BindingState, delta: i64) -> Result<()> {
        let (owner, count) = match state {
            BindingState::Active(b) => (&b.instance, &mut self.counts.active),
            BindingState::Draining(b) => (&b.instance, &mut self.counts.draining),
            BindingState::Ready(b) => (&b.instance, &mut self.counts.ready),
            BindingState::Closed | BindingState::Vacant => return Ok(()),
        };
        if owner != &self.counts.instance {
            return Err(INCONSISTENT.into());
        }
        *count = count.checked_add_signed(delta).ok_or(INCONSISTENT)?;
        Ok(())
    }
}

// Retain the wire key and exact revision from a single read transaction.
// In etcd a missing key compares equal to mod_revision zero.
struct Record {
    key: String,
    revision: i64,
    data: Option<Vec<u8>>,
}

impl Record {
    fn parse(key: String, reply: &Value, at: i64) -> Result<Self> {
        let range = &reply["response_range"];
        if revision(&range["header"]["revision"])? != at
            || range.get("more").is_some_and(|v| v != false)
        {
            return Err(INVALID.into());
        }
        let rows = match range.get("kvs") {
            None => &[][..],
            Some(Value::Array(rows)) => rows,
            _ => return Err(INVALID.into()),
        };
        let count = range.get("count");
        let (version, data) = match rows {
            [] if count.is_none_or(|c| c == "0") => (0, None),
            [row] if count.is_some_and(|c| c == "1") && row["key"] == key => {
                let version = revision(&row["mod_revision"])?;
                if version > at || row.get("lease").is_some_and(|l| l != "0") {
                    return Err(INVALID.into());
                }
                (
                    version,
                    Some(STANDARD.decode(row["value"].as_str().ok_or(INVALID)?)?),
                )
            }
            _ => return Err(INVALID.into()),
        };
        Ok(Self {
            key,
            revision: version,
            data,
        })
    }

    fn state(&self, key: &BindingKey) -> Result<BindingState> {
        let Some(data) = &self.data else {
            return Ok(BindingState::Vacant);
        };
        let state = serde_json::from_slice(data)?;
        match &state {
            BindingState::Active(b) | BindingState::Draining(b) | BindingState::Ready(b)
                if b.key == *key && valid(b.instance.as_str()) =>
            {
                Ok(state)
            }
            BindingState::Closed => Ok(state),
            _ => Err("invalid etcd binding record".into()),
        }
    }

    fn inventory(&self, instance: &InstanceId) -> Result<Inventory> {
        let Some(data) = &self.data else {
            return Ok(Inventory {
                sealed: false,
                counts: Retirement {
                    instance: instance.clone(),
                    active: 0,
                    draining: 0,
                    ready: 0,
                },
            });
        };
        let entry: Inventory = serde_json::from_slice(data)?;
        if entry.counts.instance != *instance {
            return Err(INCONSISTENT.into());
        }
        Ok(entry)
    }

    fn put(&self, data: &impl Serialize) -> Result<Value> {
        let value = STANDARD.encode(serde_json::to_vec(data)?);
        Ok(json!({"request_put":{"key": self.key, "value": value}}))
    }

    fn unchanged(&self) -> Value {
        json!({"key": self.key, "target":"MOD", "result":"EQUAL", "mod_revision": self.revision.to_string()})
    }
}

fn revision(v: &Value) -> Result<i64> {
    v.as_str()
        .and_then(|s| s.parse().ok())
        .filter(|i| *i > 0)
        .ok_or(INVALID.into())
}

impl<'a> Etcd<'a> {
    pub(super) fn new(
        config: &'a Config,
        deadline: Instant,
        cancelled: &'a dyn Fn() -> bool,
    ) -> Result<Self> {
        Ok(Self {
            client: Client::new(config, deadline)?,
            config,
            deadline,
            cancelled,
        })
    }

    fn binding_key(&self, key: &BindingKey) -> Result<String> {
        if !valid(&key.isolation)
            || !valid(&key.service)
            || !valid(&key.target)
            || key.key.is_empty()
            || key.key.len() > 256
            || key.key.chars().any(char::is_control)
        {
            return Err("invalid binding key".into());
        }
        // Encode the complete tuple so slashes or dots in one field cannot
        // change the namespace or collide with another field.
        let address = URL_SAFE_NO_PAD.encode(serde_json::to_vec(key)?);
        Ok(STANDARD.encode(format!("{}/keys/{address}", self.config.prefix)))
    }

    fn inventory_key(&self, id: &InstanceId) -> Result<String> {
        if !valid(id.as_str()) {
            return Err("invalid instance ID".into());
        }
        let address = URL_SAFE_NO_PAD.encode(id.as_str());
        Ok(STANDARD.encode(format!("{}/instances/{address}", self.config.prefix)))
    }

    fn txn(&self, mut compare: Vec<Value>, success: Vec<Value>) -> Result<Option<Vec<Record>>> {
        if (self.cancelled)() || Instant::now() >= self.deadline {
            return Err("binding transaction cancelled or expired".into());
        }
        let reading = compare.is_empty();
        let guard = STANDARD.encode(format!("{}/authority", self.config.prefix));
        compare.push(json!({"key":guard, "target":"VALUE", "result":"EQUAL", "value":STANDARD.encode(AUTHORITY)}));
        let body = json!({"compare":compare, "success":success, "failure":[{"request_range":{"key":guard}}]});
        let reply = self.client.post("/v3/kv/txn", &body)?;
        if reply["header"]["cluster_id"] != self.config.cluster_id || reply.get("error").is_some() {
            return Err("unexpected etcd cluster or error reply".into());
        }
        let at = revision(&reply["header"]["revision"])?;
        let replies = reply["responses"].as_array().ok_or(INVALID)?;
        // grpc-gateway omits a false protobuf boolean. A genuine CAS miss
        // must return the expected guard from our failure branch.
        match reply.get("succeeded") {
            Some(Value::Bool(true)) if replies.len() == success.len() => (),
            None | Some(Value::Bool(false)) if !reading && replies.len() == 1 => {
                let witness = Record::parse(guard, &replies[0], at)?;
                return if witness.data.as_deref() == Some(AUTHORITY) {
                    Ok(None)
                } else {
                    Err("missing binding authority".into())
                };
            }
            _ => return Err(INVALID.into()),
        }
        let mut records = Vec::new();
        for (request, response) in success.iter().zip(replies) {
            if reading {
                let key = request["request_range"]["key"].as_str().ok_or(INVALID)?;
                records.push(Record::parse(key.to_owned(), response, at)?);
            } else if revision(&response["response_put"]["header"]["revision"])? != at {
                return Err(INVALID.into());
            }
        }
        Ok(Some(records))
    }

    fn read(&self, keys: &[String]) -> Result<Vec<Record>> {
        let reads = keys
            .iter()
            .map(|key| json!({"request_range":{"key":key}}))
            .collect();
        self.txn(Vec::new(), reads)?
            .ok_or("binding read rejected".into())
    }

    // Only retry a confirmed failed compare. A lost write response returns
    // an error immediately so the caller can reconcile the durable state.
    fn update<T>(
        &self,
        keys: &[String],
        change: impl Fn(&[Record]) -> Result<(T, Vec<Value>)>,
    ) -> Result<T> {
        for _ in 0..16 {
            let snapshot = self.read(keys)?;
            let (outcome, writes) = change(&snapshot)?;
            if writes.is_empty()
                || self
                    .txn(snapshot.iter().map(Record::unchanged).collect(), writes)?
                    .is_some()
            {
                return Ok(outcome);
            }
        }
        Err("too much contention on binding storage".into())
    }

    pub(super) fn lookup(&self, key: BindingKey) -> Result<BindingState> {
        self.read(&[self.binding_key(&key)?])?[0].state(&key)
    }

    pub(super) fn claim(&self, key: BindingKey, instance: InstanceId) -> Result<BindingState> {
        let keys = [self.binding_key(&key)?, self.inventory_key(&instance)?];
        self.update(&keys, |rows| {
            let current = rows[0].state(&key)?;
            let mut inventory = rows[1].inventory(&instance)?;
            if current != BindingState::Vacant || inventory.sealed {
                return Ok((current, vec![]));
            }
            let next = BindingState::Active(Binding {
                key: key.clone(),
                instance: instance.clone(),
                generation: std::num::NonZeroU64::MIN,
            });
            inventory.adjust(&next, 1)?;
            let writes = vec![rows[0].put(&next)?, rows[1].put(&inventory)?];
            Ok((next, writes))
        })
    }

    pub(super) fn close(&self, expected: Binding) -> Result<bool> {
        let keys = [
            self.binding_key(&expected.key)?,
            self.inventory_key(&expected.instance)?,
        ];
        self.update(&keys, |rows| {
            let current = rows[0].state(&expected.key)?;
            if current != BindingState::Active(expected.clone()) {
                return Ok((false, vec![]));
            }
            let mut inventory = rows[1].inventory(&expected.instance)?;
            inventory.adjust(&current, -1)?;
            Ok((
                true,
                vec![
                    rows[0].put(&BindingState::Closed)?,
                    rows[1].put(&inventory)?,
                ],
            ))
        })
    }

    pub(super) fn advance(&self, expected: Binding, step: HandoffStep) -> Result<HandoffResult> {
        let mut keys = vec![
            self.binding_key(&expected.key)?,
            self.inventory_key(&expected.instance)?,
        ];
        let other = match &step {
            HandoffStep::Activate(id) if *id != expected.instance => {
                keys.push(self.inventory_key(id)?);
                Some(id)
            }
            _ => None,
        };
        self.update(&keys, |rows| {
            let current = rows[0].state(&expected.key)?;
            let mut old = rows[1].inventory(&expected.instance)?;
            let mut new = other.map(|id| rows[2].inventory(id)).transpose()?;
            let sealed = new.as_ref().unwrap_or(&old).sealed;
            let result = current.advance(&expected, &step, sealed);
            let Ok(next) = &result else {
                return Ok((result, vec![]));
            };
            if next == &current {
                return Ok((result, vec![]));
            }
            old.adjust(&current, -1)?;
            new.as_mut().unwrap_or(&mut old).adjust(next, 1)?;
            let mut writes = vec![rows[0].put(next)?, rows[1].put(&old)?];
            if let Some(new) = new {
                writes.push(rows[2].put(&new)?);
            }
            Ok((result, writes))
        })
    }

    pub(super) fn seal(&self, instance: InstanceId) -> Result<Retirement> {
        self.update(&[self.inventory_key(&instance)?], |rows| {
            let mut inventory = rows[0].inventory(&instance)?;
            let mut writes = Vec::new();
            if !inventory.sealed {
                inventory.sealed = true;
                writes.push(rows[0].put(&inventory)?);
            }
            Ok((inventory.counts, writes))
        })
    }
}
