//! An operator-maintained inventory for a fixed set of peers.
//! A new configuration creates a new activation and a fresh revision space.
use plugin_sdk::{
    prelude::*,
    routing::{NodeRecord, NodeSnapshot, NodeSource, NodeSourceService},
    serde::Deserialize,
};
use std::{collections::BTreeSet, net::SocketAddr, time::Duration};

#[derive(Deserialize)]
#[serde(crate = "plugin_sdk::serde", deny_unknown_fields)]
struct Config {
    nodes: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(crate = "plugin_sdk::serde", deny_unknown_fields)]
struct Entry {
    id: String,
    incarnation: String,
    // A listener only needs the identity of an incoming peer.
    address: Option<SocketAddr>,
    #[serde(default)]
    draining: bool,
}

struct Inventory(NodeSnapshot);

impl TryFrom<Config> for Inventory {
    type Error = String;

    fn try_from(config: Config) -> std::result::Result<Self, String> {
        if config.nodes.len() > 4096 {
            return Err("discovery-static accepts at most 4096 peers".into());
        }
        let valid = |s: &str| {
            (1..=192).contains(&s.len()) && !s.chars().any(|c| c.is_control() || c.is_whitespace())
        };
        let mut ids = BTreeSet::new();
        let mut nodes = Vec::with_capacity(config.nodes.len());
        for entry in config.nodes {
            if !valid(&entry.id) || !valid(&entry.incarnation) || !ids.insert(entry.id.clone()) {
                return Err(
                    "discovery-static requires unique IDs and non-empty incarnations".into(),
                );
            }
            if entry
                .address
                .is_some_and(|a| a.port() == 0 || a.ip().is_unspecified() || a.ip().is_multicast())
            {
                return Err("discovery-static requires a unicast IP and a non-zero port".into());
            }
            nodes.push(NodeRecord {
                id: entry.id,
                incarnation: entry.incarnation,
                address: entry.address.map(|a| a.to_string()),
                draining: entry.draining,
            });
        }
        Ok(Self(NodeSnapshot { revision: 1, nodes }))
    }
}

impl NodeSource for Inventory {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        match after {
            0 => Ok(Some(self.0.clone())),
            1 => {
                // Let the host cancel a pending read on unload. No busy loop,
                // no per-tick allocation of a new list and no fake revisions.
                let pause = Duration::from_secs(1);
                let pause = ctx.deadline().map_or(pause, |deadline| {
                    pause.min(deadline.saturating_duration_since(std::time::Instant::now()) / 2)
                });
                ctx.timeout(pause).await?;
                Ok(None)
            }
            _ => Err("unknown discovery-static revision".into()),
        }
    }
}

#[plugin(name = "discovery-static", provide(NodeSourceService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let inventory = Inventory::try_from(ctx.config_as::<Config>()?)?;
    ctx.provide::<NodeSourceService>(inventory)
}
