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
    fs, io,
    path::Path,
};

fn task_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

// Linux can expose task names without CONFIG_PROC_CHILDREN. In that case
// find direct children by PPid once per diagnostic request.
fn children_by_parent(procfs: &Path) -> io::Result<BTreeSet<String>> {
    let mut children = BTreeSet::new();
    // The mount may belong to an ancestor PID namespace. Its PPid values
    // use the same numbering as its own self link, not necessarily getpid().
    let parent = fs::read_link(procfs.join("self"))?;
    let parent = parent.to_str().ok_or(io::ErrorKind::InvalidData)?;
    for entry in fs::read_dir(procfs)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|s| s.parse::<u32>().is_ok()) else {
            continue;
        };
        let stat = match fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(e) if task_gone(&e) || e.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(e) => return Err(e),
        };
        // The parenthesized comm field can contain spaces and ')' characters.
        if String::from_utf8_lossy(&stat)
            .rsplit_once(") ")
            .and_then(|(_, tail)| tail.split_whitespace().nth(1))
            == Some(parent)
        {
            children.insert(pid.to_owned());
        }
    }
    Ok(children)
}

fn task_name(comm: &[u8]) -> String {
    // Linux truncates task names in bytes. Only the final newline belongs to procfs.
    String::from_utf8_lossy(comm.strip_suffix(b"\n").unwrap_or(comm)).into_owned()
}

fn process_tasks() -> io::Result<(Vec<String>, BTreeSet<String>)> {
    let has_children = Path::new("/proc/thread-self/children").try_exists()?;
    let mut children = BTreeSet::new();
    let mut threads = Vec::new();
    for task in fs::read_dir("/proc/self/task")? {
        let path = task?.path();
        // A transient dlclose supervisor can exit between readdir and read.
        match fs::read(path.join("comm")) {
            Ok(name) => threads.push(task_name(&name)),
            Err(e) if task_gone(&e) => continue,
            Err(e) => return Err(e),
        }
        if has_children {
            match fs::read_to_string(path.join("children")) {
                Ok(text) => children.extend(text.split_whitespace().map(str::to_owned)),
                Err(e) if task_gone(&e) => continue,
                Err(e) => return Err(e),
            }
        }
    }
    if !has_children {
        children = children_by_parent(Path::new("/proc"))?;
    }
    Ok((threads, children))
}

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
        let (threads, child_pids) = process_tasks()?;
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
                let plugin = self.contracts.staged().resolve(id, approval.description)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn task_names_preserve_whitespace_and_tolerate_truncated_utf8() {
        assert_eq!(task_name(b"worker-\xe4\xb8\n"), "worker-\u{fffd}");
        assert_eq!(task_name(b" aios-rust-1 \n"), " aios-rust-1 ");
        assert_eq!(task_name(b"worker\n\n"), "worker\n");
    }

    #[test]
    fn procfs_parent_can_differ_from_local_pid() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let local = std::process::id();
        let outer = local + 1000;
        let root = std::env::temp_dir().join(format!("kernel-proc-{local}"));
        fs::create_dir(&root)?;
        let result = (|| -> io::Result<_> {
            symlink(outer.to_string(), root.join("self"))?;
            for (pid, parent) in [(outer + 1, outer), (outer + 2, local)] {
                let proc = root.join(pid.to_string());
                fs::create_dir(&proc)?;
                fs::write(
                    proc.join("stat"),
                    format!("{pid} (worker ) name) S {parent} 0"),
                )?;
            }
            children_by_parent(&root)
        })();
        fs::remove_dir_all(root)?;
        assert_eq!(result?, BTreeSet::from([(outer + 1).to_string()]));
        Ok(())
    }

    #[test]
    fn diagnostics_keep_thread_names_and_find_direct_children() -> io::Result<()> {
        // The child reports its PID from the same procfs mount as diagnostics.
        let child = Command::new("cat")
            .args(["/proc/self/stat", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let fallback = children_by_parent(Path::new("/proc"));
        let tasks = process_tasks();
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        let stat = String::from_utf8_lossy(&output.stdout);
        let pid = stat.split_whitespace().next().unwrap();
        let (names, children) = tasks?;
        let current = fs::read("/proc/thread-self/comm")?;
        assert!(names.contains(&task_name(&current)));
        assert!(children.contains(pid));
        assert!(fallback?.contains(pid));
        Ok(())
    }
}
