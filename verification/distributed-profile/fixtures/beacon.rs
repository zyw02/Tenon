//! Private lab discovery messages. They carry location hints and no grants.
use plugin_sdk::{
    Result, Value,
    routing::NodeRecord,
    serde::{Deserialize, Serialize, de::DeserializeOwned},
    services::{decode, encode},
};

pub const LEASE: std::time::Duration = std::time::Duration::from_millis(1800);

#[derive(Clone, Serialize, Deserialize)]
#[serde(crate = "plugin_sdk::serde")]
pub struct Beacon {
    pub role: String,
    pub record: NodeRecord,
}

pub fn bytes(value: impl Serialize) -> Result<Vec<u8>> {
    Ok(encode(value)?.to_string().into_bytes())
}
pub fn parse<T: DeserializeOwned>(buf: &[u8]) -> Result<T> {
    let text = std::str::from_utf8(buf).map_err(|e| e.to_string())?;
    decode(
        text.parse::<Value>()
            .map_err(|_| "malformed fixture packet")?,
    )
}
