//! Two replaceable source plugins for the private test inventory.
//! Only the SDK and an ordinary TCP client are used. The fixture returns
//! raw container metadata, including the caller and irrelevant workloads.
use plugin_sdk::{
    prelude::*,
    routing::{NodeRecord, NodeSnapshot, NodeSource, NodeSourceService},
};
use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

pub const SOURCE: &str = "cluster";
pub const WATCH: &str = "inventory.watch";
pub const LIST: &str = "inventory.list";

#[derive(Deserialize)]
struct Inventory {
    version: u64,
    rows: Vec<Workload>,
}

#[derive(Deserialize)]
struct Workload {
    uid: String,
    name: String,
    identity: String,
    address: Option<String>,
}

struct Client {
    local: String,
    identity: String,
}

impl Client {
    async fn read(&self, verb: &str, after: u64) -> Result<Option<NodeSnapshot>> {
        // Test-only TCP protocol on a private network. No grants or secrets
        // are exchanged here. All data-plane connections require mTLS.
        let mut io = TcpStream::connect("faults:7390").await?;
        io.write_all(format!("{verb} {} {after}\n", self.local).as_bytes())
            .await?;
        let mut bytes = vec![];
        io.take(65537).read_to_end(&mut bytes).await?;
        if bytes.len() > 65536 {
            return Err("inventory too large".into());
        }
        let Some(inventory) = serde_json::from_slice::<Option<Inventory>>(&bytes)? else {
            return Ok(None);
        };
        // A just-created workload must first see its own current identity.
        let present = inventory
            .rows
            .iter()
            .any(|r| r.name == self.local && r.identity == self.identity);
        let front = self.local.starts_with('c');
        let nodes = inventory
            .rows
            .into_iter()
            .filter(|row| present && row.name.starts_with('c') != front)
            .map(|row| {
                let mut record = NodeRecord::new(row.name, format!("{}:{}", row.uid, row.identity));
                record.address = row.address;
                record
            })
            .collect();
        Ok(Some(NodeSnapshot {
            revision: inventory.version,
            nodes,
        }))
    }
}

struct Watch(Client);
impl NodeSource for Watch {
    async fn next(&self, _ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        self.0.read("watch", after).await
    }
}

struct Poll(Client);
impl NodeSource for Poll {
    async fn next(&self, _ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        if after != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        self.0.read("list", after).await
    }
}

pub fn register(
    builder: &mut plugin_sdk::host::KernelBuilder,
    local: &str,
    identity: &str,
) -> Result<()> {
    let client = Client {
        local: local.to_owned(),
        identity: identity.to_owned(),
    };
    let make = move || Client {
        local: client.local.clone(),
        identity: client.identity.clone(),
    };
    let watch = make.clone();
    plugin_sdk::host::register(
        builder,
        Manifest::new(WATCH).provide_named::<NodeSourceService>(SOURCE, 0),
        move |ctx| ctx.provide_named::<NodeSourceService>(SOURCE, Watch(watch())),
    )?;
    plugin_sdk::host::register(
        builder,
        Manifest::new(LIST).provide_named::<NodeSourceService>(SOURCE, 0),
        move |ctx| ctx.provide_named::<NodeSourceService>(SOURCE, Poll(make())),
    )?;
    Ok(())
}
