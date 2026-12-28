#![forbid(unsafe_code)]
//! Opt-in data contract, independent of the host and transport. A service opts
//! in through its parameter/result types. Never inspect ordinary JSON for tags.
//! Live references, control operations and permissions cannot be sent as data.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use std::collections::BTreeSet;

mod check;

/// All supported extension kinds. Fixed order also defines the capability mask.
pub const KINDS: [&str; 10] = [
    "instant", "datetime", "date", "time", "bytes", "map", "set", "bigint", "decimal", "uuid",
];

/// A validated portable value. A parsed value can be cloned or serialized
/// without re-encoding dates, normalizing decimals or reordering map entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireValue {
    wire: Value,
    required: u16,
}

impl WireValue {
    /// Validate an explicitly tagged tree. Structural tags are list, record,
    /// data and undefined. Ordinary JSON trees must use the data constructor.
    pub fn parse(wire: Value) -> Result<Self, &'static str> {
        let mut required = 0;
        check::tree(&wire, 0, &mut required)?;
        Ok(Self { wire, required })
    }

    pub fn data(value: Value) -> Result<Self, &'static str> {
        Self::parse(json!({"type":"data", "value": value}))
    }

    pub fn bytes(input: &[u8]) -> Self {
        Self {
            wire: json!({"type":"bytes", "value": STANDARD.encode(input)}),
            required: check::mask("bytes"),
        }
    }

    pub fn decode_bytes(&self) -> Option<Vec<u8>> {
        if self.kind() != "bytes" {
            return None;
        }
        STANDARD.decode(self.wire["value"].as_str()?).ok()
    }

    pub fn kind(&self) -> &str {
        self.wire["type"].as_str().expect("checked kind")
    }

    pub fn wire(&self) -> &Value {
        &self.wire
    }

    pub fn into_wire(self) -> Value {
        self.wire
    }

    /// Test at the adapter boundary *before* scheduling a remote call.
    pub fn supported_by(&self, capabilities: &BTreeSet<String>) -> bool {
        self.required_kinds()
            .all(|k| capabilities.contains(&format!("value-{k}")))
    }

    pub fn required_kinds(&self) -> impl Iterator<Item = &'static str> + '_ {
        KINDS
            .iter()
            .copied()
            .filter(|k| self.required & check::mask(k) != 0)
    }
}

impl Serialize for WireValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WireValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::parse(Value::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}
