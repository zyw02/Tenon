//! A local development session owns a disposable approval directory. Only
//! its own compiler output is auto-approved, never a caller-supplied package.
use super::{
    BIN, compiler,
    files::{self, Stage},
    manifest, package,
};
use crate::{control, process};
use plugin_host::Result;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

const PROFILE: &str = "default";
const POLL: Duration = Duration::from_millis(250);

struct Plugin {
    name: String,
    source: PathBuf,
    config: Option<Value>,
}

// Each name starts a new group. Options before the name remain valid for
// the original single-plugin command.
fn plugins(args: Vec<String>) -> Result<Vec<Plugin>> {
    let mut args = args.into_iter().peekable();
    let leading_options = args.peek().is_some_and(|s| s.starts_with("--"));
    let mut plugins: Vec<Plugin> = Vec::new();
    loop {
        let (mut name, mut source, mut config) = (None, None, None);
        while let Some(arg) = args.next_if(|s| name.is_none() || s.starts_with("--")) {
            let mut value = || {
                args.next()
                    .filter(|v| !v.is_empty() && !v.starts_with("--"))
                    .ok_or_else(|| format!("missing value for {arg}"))
            };
            match arg.as_str() {
                "--src" if source.is_none() => source = Some(PathBuf::from(value()?)),
                "--config" if config.is_none() => {
                    config = Some(
                        manifest::parse(value()?.as_bytes())
                            .map_err(|e| format!("invalid --config JSON: {e}"))?,
                    );
                }
                _ if arg.starts_with("--") => {
                    return Err(format!("unknown or duplicate option {arg}").into());
                }
                _ => name = Some(arg),
            }
        }
        if leading_options && args.peek().is_some() {
            return Err("place --src and --config after the corresponding plugin name".into());
        }
        let name = name.ok_or("expected a plugin name")?;
        package::artifact(&name)?;
        if plugins.iter().any(|p| p.name == name) {
            return Err(format!("duplicate plugin name {name}").into());
        }
        let source = match source {
            Some(source) => source,
            None => package::source(&name)?,
        };
        // Validate now, but follow the supplied path on each build.
        package::source_path(&source)?;
        plugins.push(Plugin {
            name,
            source: std::path::absolute(source)?,
            config,
        });
        if args.peek().is_none() {
            return Ok(plugins);
        }
    }
}

fn marker() -> Result<String> {
    let cwd = fs::metadata(".")?;
    Ok(format!(".workspace-{}-{}", cwd.dev(), cwd.ino()))
}

fn root(home: &Path) -> Result<PathBuf> {
    let root = home.join("dev");
    match root.symlink_metadata() {
        Ok(meta) if !meta.is_dir() => Err("expected a private dev directory".into()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(root),
    }
}

// The kernel releases the exclusive marker lock even after a crash. Shared
// probes never make stale sessions appear live to other clients.
pub(super) fn directory(home: &Path) -> Result<PathBuf> {
    let root = root(home)?;
    let absent = "no active dev session in this directory for this SDK";
    if !root.try_exists()? {
        return Err(absent.into());
    }
    let marker = marker()?;
    let mut active = None;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || !entry.file_name().as_encoded_bytes().starts_with(b".stage-")
        {
            continue;
        }
        let path = entry.path().join(&marker);
        if !path.try_exists()? {
            continue;
        }
        match files::regular(&path)?.try_lock_shared() {
            Ok(()) => continue,
            Err(fs::TryLockError::WouldBlock) => (),
            Err(e) => return Err(e.into()),
        }
        if active.replace(entry.path()).is_some() {
            return Err("multiple dev sessions here. Use --plugins DIR with the plugins path from the desired session's first line".into());
        }
    }
    active.ok_or_else(|| absent.into())
}

// rustc writes a phony make target per input, including mod, include! and
// include_str! files outside the source tree. Ignore outputs and env records.
fn dependencies(info: &str) -> impl Iterator<Item = PathBuf> + '_ {
    info.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.strip_suffix(':'))
        .map(|path| PathBuf::from(path.replace("\\ ", " ")))
}

// Identical source text in another directory may import different modules.
type Inputs = BTreeMap<PathBuf, Option<(PathBuf, String)>>;
type LocalSources = BTreeMap<PathBuf, Option<(std::time::SystemTime, u64)>>;

struct Watch {
    inputs: Inputs,
    fallback: Option<Fallback>,
}

struct Fallback {
    files: LocalSources,
    pending: BTreeSet<PathBuf>,
}

impl Fallback {
    fn new(source: &Path, inputs: &Inputs) -> Self {
        Self {
            files: local_sources(source, inputs),
            pending: BTreeSet::new(),
        }
    }

    // An input rustc never listed may have been fixed while the old plugin
    // keeps writing beside it. Wait for one quiet poll on that path alone.
    fn ready(&mut self, source: &Path, inputs: &Inputs) -> bool {
        let files = local_sources(source, inputs);
        let changed = |path: &PathBuf| self.files.get(path) != files.get(path);
        let ready = self.pending.iter().any(|path| !changed(path));
        self.pending = self
            .files
            .keys()
            .chain(files.keys())
            .filter(|path| changed(path))
            .cloned()
            .collect();
        self.files = files;
        ready
    }
}

fn snapshot(paths: impl IntoIterator<Item = PathBuf>) -> Inputs {
    paths
        .into_iter()
        .map(|path| {
            let input = path
                .canonicalize()
                .ok()
                .filter(|p| p.is_file())
                .and_then(|p| files::sha(&p).ok().map(|digest| (p, digest)));
            (path, input)
        })
        .collect()
}

impl Watch {
    fn new(source: &Path) -> Self {
        Self {
            inputs: snapshot([source.to_owned()]),
            fallback: None,
        }
    }

    // A digest obtained *after* rustc exits cannot prove which bytes rustc read.
    // A new dependency therefore needs one confirming build with a known input
    // digest. Keep failed attempts' paths too, so a stable error cannot spin.
    fn needs_confirmation(&mut self, next: Inputs, complete: bool) -> bool {
        let changed = next
            .iter()
            .any(|(path, hash)| self.inputs.get(path) != Some(hash));
        if complete {
            self.inputs = next;
        } else {
            self.inputs.extend(next);
        }
        // After compilation only tracked inputs can trigger a retry. In
        // particular, a failed apply may itself have created new log files.
        if complete || changed {
            self.fallback = None;
        }
        changed
    }

    fn ready(&mut self, source: &Path, dirty: &mut bool) -> bool {
        let current = snapshot(self.inputs.keys().cloned());
        if self.inputs != current {
            self.inputs = current;
            *dirty = true;
            return false;
        }
        // A tracked edit or confirmation build need not wait for the whole
        // fallback directory to settle.
        std::mem::take(dirty)
            || self
                .fallback
                .as_mut()
                .is_some_and(|f| f.ready(source, &self.inputs))
    }
}

fn local_sources(source: &Path, inputs: &Inputs) -> LocalSources {
    let mut files = BTreeMap::new();
    let resolved = source.canonicalize().ok();
    let source = resolved.as_deref().unwrap_or(source);
    let Some(parent) = source.parent() else {
        return files;
    };
    // Compiler output may be redirected to a file beside the sources.
    let outputs = ["/proc/self/fd/1", "/proc/self/fd/2"]
        .map(|path| fs::metadata(path).ok().map(|m| (m.dev(), m.ino())));
    // Cargo can report path dependencies before a failed build produces
    // dep-info. Visit each source root first, sharing one scan budget.
    let mut budget = 4096;
    let mut pending = VecDeque::from([parent.to_owned()]);
    for (path, _) in inputs.values().flatten() {
        if path.ends_with("src/lib.rs")
            && let Some(dir) = path.parent()
        {
            pending.push_back(dir.to_owned());
        }
    }
    while let Some(dir) = pending.pop_front() {
        // Compare directory membership rather than directory mtimes. A
        // failed rustc invocation can create and remove its own temp files.
        if files.insert(dir.clone(), None).is_some() {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if budget == 0 {
                return files;
            }
            budget -= 1;
            // DirEntry::file_type does not follow directory symlinks.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let name = entry.file_name();
                if !name.as_encoded_bytes().starts_with(b".")
                    && name != "target"
                    && name != "node_modules"
                {
                    pending.push_back(entry.path());
                }
            } else if kind.is_file() {
                // include! accepts any extension. Keep directory membership
                // even for logs, but don't retry on our own diagnostics.
                let path = entry.path();
                let modified = if path.extension().is_some_and(|ext| ext == "log") {
                    None
                } else {
                    entry
                        .metadata()
                        .ok()
                        .filter(|m| !outputs.contains(&Some((m.dev(), m.ino()))))
                        .and_then(|m| Some((m.modified().ok()?, m.len())))
                };
                files.insert(path, modified);
            }
        }
    }
    files
}

// The host owns the only sender and drops it on exit.
fn running(stop: &mpsc::Receiver<()>) -> bool {
    matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty))
}

impl Plugin {
    fn register(&self, directory: &Path, dist: &Path, id: &str) -> Result<()> {
        let profile = directory
            .join("profiles")
            .join(PROFILE)
            .join("profile.json");
        let mut current = manifest::read(&profile)?;
        let rows = current.as_array_mut().ok_or("invalid dev profile")?;
        if let Some(row) = rows.iter().find(|row| row["name"] == self.name) {
            let previous = row["id"].as_str().ok_or("missing plugin id")?;
            if previous != id {
                return Err(format!(
                    "plugin ID changed from {previous:?} to {id:?}. No instance was replaced. \
                     Restore {previous:?} or restart {BIN} dev"
                )
                .into());
            }
            return Ok(());
        }
        if let Some(other) = rows.iter().find(|row| row["id"] == id) {
            return Err(format!("plugin ID {id:?} already belongs to {}", other["name"]).into());
        }
        let mut row = json!({"id": id, "name": self.name, "disabled": true});
        if let Some(config) = &self.config {
            row["config"] = config.clone();
        }
        rows.push(row);
        let draft = dist.join("profile.json");
        files::write_json(&draft, &current)?;
        fs::rename(draft, profile)?;
        Ok(())
    }

    fn rebuild(
        &self,
        home: &Path,
        directory: &Path,
        watch: &mut Watch,
        stop: &mpsc::Receiver<()>,
    ) -> Result<bool> {
        let dist = Stage::new(directory)?;
        let dep = dist.0.join("inputs.d");
        let build = package::compile(
            home,
            &self.name,
            &self.source,
            &dist.0,
            Some(&dep),
            None,
            None,
        );
        let info = match fs::read_to_string(dep) {
            Ok(info) => info,
            Err(_) if build.is_err() => String::new(),
            Err(e) => return Err(e.into()),
        };
        // A project can start as a single file and gain a manifest later,
        // even when rustc failed before producing any dep-info.
        let next = snapshot(
            dependencies(&info)
                .chain([self.source.clone()])
                .chain(super::cargo::adjacent_manifest(&self.source)),
        );
        if watch.needs_confirmation(next, build.is_ok()) {
            // Do not approve, publish or run a possibly stale first version.
            return Ok(true);
        }
        build?;
        // A stop during compilation leaves only the disposable build output.
        if !running(stop) {
            return Ok(false);
        }
        let doc = manifest::read(&dist.0.join(&self.name).join("plugin.json"))?;
        let id = doc["id"].as_str().ok_or("missing plugin id")?;
        let sha = doc["dylib"]["sha256"]
            .as_str()
            .ok_or("missing build digest")?;
        self.register(directory, &dist.0, id)?;
        package::Admission {
            home,
            dest: directory,
            profile: PROFILE,
            dist: &dist.0,
            sha,
            shared: false,
        }
        .verify(&self.name, true, false)?;
        if running(stop) {
            process::send(control::request(
                directory,
                PROFILE,
                &format!("load {}", self.name),
            )?)?;
        }
        Ok(false)
    }
}

// Independent dependency snapshots, one writer for the disposable profile.
fn watch(home: &Path, directory: &Path, plugins: &[Plugin], stop: mpsc::Receiver<()>) {
    let mut watches: Vec<_> = plugins
        .iter()
        .map(|p| (p, Watch::new(&p.source), true))
        .collect();
    loop {
        for (plugin, watch, dirty) in &mut watches {
            if !running(&stop) {
                return;
            }
            if !watch.ready(&plugin.source, dirty) {
                continue;
            }
            // A syntax error can prevent dep-info. Start the fallback before
            // compiling so a fix saved during that failed attempt is visible.
            watch.fallback = Some(Fallback::new(&plugin.source, &watch.inputs));
            if !running(&stop) {
                return;
            }
            *dirty = plugin
                .rebuild(home, directory, watch, &stop)
                .unwrap_or_else(|e| {
                    if running(&stop) {
                        eprintln!("dev {}: {e}; waiting for changes", plugin.name);
                    }
                    false
                });
        }
        if !matches!(
            stop.recv_timeout(POLL),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            return;
        }
    }
}

pub(super) fn run(home: &Path, args: Vec<String>) -> Result<()> {
    let _kit = super::ready_kit(home)?;
    let plugins = plugins(args)?;
    compiler::plugin_compiler(home)?;
    let stage = Stage::new(&root(home)?)?;
    let directory = &stage.0;
    let profiles = directory.join("profiles").join(PROFILE);
    fs::create_dir_all(&profiles)?;
    let profile = profiles.join("profile.json");
    files::write_json(&profile, &json!([]))?;
    // Bind before publishing the directory. A status request or a fast
    // first build can then queue even while the host is starting.
    let host = process::Mode::from_profile(directory, PROFILE, false)?;
    let active = fs::File::create_new(directory.join(marker()?))?;
    active.try_lock()?;
    thread::scope(|scope| {
        let (stop, rx) = mpsc::channel();
        let result = host.run_with(|| {
            let mut header = json!({"state":"watching","plugins":directory,"profile":PROFILE,
                                    "status":format!("{BIN} status --dev")});
            if let [plugin] = plugins.as_slice() {
                header["source"] = json!(plugin.source);
            } else {
                header["sources"] = json!(
                    plugins
                        .iter()
                        .map(|p| (&p.name, &p.source))
                        .collect::<BTreeMap<_, _>>()
                );
            }
            process::send(header)?;
            scope.spawn(move || watch(home, directory, &plugins, rx));
            Ok(())
        });
        drop(stop);
        // An in-flight build may still be unwinding after control closes.
        drop(active);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_sources_keep_independent_configs_and_distinct_ids() {
        let temp = Stage::new(&std::env::temp_dir()).unwrap();
        let src = |name| temp.0.join(name);
        let profile = src("profiles/default/profile.json");
        fs::create_dir_all(profile.parent().unwrap()).unwrap();
        files::write_json(&profile, &json!([])).unwrap();
        fs::write(src("first.rs"), "").unwrap();
        fs::write(src("second.rs"), "").unwrap();
        let first = src("first.rs");
        let second = src("second.rs");
        let a = first.to_str().unwrap();
        let b = second.to_str().unwrap();
        let parse = |args: &[&str]| plugins(args.iter().map(|s| s.to_string()).collect());
        assert_eq!(parse(&["--src", a, "first"]).unwrap()[0].source, first);
        for invalid in [
            &["--src", a, "first", "second"][..],
            &["first", "--src", a, "first", "--src", b],
            &["first", "--src", a, "--src", b],
            &["first", "--src", a, "--config", "null", "--config", "0"],
        ] {
            assert!(parse(invalid).is_err());
        }
        let items = parse(&[
            "first", "--src", a, "--config", "null", "second", "--config", r#""123""#, "--src", b,
        ])
        .unwrap();
        assert_eq!(items[1].source, second);
        let register = |i: usize, id: &str| items[i].register(&temp.0, &temp.0, id);
        register(0, "one").unwrap();
        assert!(register(1, "one").is_err());
        register(1, "two").unwrap();
        assert!(register(0, "changed").is_err());
        register(0, "one").unwrap();
        let rows = manifest::read(&profile).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(rows[0].get("config"), Some(&Value::Null));
        assert_eq!(rows[1]["config"], "123");
    }

    #[test]
    fn only_a_unique_live_session_in_the_current_workspace_can_be_selected() {
        let home = Stage::new(&std::env::temp_dir()).unwrap();
        let root = home.0.join("dev");
        let first = Stage::new(&root).unwrap();
        let second = Stage::new(&root).unwrap();
        let lock = |stage: &Stage| {
            let file = fs::File::create_new(stage.0.join(marker().unwrap())).unwrap();
            file.try_lock().unwrap();
            file
        };
        let lookup = || directory(&home.0);
        let active = lock(&first);
        let other = lock(&second);
        assert!(lookup().unwrap_err().to_string().contains("--plugins"));
        drop(other);
        assert_eq!(lookup().unwrap(), first.0);
        drop(active);
        // A stale directory and a symlink to a different destination are not sessions.
        let elsewhere = Stage::new(&home.0).unwrap();
        let _live = lock(&elsewhere);
        std::os::unix::fs::symlink(&elsewhere.0, root.join(".stage-other")).unwrap();
        assert!(lookup().is_err());
    }

    #[test]
    fn a_new_input_edited_after_the_compiler_read_it_is_confirmed_once() {
        let temp = Stage::new(&std::env::temp_dir()).unwrap();
        let source = temp.0.join("lib.rs");
        let text = temp.0.join("message.txt");
        fs::write(&source, "const _: &str = include_str!(\"message.txt\");").unwrap();
        fs::write(&text, "old").unwrap();
        let mut watch = Watch::new(&source);
        let dependencies = || snapshot([source.clone(), text.clone()]);
        // Model the precise race without sleeping or comparing timestamps.
        assert_eq!(fs::read_to_string(&text).unwrap(), "old");
        fs::write(&text, "new").unwrap();
        assert!(watch.needs_confirmation(dependencies(), true));
        assert!(!watch.needs_confirmation(dependencies(), true));

        // The watcher already knows the next edit before starting rustc.
        // It should take just one build if nothing changes while compiling.
        fs::write(&text, "third").unwrap();
        watch.inputs = dependencies();
        assert!(!watch.needs_confirmation(dependencies(), true));
    }

    #[test]
    fn failed_compilation_keeps_old_inputs_without_retrying_stable_errors() {
        let old = PathBuf::from("old.rs");
        let mut watch = Watch::new(&old);
        let partial = snapshot([PathBuf::from("new.rs")]);
        assert!(watch.needs_confirmation(partial.clone(), false));
        assert!(watch.inputs.contains_key(&old));
        assert!(!watch.needs_confirmation(partial.clone(), false));
        assert!(!watch.needs_confirmation(partial, true));
        assert!(!watch.inputs.contains_key(&old));
    }

    #[test]
    fn the_first_build_can_recover_when_only_a_path_dependency_module_is_fixed() {
        let temp = Stage::new(&std::env::temp_dir()).unwrap();
        let source = temp.0.join("plugin/src/lib.rs");
        let dependency = temp.0.join("labels/src/lib.rs");
        let module = temp.0.join("labels/src/data.rs");
        for file in [&source, &dependency] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
        }
        fs::write(&source, "use labels::PROJECT;").unwrap();
        fs::write(&dependency, "mod data; pub use data::PROJECT;").unwrap();
        fs::write(&module, "pub const PROJECT:").unwrap();
        let mut watch = Watch::new(&source);
        let partial = || snapshot([source.clone(), dependency.clone()]);
        assert!(watch.needs_confirmation(partial(), false));
        watch.fallback = Some(Fallback::new(&source, &watch.inputs));
        assert!(!watch.needs_confirmation(partial(), false));
        let mut dirty = false;
        assert!(!watch.ready(&source, &mut dirty));
        fs::write(&module, r#"pub const PROJECT: &str = "fixed";"#).unwrap();
        assert!(!watch.ready(&source, &mut dirty));
        assert!(watch.ready(&source, &mut dirty));
        assert!(!watch.ready(&source, &mut dirty));
    }

    #[test]
    fn failure_fallback_notices_new_resources_but_ignores_compiler_churn() {
        let temp = Stage::new(&std::env::temp_dir()).unwrap();
        let source = temp.0.join("lib.rs");
        let body = temp.0.join("body.inc");
        let log = temp.0.join("dev.log");
        fs::write(&source, r#"include!("body.inc");"#).unwrap();
        fs::write(&body, "fn unfinished(").unwrap();
        fs::write(&log, "").unwrap();
        let mut watch = Watch::new(&source);
        watch.fallback = Some(Fallback::new(&source, &watch.inputs));
        let mut dirty = false;
        assert!(!watch.needs_confirmation(snapshot([source.clone()]), false));
        drop(Stage::new(&temp.0).unwrap());
        fs::write(&log, "failed").unwrap();
        assert!(!watch.ready(&source, &mut dirty));
        fs::write(&body, "fn fixed() {}").unwrap();
        assert!(!watch.ready(&source, &mut dirty));
        assert!(watch.ready(&source, &mut dirty));
        assert!(!watch.ready(&source, &mut dirty));
        fs::write(temp.0.join("message.txt"), "ready").unwrap();
        assert!(!watch.ready(&source, &mut dirty));
        assert!(watch.ready(&source, &mut dirty));
        // A rejected activation should wait for a source edit, even when
        // the rejected plugin creates a new file on every attempt.
        assert!(!watch.needs_confirmation(snapshot([source.clone()]), true));
        fs::write(temp.0.join("attempt-1.log"), "rejected").unwrap();
        assert!(!watch.ready(&source, &mut dirty));
        fs::write(&source, "// fixed").unwrap();
        assert!(!watch.ready(&source, &mut dirty));
        assert!(watch.ready(&source, &mut dirty));
    }

    #[test]
    fn busy_neighbor_neither_retries_a_failed_build_nor_blocks_a_fix() {
        for fix in ["lib.rs", "body.inc"] {
            let temp = Stage::new(&std::env::temp_dir()).unwrap();
            let source = temp.0.join("lib.rs");
            let heartbeat = temp.0.join("heartbeat.txt");
            fs::write(&source, r#"include!("body.inc");"#).unwrap();
            fs::write(temp.0.join("body.inc"), "fn unfinished(").unwrap();
            let mut watch = Watch::new(&source);
            watch.fallback = Some(Fallback::new(&source, &watch.inputs));
            assert!(!watch.needs_confirmation(snapshot([source.clone()]), false));
            let mut dirty = false;
            let mut poll = |size| {
                // Vary length on every poll, independent of mtime granularity.
                fs::write(&heartbeat, vec![0; size]).unwrap();
                watch.ready(&source, &mut dirty)
            };
            for size in 1..=3 {
                assert!(!poll(size));
            }
            fs::write(temp.0.join(fix), "fn fixed(").unwrap();
            assert!(!poll(4));
            fs::write(temp.0.join(fix), "fn fixed() {}").unwrap();
            assert!(!poll(5));
            assert!(poll(6));
        }
    }

    #[test]
    fn syntax_error_fallback_finds_nested_sources_without_following_links() {
        let temp = Stage::new(&std::env::temp_dir()).unwrap();
        let module = temp.0.join("parts/mod.rs");
        fs::create_dir(temp.0.join("parts")).unwrap();
        fs::write(&module, "fn unfinished(").unwrap();
        fs::create_dir(temp.0.join("target")).unwrap();
        fs::write(temp.0.join("target/generated.rs"), "").unwrap();
        std::os::unix::fs::symlink(&temp.0, temp.0.join("parts/cycle")).unwrap();
        let files = local_sources(&temp.0.join("lib.rs"), &Inputs::new());
        assert_eq!(
            files.into_keys().collect::<Vec<_>>(),
            [temp.0.clone(), temp.0.join("parts"), module]
        );
    }

    #[test]
    fn tracks_source_inputs_only() {
        let info = "lib.so: a.rs path\\ b.rs\ninputs.d: a.rs path\\ b.rs\na.rs:\npath\\ b.rs:\n# env-dep:KEY=value\n";
        assert_eq!(
            dependencies(info).collect::<Vec<_>>(),
            [PathBuf::from("a.rs"), PathBuf::from("path b.rs")]
        );
    }
}
