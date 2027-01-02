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
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
};

fn task_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

// A filtered procfs can omit an entire PID directory, without returning
// EACCES for any of the entries we can see. Only trust an unfiltered mount.
fn proc_options(mountinfo: &str, id: u64) -> Option<&str> {
    // A container may have several mounts stacked at /proc. Only the
    // record for the fd we opened describes the processes we can see.
    let line = mountinfo.lines().find(|line| {
        line.split_ascii_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            == Some(id)
    })?;
    let (mount, fs) = line.split_once(" - ")?;
    let mut fields = mount.split_ascii_whitespace();
    let mut info = fs.split_ascii_whitespace();
    if fields.nth(3)? != "/" || fields.next()? != "/proc" || info.next()? != "proc" {
        return None;
    }
    let opts = info.nth(1)?;
    opts.split(',')
        .all(|opt| !opt.starts_with("hidepid=") || matches!(opt, "hidepid=off" | "hidepid=0"))
        .then_some(opts)
}

// Embedded hosts can call us from a thread with a private fd table.
fn pinned(dir: &fs::File) -> std::path::PathBuf {
    format!("/proc/thread-self/fd/{}", dir.as_raw_fd()).into()
}

fn mount_id(dir: &fs::File) -> io::Result<u64> {
    fs::read_to_string(format!("/proc/thread-self/fdinfo/{}", dir.as_raw_fd()))?
        .lines()
        .find_map(|s| s.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn proc_view(dir: &fs::File) -> io::Result<(u64, u64, String)> {
    let id = mount_id(dir)?;
    let mounts = fs::read(pinned(dir).join("thread-self/mountinfo"))?;
    let opts = proc_options(&String::from_utf8_lossy(&mounts), id)
        .ok_or(io::ErrorKind::PermissionDenied)?
        .to_owned();
    Ok((id, dir.metadata()?.ino(), opts))
}

// These checks catch a changed mount or policy, not a change undone mid-scan.
// The scan is non-atomic: processes can enter or leave while we walk /proc.
fn sample_children(
    procfs: &Path,
    scan: impl FnOnce(&Path) -> io::Result<BTreeSet<String>>,
) -> io::Result<BTreeSet<String>> {
    let dir = fs::File::open(procfs)?;
    let before = proc_view(&dir)?;
    let children = scan(&pinned(&dir))?;
    if proc_view(&dir)? != before || proc_view(&fs::File::open(procfs)?)? != before {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(children)
}

// Read the thread group's children. A per-task children list can miss
// a surviving child if its creator exits while we walk the thread list.
fn children_by_parent(procfs: &Path) -> io::Result<BTreeSet<String>> {
    let mut children = BTreeSet::new();
    // The mount may belong to an ancestor PID namespace. Its PPid values
    // use the same numbering as its own self link, not necessarily getpid().
    let parent = fs::read_link(procfs.join("self"))?;
    let parent = parent
        .to_str()
        .filter(|p| p.parse::<u32>().is_ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    for entry in fs::read_dir(procfs)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|s| s.parse::<u32>().is_ok()) else {
            continue;
        };
        let stat = match fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(e) if task_gone(&e) && !entry.path().try_exists()? => continue,
            Err(e) => return Err(e),
        };
        // The parenthesized comm field can contain spaces and ')' characters.
        let stat = String::from_utf8_lossy(&stat);
        if stat.split_once(" (").map(|(reported, _)| reported) != Some(pid) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let ppid = stat
            .rsplit_once(") ")
            .and_then(|(_, tail)| tail.split_whitespace().nth(1))
            .filter(|pid| pid.parse::<u32>().is_ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        if ppid == parent {
            children.insert(pid.to_owned());
        }
    }
    Ok(children)
}

fn task_name(comm: &[u8]) -> String {
    // Linux truncates task names in bytes. Only the final newline belongs to procfs.
    String::from_utf8_lossy(comm.strip_suffix(b"\n").unwrap_or(comm)).into_owned()
}

struct ProcessTasks {
    threads: Vec<String>,
    // None means the scan failed. An empty set means no children were observed.
    children: Option<BTreeSet<String>>,
}

fn process_tasks(procfs: &Path) -> io::Result<ProcessTasks> {
    // A procfs group walk can skip a live task when earlier peers exit.
    // Anchor the caller using the TID in this mount's PID namespace. Names
    // are truncated, and a worker with the same name is a distinct thread.
    let caller = procfs.join("thread-self");
    let link = match fs::read_link(&caller) {
        Ok(link) => Some(link),
        // Older or partial procfs views may expose only the group.
        Err(e) if task_gone(&e) => None,
        Err(e) => return Err(e),
    };
    let tid = link.as_ref().and_then(|path| path.file_name());
    let mut observed = false;
    let mut threads = Vec::new();
    for task in fs::read_dir(procfs.join("self/task"))? {
        let path = task?.path();
        // A transient dlclose supervisor can exit between readdir and read.
        match fs::read(path.join("comm")) {
            Ok(name) => {
                observed |= path.file_name() == tid;
                threads.push(task_name(&name));
            }
            Err(e) if task_gone(&e) => continue,
            Err(e) => return Err(e),
        }
    }
    if !observed && tid.is_some() {
        threads.push(task_name(&fs::read(caller.join("comm"))?));
    }
    Ok(ProcessTasks {
        threads,
        children: sample_children(procfs, children_by_parent).ok(),
    })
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
    /// `children_scan_ok` reports whether we could scan unfiltered procfs.
    /// A failed scan returns `children: null`. The scan is not atomic. Only
    /// infer absence from an empty list if visibility and child membership
    /// stayed stable for the entire scan. Trace process creation to catch
    /// short-lived children or concurrent replacements.
    pub fn diagnostics(&self) -> Result<Value> {
        let stats = self.loader.report();
        let maps = fs::read_to_string("/proc/self/maps")?;
        let inodes: BTreeSet<_> = maps
            .lines()
            .filter(|line| line.contains("/memfd:plugin-rust-"))
            .filter_map(|line| line.split_whitespace().nth(4)?.parse::<u64>().ok())
            .collect();
        let mapped = stats
            .live
            .iter()
            .map(|m| {
                json!({"id":m.name,"inode":m.inode,"serial":m.serial,
            "quarantine":super::explain::quarantine(m),"outstanding":m.outstanding})
            })
            .collect::<Vec<_>>();
        let selected = self
            .active
            .iter()
            .map(|(id, selected)| (*id, &selected.version.name))
            .collect::<BTreeMap<_, _>>();
        let ProcessTasks { threads, children } = process_tasks(Path::new("/proc"))?;
        let shared_workers = threads
            .iter()
            .filter(|name| name.starts_with("plugin-dylib-"))
            .count();
        let dedicated_workers = threads
            .iter()
            .filter(|name| {
                name.strip_prefix("plugin-rust-")
                    .is_some_and(|serial| serial.parse::<u64>().is_ok())
            })
            .count();
        let workers = shared_workers + dedicated_workers;
        let snapshot = self.kernel.scope_readiness(self.scope());
        let mut status = json!({"pid":std::process::id(),"children":children,"children_scan_ok":children.is_some(),
            "threads":threads,"workers":workers,"selected":selected,"readiness":self.readiness(snapshot.as_ref()),
            "shared_workers":shared_workers,"dedicated_workers":dedicated_workers,
            "mapped":mapped,"proc_inodes":inodes,"unmapped":stats.unmapped,"bytes":stats.bytes});
        if let Some(resources) = self.kernel.execution_resources() {
            let load = resources.load;
            status["execution"] = json!({
                "blockingWorkers": resources.blocking_limit,
                "queueCapacity": resources.queue_capacity, "queueBytes": resources.queue_bytes,
                "threads": load.blocking_threads, "peak": load.peak_blocking,
                "active": load.active_blocking, "queued": load.queued_blocking,
                "queuedBytes": resources.queued_blocking_bytes, "rejected": load.total.rejected,
            });
            if let Some(limit) = resources.blocking_workers_per_provider {
                status["execution"]["blockingWorkersPerProvider"] = json!(limit);
            }
        }
        #[cfg(feature = "examples")]
        {
            use plugin_sdk::host::Service;
            let available = |id| {
                snapshot
                    .iter()
                    .flat_map(|s| &s.registry.services)
                    .any(|s| s.available && s.binding.name.is_none() && s.binding.service == id)
            };
            status["catalog"] = json!(available(CatalogService::ID));
            status["report"] = json!(available(ReportService::ID));
        }
        #[cfg(feature = "bridge")]
        if let super::Engine::Network(running) = &self.kernel {
            status["bridge"] = running.diagnostics();
        }
        Ok(status)
    }
    // A procfs scan is best effort after a successful operator transaction.
    fn with_diagnostics(mut receipt: Value, state: Result<Value>) -> Value {
        match state {
            Ok(state) => receipt["state"] = state,
            Err(error) => {
                receipt["state"] = Value::Null;
                receipt["diagnostics_error"] = error.to_string().into();
            }
        }
        receipt
    }

    /// Handle one trusted local control request without reading stdin or
    /// writing stdout. The executable handles `stop` by calling `shutdown`.
    pub async fn command(&mut self, cmd: &str) -> Result<Value> {
        // Bound the split even for malformed input or a large JSON argument.
        match cmd
            .split_whitespace()
            .take(5)
            .collect::<Vec<_>>()
            .as_slice()
        {
            #[cfg(feature = "bridge")]
            ["retire", pool, instance] => match &self.kernel {
                super::Engine::Network(running) => running.retire(pool, instance).await,
                _ => Err("retire requires a bridge export".into()),
            },
            ["plan", name] => Ok(serde_json::to_value(self.plan(name)?)?),
            ["load", name, "--if-plan", token] => {
                let (result, receipt) = self.load_if_with_receipt(name, token).await?;
                // Do not make a successful publication depend on a subsequent
                // procfs scan. Full host diagnostics remain available via status.
                Ok(
                    json!({"selected":result.selected, "replaced":result.replaced,
                    "revision":result.revision, "current":receipt.current, "receipt":receipt}),
                )
            }
            ["load", name] => {
                let (result, receipt) = self.load_with_receipt(name).await?;
                let mut reply = Self::with_diagnostics(
                    json!({
                        "replaced":result.replaced, "selected":result.selected,
                        "current":receipt.current, "receipt":receipt
                    }),
                    self.diagnostics(),
                );
                if let Some(revision) = result.revision {
                    reply["revision"] = revision.into();
                }
                Ok(reply)
            }
            ["remove", id] => {
                let (revision, receipt) = self.remove_with_receipt(id).await?;
                Ok(Self::with_diagnostics(
                    json!({
                        "revision":revision, "removed":id, "receipt":receipt
                    }),
                    self.diagnostics(),
                ))
            }
            _ => self.shared_command(cmd).await,
        }
    }

    /// Queries and service calls can share a host until the next transaction.
    /// This uses the same live state, service budget and error path as `command`.
    /// A successful `call` reports any subsequent retirement problem in
    /// `host_cleanup` alongside `result`. No raw cleanup message is included.
    /// It cannot issue a plan, publish a selection, retire or stop the host.
    pub async fn shared_command(&self, cmd: &str) -> Result<Value> {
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
            let (value, receipt) = self.call_with_receipt(key, method, payload).await?;
            let mut reply = json!({"result":value});
            if receipt.cleanup_error.is_some() {
                // Never copy plugin cleanup text into a successful reply.
                reply["host_cleanup"] = json!({
                    "retirement": receipt.retirement,
                    "failed_revision": receipt.failed_revision,
                });
            }
            return Ok(reply);
        }
        match cmd.split_whitespace().take(3).collect::<Vec<_>>().as_slice() {
            ["services"] => Ok(json!({"services":self.services()})),
            ["status"] => self.diagnostics(),
            ["explain"] => self.explain(None),
            ["explain", id] => self.explain(Some(id)),
            ["inspect", id] => {
                let (inspection, policy) = self.inspect_with_policy(id)?;
                let mut value = serde_json::to_value(inspection)?;
                value["policy"] = policy;
                value["observed_revision"] = self.observed_revision().into();
                Ok(value)
            }
            ["manifest", name] => {
                let source = self.source.as_ref().ok_or("no plugin directory configured")?;
                let approval = approved(&source.directory, name)?;
                let profile = Profile::read(&source.directory, &source.profile)?;
                let id = profile.slot(&approval.description.name)?;
                let grants = profile.rows[id].grants(&approval);
                self.contracts.preview(
                    id,
                    approval.description,
                    approval.contracts.as_deref().unwrap_or_default(),
                    grants,
                    name,
                    "0.1.0",
                )
            }
            #[cfg(feature = "examples")]
            ["render", id] => {
                let handle = self
                    .kernel
                    .service::<ReportService>(self.scope())
                    .ok_or("report unavailable")?;
                let value = self.timeouts.call(|options| async move {
                    ReportService::bind_with(&handle, options).render(id.parse()?).await
                }).await?;
                Ok(json!({"result":value}))
            }
            #[cfg(feature = "examples")]
            ["action", id] => {
                let handle=self.kernel.service::<FlowService>(self.scope()).ok_or("flow unavailable")?;
                let result = self.timeouts.call(|options| async move {
                    FlowService::bind_with(&handle, options).run(id.parse()?).await
                }).await?;
                Ok(json!({"result":result}))
            }
            #[cfg(feature = "examples")]
            ["stats"] => {
                let handle=self.kernel.service::<FlowService>(self.scope()).ok_or("flow unavailable")?;
                let result = self.timeouts.call(|options| async move {
                    FlowService::bind_with(&handle, options).stats().await
                }).await?;
                Ok(json!({"result":result}))
            }
            #[cfg(feature = "examples")]
            ["source"] => {
                let handle = self
                    .kernel
                    .service::<CatalogService>(self.scope())
                    .ok_or("catalog unavailable")?;
                let value = self.timeouts.call(|options| async move {
                    CatalogService::bind_with(&handle, options).get_source().await
                }).await?;
                Ok(json!({"result":value}))
            }
            _ => Err(
                "use status, explain [ID], services, call SERVICE METHOD JSON, manifest NAME, load NAME, remove PLUGIN, retire POOL INSTANCE or stop"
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
    fn unavailable_diagnostics_cannot_replace_a_successful_publication() {
        let outcome = json!({"published":true, "release":"completed"});
        let response = Host::with_diagnostics(
            json!({"selected":"a", "receipt":outcome}),
            Err("no procfs view".into()),
        );
        assert_eq!(response["selected"], "a");
        assert_eq!(response["receipt"], outcome);
        assert_eq!(response["state"], Value::Null);
        assert_eq!(response["diagnostics_error"], "no procfs view");
    }

    #[test]
    fn task_names_preserve_whitespace_and_tolerate_truncated_utf8() {
        assert_eq!(task_name(b"worker-\xe4\xb8\n"), "worker-\u{fffd}");
        assert_eq!(task_name(b" plugin-rust-1 \n"), " plugin-rust-1 ");
        assert_eq!(task_name(b"worker\n\n"), "worker\n");
    }

    #[test]
    fn sampling_uses_the_calling_threads_fd_table() -> io::Result<()> {
        std::thread::spawn(|| {
            // SAFETY: only this temporary thread gets a private copy of the fd table.
            if unsafe { libc::unshare(libc::CLONE_FILES) } != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::PermissionDenied {
                    // Some container runtimes block unshare via seccomp.
                    return Ok(());
                }
                return Err(error);
            }
            let dir = fs::File::open("/proc")?;
            assert_eq!(fs::metadata(pinned(&dir))?.ino(), dir.metadata()?.ino());
            assert!(mount_id(&dir)? > 0);
            Ok(())
        })
        .join()
        .unwrap()
    }

    #[test]
    fn use_the_open_mount_even_if_another_proc_is_stacked_below_it() {
        let mounts = "13 1 0:3 / /proc rw - proc proc rw,hidepid=2\n\
                      14 13 0:6 / /proc rw shared:7 - proc proc rw,hidepid=0\n\
                      15 14 0:8 / /proc rw - tmpfs tmpfs rw";
        assert_eq!(proc_options(mounts, 14), Some("rw,hidepid=0"));
        for id in [1, 13, 15] {
            assert!(proc_options(mounts, id).is_none());
        }
        for setting in ["1", "2", "4", "invisible", "ptraceable", "unknown"] {
            let line = format!("7 1 0:3 / /proc rw - proc proc rw,hidepid={setting},nodev");
            assert!(proc_options(&line, 7).is_none());
        }
    }

    fn set_mount(root: &Path, options: &str) -> io::Result<()> {
        let id = mount_id(&fs::File::open(root)?)?;
        fs::write(
            root.join("thread-self/mountinfo"),
            format!("{id} 1 0:3 / /proc rw - proc proc {options}\n"),
        )
    }

    #[test]
    fn a_changed_mount_or_filter_invalidates_the_sample() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("kernel-mount-{}", std::process::id()));
        fs::create_dir(&root)?;
        let result = (|| -> io::Result<_> {
            for name in ["first", "second"] {
                let mount = root.join(name);
                fs::create_dir_all(mount.join("thread-self"))?;
                set_mount(&mount, "rw")?;
            }
            let current = root.join("active");
            symlink("first", &current)?;
            let replaced = sample_children(&current, |held| {
                symlink("second", root.join("next"))?;
                fs::rename(root.join("next"), &current)?;
                assert_eq!(held.canonicalize()?, root.join("first").canonicalize()?);
                Ok(BTreeSet::new())
            });
            let filtered = sample_children(&current, |held| {
                set_mount(held, "rw,hidepid=2")?;
                Ok(BTreeSet::new())
            });
            Ok((replaced, filtered))
        })();
        fs::remove_dir_all(root)?;
        let (replaced, filtered) = result?;
        assert_eq!(replaced.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            filtered.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        Ok(())
    }

    #[test]
    fn procfs_parent_can_differ_from_local_pid() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let local = std::process::id();
        let outer = local + 1000;
        let root = std::env::temp_dir().join(format!("kernel-proc-{local}"));
        fs::create_dir(&root)?;
        let result = (|| -> io::Result<_> {
            let parent = root.join(outer.to_string());
            fs::create_dir(&parent)?;
            let thread = parent.join("task").join(outer.to_string());
            fs::create_dir_all(&thread)?;
            fs::write(thread.join("comm"), "plugin-dylib-1\n")?;
            fs::write(parent.join("stat"), format!("{outer} (host) S 1 0"))?;
            symlink(outer.to_string(), root.join("self"))?;
            for (pid, parent) in [(outer + 1, outer), (outer + 2, local)] {
                let proc = root.join(pid.to_string());
                fs::create_dir(&proc)?;
                fs::write(
                    proc.join("stat"),
                    format!("{pid} (worker ) name) S {parent} 0"),
                )?;
            }
            // If the creating thread exits, another thread can have been
            // sampled before it inherited the child. The group PPid stays put.
            symlink(&thread, root.join("thread-self"))?;
            set_mount(&root, "rw,hidepid=off")?;
            fs::write(thread.join("children"), "")?;
            let visible = process_tasks(&root)?;
            fs::remove_file(thread.join("children"))?;
            set_mount(&root, "rw,hidepid=2")?;
            let filtered = process_tasks(&root)?;
            set_mount(&root, "rw")?;
            let child_stat = root.join((outer + 1).to_string()).join("stat");
            fs::remove_file(&child_stat)?;
            let masked = process_tasks(&root)?;
            fs::write(&child_stat, format!("{} (child) S {outer} 0", outer + 1))?;
            fs::write(parent.join("stat"), "unreadable")?;
            Ok((visible, filtered, masked, process_tasks(&root)?))
        })();
        fs::remove_dir_all(root)?;
        let (visible, filtered, masked, invalid) = result?;
        assert_eq!(
            visible.children,
            Some(BTreeSet::from([(outer + 1).to_string()]))
        );
        for incomplete in [filtered, masked, invalid] {
            assert!(incomplete.children.is_none());
            assert_eq!(incomplete.threads, ["plugin-dylib-1"]);
        }
        Ok(())
    }

    #[test]
    fn thread_scan_includes_a_skipped_caller_once_even_with_a_same_named_peer() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("kernel-tids-{}", std::process::id()));
        fs::create_dir(&root)?;
        let result = (|| -> io::Result<_> {
            let tasks = root.join("self/task");
            let peer = tasks.join("17");
            let caller = root.join("omitted/23");
            for dir in [&peer, &caller] {
                fs::create_dir_all(dir)?;
                fs::write(dir.join("comm"), "same-name\n")?;
            }
            // The group enumeration may skip a still-live caller when
            // earlier peers exit. thread-self still resolves in that case.
            symlink(&caller, root.join("thread-self"))?;
            let skipped = process_tasks(&root)?;
            symlink(&caller, tasks.join("23"))?;
            let listed = process_tasks(&root)?;
            fs::remove_file(root.join("thread-self"))?;
            Ok((skipped, listed, process_tasks(&root)?))
        })();
        fs::remove_dir_all(root)?;
        let (skipped, listed, group_only) = result?;
        assert_eq!(skipped.threads, ["same-name", "same-name"]);
        assert_eq!(listed.threads, skipped.threads);
        assert_eq!(group_only.threads, listed.threads);
        assert!(group_only.children.is_none());
        Ok(())
    }

    #[test]
    fn diagnostics_find_a_child_that_outlived_its_creating_thread() -> io::Result<()> {
        // cat reports its PID from the same procfs mount as diagnostics,
        // then waits on stdin until we have sampled the surviving process.
        let child = std::thread::spawn(|| {
            Command::new("cat")
                .args(["/proc/self/stat", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
        })
        .join()
        .unwrap()?;
        let tasks = process_tasks(Path::new("/proc"));
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        let stat = String::from_utf8_lossy(&output.stdout);
        let pid = stat.split_whitespace().next().unwrap();
        let ProcessTasks { threads, children } = tasks?;
        let current = fs::read("/proc/thread-self/comm")?;
        assert!(threads.contains(&task_name(&current)));
        let mount = mount_id(&fs::File::open("/proc")?)?;
        let info = fs::read("/proc/thread-self/mountinfo")?;
        if proc_options(&String::from_utf8_lossy(&info), mount).is_some() {
            assert!(children.unwrap().contains(pid));
        } else {
            assert!(children.is_none());
        }
        Ok(())
    }
}
