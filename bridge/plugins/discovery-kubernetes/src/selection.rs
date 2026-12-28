use k8s_openapi::api::discovery::v1::EndpointSlice;
use plugin_sdk::{
    prelude::Result,
    routing::{NodeRecord, NodeSnapshot},
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

pub(crate) const SERVICE_LABEL: &str = "kubernetes.io/service-name";
const MAX_NODES: usize = 4096;

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Family {
    #[default]
    Ipv4,
    Ipv6,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Cluster {
    Explicit {
        server: String,
        server_name: Option<String>,
        ca_file: PathBuf,
        token_file: PathBuf,
    },
    InCluster,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    pub namespace: String,
    pub service: String,
    pub port: String,
    // The built-in source derives this from the enclosing node identity.
    #[serde(default)]
    pub local: String,
    #[serde(default)]
    pub family: Family,
    #[serde(default = "default_poll")]
    pub poll_ms: u64,
    #[serde(default = "default_timeout")]
    pub request_timeout_ms: u64,
    pub cluster: Cluster,
}

fn default_poll() -> u64 {
    500
}

fn default_timeout() -> u64 {
    1000
}

fn label(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if ![&self.namespace, &self.service, &self.port, &self.local]
            .into_iter()
            .all(|name| label(name))
            || !(100..=30_000).contains(&self.poll_ms)
            || !(100..=30_000).contains(&self.request_timeout_ms)
        {
            return Err("invalid EndpointSlice selection or timing".into());
        }
        Ok(())
    }

    pub fn poll(&self) -> Duration {
        Duration::from_millis(self.poll_ms)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms)
    }

    pub fn merge(
        &self,
        slice: EndpointSlice,
        nodes: &mut BTreeMap<String, NodeRecord>,
    ) -> Result<()> {
        let family = match self.family {
            Family::Ipv4 => "IPv4",
            Family::Ipv6 => "IPv6",
        };
        if slice.address_type != family
            || slice.metadata.deletion_timestamp.is_some()
            || slice.metadata.namespace.as_deref() != Some(&self.namespace)
            || slice
                .metadata
                .labels
                .as_ref()
                .and_then(|labels| labels.get(SERVICE_LABEL))
                != Some(&self.service)
        {
            return Ok(());
        }
        let mut ports = slice.ports.iter().flatten().filter(|port| {
            port.name.as_deref() == Some(&self.port)
                && port.protocol.as_deref().unwrap_or("TCP") == "TCP"
        });
        let Some(selected) = ports.next() else {
            return Ok(());
        };
        let port = selected
            .port
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .ok_or("invalid EndpointSlice port")?;
        if ports.next().is_some() {
            return Err("ambiguous EndpointSlice port".into());
        }

        for endpoint in slice.endpoints {
            let conditions = endpoint.conditions.unwrap_or_default();
            let draining = conditions.terminating == Some(true);
            if conditions.serving == Some(false)
                || (draining && conditions.serving != Some(true))
                || (!draining && conditions.ready != Some(true))
            {
                continue;
            }
            let Some(target) = endpoint.target_ref else {
                continue;
            };
            if target.kind.as_deref() != Some("Pod")
                || target.namespace.as_deref() != Some(&self.namespace)
            {
                continue;
            }
            let (Some(id), Some(uid)) = (target.name, target.uid) else {
                continue;
            };
            if id == self.local {
                continue;
            }
            if !label(&id) || !(1..=128).contains(&uid.len()) || uid.chars().any(char::is_control) {
                return Err("invalid EndpointSlice Pod identity".into());
            }
            let [address] = endpoint.addresses.as_slice() else {
                return Err("ambiguous EndpointSlice address".into());
            };
            let ip: IpAddr = address
                .parse()
                .map_err(|_| "invalid EndpointSlice IP address")?;
            if matches!(self.family, Family::Ipv4) != ip.is_ipv4()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_loopback()
                || matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some())
            {
                return Err("unexpected EndpointSlice address".into());
            }
            let mut next = NodeRecord::new(&id, uid);
            next.address = Some(SocketAddr::new(ip, port).to_string());
            next.draining = draining;
            match nodes.entry(id) {
                Entry::Occupied(old) if old.get() != &next => {
                    return Err("conflicting EndpointSlice observations of one Pod".into());
                }
                Entry::Occupied(_) => {}
                Entry::Vacant(slot) => {
                    slot.insert(next);
                }
            }
            if nodes.len() > MAX_NODES {
                return Err("too many EndpointSlice nodes".into());
            }
        }
        Ok(())
    }
}

pub(crate) fn complete(nodes: BTreeMap<String, NodeRecord>) -> Result<Vec<NodeRecord>> {
    let mut addresses = BTreeSet::new();
    if nodes
        .values()
        .any(|node| !addresses.insert(node.address.as_deref()))
    {
        return Err("multiple EndpointSlice Pods use the same endpoint address".into());
    }
    Ok(nodes.into_values().collect())
}

#[derive(Default)]
pub(crate) struct Cursor {
    revision: u64,
    nodes: Vec<NodeRecord>,
}

impl Cursor {
    pub fn check_after(&self, after: u64) -> Result<()> {
        if after > self.revision {
            return Err("unknown EndpointSlice source revision".into());
        }
        Ok(())
    }

    pub fn publish(&mut self, after: u64, nodes: Vec<NodeRecord>) -> Result<Option<NodeSnapshot>> {
        self.check_after(after)?;
        if self.revision == 0 || nodes != self.nodes {
            self.revision = self
                .revision
                .checked_add(1)
                .ok_or("EndpointSlice source revision exhausted")?;
            self.nodes = nodes;
        }
        Ok((after != self.revision).then(|| NodeSnapshot {
            revision: self.revision,
            nodes: self.nodes.clone(),
        }))
    }
}
