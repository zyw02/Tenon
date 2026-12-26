//! In-process management protocol, independent of console I/O. Optional example commands are confined to this module.
use super::{
    Host,
    profile::{Profile, approved},
};
#[cfg(feature = "examples")]
use dylib_loader::services::Contracts;
#[cfg(feature = "examples")]
use plugin_contracts::{
    Approve, CatalogService, Counts, Deny, Execute, FlowService, Label, ReportService, Requested,
    Review,
};
use plugin_sdk::Result;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

#[cfg(feature = "examples")]
pub(super) fn with_example_contracts(mut contracts: Contracts) -> Result<Contracts> {
    contracts
        .add::<ReportService>()?
        .add::<CatalogService>()?
        .add::<FlowService>()?
        .add_event::<Requested>()?
        .add_event::<Review>()?
        .add_hook_phase::<Deny>("before")?
        .add_event::<Approve>()?
        .add_event::<Label>()?
        .add_event::<Execute>()?
        .add_event::<Counts>()?;

    Ok(contracts)
}

impl Host {
    /// Detailed Linux diagnostics for trusted operators. Includes process-wide
    /// worker and mapping evidence in addition to this host's own selections.
    pub fn diagnostics(&self) -> Result<Value> {
        let stats = self.loader.report();
        let maps = fs::read_to_string("/proc/self/maps")?;
        let inodes: BTreeSet<_> = maps
            .lines()
            .filter(|line| line.contains("/memfd:aios-rust-"))
            .filter_map(|line| line.split_whitespace().nth(4)?.parse::<u64>().ok())
            .collect();
        let mapped = stats
            .live
            .iter()
            .map(|m| {
                json!({"id":m.name,"inode":m.inode,"serial":m.serial,
            "quarantine":m.quarantine,"outstanding":m.outstanding})
            })
            .collect::<Vec<_>>();
        let selected = self
            .active
            .iter()
            .map(|(id, selected)| (*id, &selected.name))
            .collect::<BTreeMap<_, _>>();
        let mut child_pids = BTreeSet::new();
        let mut threads = Vec::new();
        for t in fs::read_dir("/proc/self/task")? {
            let path = t?.path();
            // A transient dlclose supervisor can exit between readdir and read.
            let (thread, text) = match fs::read_to_string(path.join("comm")).and_then(|name| {
                fs::read_to_string(path.join("children")).map(|children| (name, children))
            }) {
                Ok(pair) => pair,
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(3) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            threads.push(thread.trim().to_string());
            child_pids.extend(text.split_whitespace().map(str::to_owned));
        }
        let shared_workers = threads
            .iter()
            .filter(|name| name.starts_with("aios-dylib-"))
            .count();
        let dedicated_workers = threads
            .iter()
            .filter(|name| {
                name.strip_prefix("aios-rust-")
                    .is_some_and(|serial| serial.parse::<u64>().is_ok())
            })
            .count();
        let workers = shared_workers + dedicated_workers;
        let status = json!({"pid":std::process::id(),"children":child_pids,"threads":threads,"workers":workers,"selected":selected,
            "shared_workers":shared_workers,"dedicated_workers":dedicated_workers,
            "mapped":mapped,"proc_inodes":inodes,"unmapped":stats.unmapped,"bytes":stats.bytes});
        #[cfg(feature = "examples")]
        let status = {
            let mut value = status;
            value["catalog"] = json!(
                self.kernel
                    .service::<CatalogService>(self.scope())
                    .is_some()
            );
            value["report"] = json!(self.kernel.service::<ReportService>(self.scope()).is_some());
            value
        };
        Ok(status)
    }
    /// Handle one trusted local control request without reading stdin or
    /// writing stdout. The executable handles `stop` by calling `shutdown`.
    pub async fn command(&mut self, cmd: &str) -> Result<Value> {
        if let Some(args) = cmd.trim().strip_prefix("call ") {
            // Parse only the two identifiers. Keep whitespace in JSON strings.
            let (key, rest) = args
                .trim_start()
                .split_once(char::is_whitespace)
                .ok_or("use call SERVICE METHOD JSON")?;
            let (method, input) = rest
                .trim_start()
                .split_once(char::is_whitespace)
                .ok_or("use call SERVICE METHOD JSON")?;
            let payload = serde_json::from_str(input)?;
            return Ok(json!({"result":self.call(key, method, payload).await?}));
        }
        match cmd.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["services"] => Ok(json!({"services":self.services()})),
            ["status"] => self.diagnostics(),
            ["load", name] => {
                let result = self.load(name).await?;
                let mut reply = json!({"replaced":result.replaced, "selected":result.selected, "state":self.diagnostics()?});
                if let Some(revision) = result.revision {
                    reply["revision"] = revision.into();
                }
                Ok(reply)
            }
            ["remove", id] => {
                let revision = self.remove(id).await?;
                Ok(json!({"revision":revision,"removed":id,"state":self.diagnostics()?}))
            }
            ["manifest", name] => {
                let source = self.source.as_ref().ok_or("no plugin directory configured")?;
                let approval = approved(&source.directory, name)?;
                let profile = Profile::read(&source.directory, &source.profile)?;
                let id = profile.slot(&approval.description.name)?;
                let plugin = self.contracts.staged().resolve_with_discovery(
                    id, approval.description, &approval.contracts, profile.0[id].discover.as_deref(),
                )?;
                plugin.plugin_json(name, "0.1.0")
            }
            #[cfg(feature = "examples")]
            ["render", id] => {
                let handle = self
                    .kernel
                    .service::<ReportService>(self.scope())
                    .ok_or("report unavailable")?;
                let value =
                    tokio::time::timeout(super::LIMIT, ReportService::bind(&handle).render(id.parse()?))
                        .await??;
                Ok(json!({"result":value}))
            }
            #[cfg(feature = "examples")]
            ["action", id] => {
                let handle=self.kernel.service::<FlowService>(self.scope()).ok_or("flow unavailable")?;
                let result=tokio::time::timeout(super::LIMIT,FlowService::bind(&handle).run(id.parse()?)).await??;
                Ok(json!({"result":result}))
            }
            #[cfg(feature = "examples")]
            ["stats"] => {
                let handle=self.kernel.service::<FlowService>(self.scope()).ok_or("flow unavailable")?;
                let result=tokio::time::timeout(super::LIMIT,FlowService::bind(&handle).stats()).await??;
                Ok(json!({"result":result}))
            }
            #[cfg(feature = "examples")]
            ["source"] => {
                let handle = self
                    .kernel
                    .service::<CatalogService>(self.scope())
                    .ok_or("catalog unavailable")?;
                let value = tokio::time::timeout(super::LIMIT, CatalogService::bind(&handle).get_source())
                    .await??;
                Ok(json!({"result":value}))
            }
            _ => Err(
                "use status, services, call SERVICE METHOD JSON, manifest NAME, load NAME, remove PLUGIN or stop"
                    .into(),
            ),
        }
    }
}
