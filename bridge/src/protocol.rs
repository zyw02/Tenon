//! Transport metadata lives outside the unchanged SDK envelope. A service
//! frame carries the exact S3 bytes, including any whitespace charged to it.
use super::*;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::OwnedSemaphorePermit;

pub const VERSION: &str = "bridge/1";
pub const MAX_HOPS: usize = 8;
pub const HEADER: usize = 17;
pub const MAX_REVISION: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum Tag {
    Hello = 1,
    Catalog,
    Desired,
    Ack,
    Request,
    Response,
    Cancel,
    Notify,
    Ping,
    Pong,
    Finish,
}
impl Tag {
    fn read(tag: u8) -> Result<Self> {
        [
            Self::Hello,
            Self::Catalog,
            Self::Desired,
            Self::Ack,
            Self::Request,
            Self::Response,
            Self::Cancel,
            Self::Notify,
            Self::Ping,
            Self::Pong,
            Self::Finish,
        ]
        .into_iter()
        .find(|k| *k as u8 == tag)
        .ok_or_else(|| "unrecognized bridge message".into())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Hello {
    pub protocol: String,
    pub sender: String,
    pub recipient: String,
    pub scope: String,
    pub epoch: u64,
    pub max_frame: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub service: String,
    pub major: u16,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub key: Key,
    pub minor: u16,
    pub methods: BTreeMap<String, u8>,
    pub lease: u64,
    pub path: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Topic {
    pub name: String,
    pub major: u16,
    pub minor: u16,
    pub mode: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub services: Vec<Offer>,
    pub plugins: Vec<String>,
    pub topics: Vec<Topic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listeners: Vec<ListenerRoute>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct ListenerRoute {
    pub topic: Topic,
    /// Listener origin first, advertising node last.
    pub path: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ack {
    pub accepted: bool,
    pub waiting: Vec<String>,
}

pub struct Frame {
    pub tag: Tag,
    pub serial: u64,
    pub lease: u64,
    pub data: Vec<u8>,
    pub(crate) charge: Option<OwnedSemaphorePermit>,
}
impl Frame {
    pub fn new(tag: Tag, serial: u64, lease: u64, data: Vec<u8>) -> Self {
        Self {
            tag,
            serial,
            lease,
            data,
            charge: None,
        }
    }
    pub fn control(tag: Tag, serial: u64, payload: &impl Serialize) -> Result<Self> {
        Ok(Self::new(tag, serial, 0, serde_json::to_vec(payload)?))
    }
    pub fn size(&self) -> usize {
        self.data.len() + HEADER
    }
    pub fn parse<T: for<'de> Deserialize<'de>>(&self) -> Result<T> {
        Ok(serde_json::from_slice(&self.data)?)
    }
    pub async fn read(rx: &mut (impl AsyncRead + Unpin), max: usize) -> Result<Self> {
        let len = rx.read_u32().await? as usize;
        if !(HEADER..=max).contains(&len) {
            return Err("invalid bridge frame length".into());
        }
        let tag = Tag::read(rx.read_u8().await?)?;
        let serial = rx.read_u64().await?;
        let lease = rx.read_u64().await?;
        if !matches!(tag, Tag::Request | Tag::Response | Tag::Cancel) && lease != 0 {
            return Err("unexpected service lease".into());
        }
        let mut data = vec![0u8; len - HEADER];
        rx.read_exact(&mut data).await?;
        Ok(Self::new(tag, serial, lease, data))
    }
    pub async fn write(&self, tx: &mut (impl AsyncWrite + Unpin), max: usize) -> Result<()> {
        if self.size() > max {
            return Err("bridge frame too large".into());
        }
        let mut header = [0u8; HEADER + 4];
        header[..4].copy_from_slice(&u32::try_from(self.size())?.to_be_bytes());
        header[4] = self.tag as u8;
        header[5..13].copy_from_slice(&self.serial.to_be_bytes());
        header[13..].copy_from_slice(&self.lease.to_be_bytes());
        tx.write_all(&header).await?;
        tx.write_all(&self.data).await?;
        tx.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

/// The local half of an optional external codec. These descriptors are
/// requirements only. A driver must never offer them as live services until
/// it has resolved the methods against an authenticated peer.
#[cfg(feature = "frame-codec")]
impl Node {
    /// Locally assigned scope. A protocol without scopes must use this
    /// binding and never accept a namespace from a peer-supplied row.
    pub fn assigned_scope(&self, peer: &str) -> Result<&str> {
        // External codecs have only the host's fixed grants. Live routing
        // members require a native authenticated Bridge connection.
        let p = &self.0.peers.get(peer).ok_or("unknown bridge peer")?.policy;
        Ok(p.scope.as_deref().unwrap_or(&p.id))
    }
    /// Expose a safe diagnostic without copying foreign errors or credentials.
    /// A failed candidate connection cannot alter the status of a healthy one.
    pub fn driver_failure(&self, peer: &str, message: &'static str) -> Result<()> {
        self.0.port(peer)?.failure(message.to_owned());
        Ok(())
    }
    pub fn import_shapes(&self, peer: &str) -> Result<Vec<Offer>> {
        Ok(self
            .0
            .port(peer)?
            .policy
            .imports
            .values()
            .map(|i| i.shape.clone())
            .collect())
    }
}
