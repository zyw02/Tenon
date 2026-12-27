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
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

const PROFILE: &str = "default";
const POLL: Duration = Duration::from_millis(250);

struct Session<'a> {
    home: &'a Path,
    directory: &'a Path,
    source: PathBuf,
    name: &'a str,
    profile: PathBuf,
    config: Option<Value>,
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
    fn new(source: &Path) -> Self {
        Self {
            files: local_sources(source),
            pending: BTreeSet::new(),
        }
    }

    // An input rustc never listed may have been fixed while the old plugin
    // keeps writing beside it. Wait for one quiet poll on that path alone.
    fn ready(&mut self, source: &Path) -> bool {
        let files = local_sources(source);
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
        std::mem::take(dirty) || self.fallback.as_mut().is_some_and(|f| f.ready(source))
    }
}

fn local_sources(source: &Path) -> LocalSources {
    let mut files = BTreeMap::new();
    let resolved = source.canonicalize().ok();
    let source = resolved.as_deref().unwrap_or(source);
    let Some(parent) = source.parent() else {
        return files;
    };
    // Compiler output may be redirected to a file beside the sources.
    let outputs = ["/proc/self/fd/1", "/proc/self/fd/2"]
        .map(|path| fs::metadata(path).ok().map(|m| (m.dev(), m.ino())));
    // rustc can reject a nested module before emitting any dep-info. Bound
    // the fallback even if the entry file is at the root of a monorepo.
    let mut budget = 4096;
    let mut pending = vec![parent.to_owned()];
    while let Some(dir) = pending.pop() {
        // Compare directory membership rather than directory mtimes. A
        // failed rustc invocation can create and remove its own temp files.
        files.insert(dir.clone(), None);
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
                    pending.push(entry.path());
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

impl Session<'_> {
    fn rebuild(&self, watch: &mut Watch, stop: &mpsc::Receiver<()>) -> Result<bool> {
        let dist = Stage::new(self.directory)?;
        let dep = dist.0.join("inputs.d");
        let build = package::compile(self.home, self.name, &self.source, &dist.0, Some(&dep));
        let info = match fs::read_to_string(dep) {
            Ok(info) => info,
            Err(_) if build.is_err() => String::new(),
            Err(e) => return Err(e.into()),
        };
        let next = snapshot(dependencies(&info).chain([self.source.clone()]));
        if watch.needs_confirmation(next, build.is_ok()) {
            // Do not approve, publish or run a possibly stale first version.
            return Ok(true);
        }
        build?;
        // A stop during compilation leaves only the disposable build output.
        if !running(stop) {
            return Ok(false);
        }
        let doc = manifest::read(&dist.0.join(self.name).join("plugin.json"))?;
        let id = doc["id"].as_str().ok_or("missing plugin id")?;
        let sha = doc["dylib"]["sha256"]
            .as_str()
            .ok_or("missing build digest")?;
        let profile = manifest::read(&self.profile)?;
        if profile == json!([]) {
            let draft = dist.0.join("profile.json");
            let mut row = json!({"id": id, "name": self.name, "disabled": true});
            if let Some(config) = &self.config {
                row["config"] = config.clone();
            }
            files::write_json(&draft, &Value::Array(vec![row]))?;
            fs::rename(draft, &self.profile)?;
        } else if let Some([row]) = profile.as_array().map(Vec::as_slice)
            && let Some(previous) = row["id"].as_str()
            && previous != id
        {
            return Err(format!(
                "plugin ID changed from {previous:?} to {id:?}. No instance was replaced. \
                 Restore {previous:?} or restart {BIN} dev"
            )
            .into());
        }
        package::Admission {
            home: self.home,
            dest: self.directory,
            profile: PROFILE,
            dist: &dist.0,
            sha,
            shared: false,
        }
        .verify(self.name, true)?;
        if running(stop) {
            control::request(self.directory, PROFILE, &format!("load {}", self.name))?;
        }
        Ok(false)
    }

    fn watch(&self, stop: mpsc::Receiver<()>) {
        let mut watch = Watch::new(&self.source);
        loop {
            // A syntax error can prevent dep-info. Start the fallback before
            // compiling so a fix saved during that failed attempt is visible.
            watch.fallback = Some(Fallback::new(&self.source));
            if !running(&stop) {
                return;
            }
            let mut dirty = self.rebuild(&mut watch, &stop).unwrap_or_else(|e| {
                if running(&stop) {
                    eprintln!("dev: {e}; waiting for changes");
                }
                false
            });
            loop {
                if !matches!(
                    stop.recv_timeout(POLL),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return;
                }
                if watch.ready(&self.source, &mut dirty) {
                    break;
                }
            }
        }
    }
}

pub(super) fn run(home: &Path, name: &str, source: &Path, config: Option<Value>) -> Result<()> {
    package::artifact(name)?;
    // Validate now, but follow the path the developer supplied on each build.
    package::source_path(source)?;
    let source = std::path::absolute(source)?;
    compiler::plugin_compiler(home)?;
    let stage = Stage::new(&home.join("dev"))?;
    let directory = &stage.0;
    let profiles = directory.join("profiles").join(PROFILE);
    fs::create_dir_all(&profiles)?;
    let profile = profiles.join("profile.json");
    files::write_json(&profile, &json!([]))?;
    let session = Session {
        home,
        directory,
        source,
        name,
        profile,
        config,
    };
    // Bind before publishing the directory. A status request or a fast
    // first build can then queue even while the host is starting.
    let host = process::Mode::from_profile(directory, PROFILE, false)?;
    thread::scope(|scope| {
        let (stop, rx) = mpsc::channel();
        let result = host.run_with(|| {
            process::send(
                json!({"state":"watching","source":session.source,"plugins":directory,"profile":PROFILE}),
            )?;
            scope.spawn(move || session.watch(rx));
            Ok(())
        });
        drop(stop);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn failure_fallback_notices_new_resources_but_ignores_compiler_churn() {
        let temp = Stage::new(&std::env::temp_dir()).unwrap();
        let source = temp.0.join("lib.rs");
        let body = temp.0.join("body.inc");
        let log = temp.0.join("dev.log");
        fs::write(&source, r#"include!("body.inc");"#).unwrap();
        fs::write(&body, "fn unfinished(").unwrap();
        fs::write(&log, "").unwrap();
        let mut watch = Watch::new(&source);
        watch.fallback = Some(Fallback::new(&source));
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
            watch.fallback = Some(Fallback::new(&source));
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
        let files = local_sources(&temp.0.join("lib.rs"));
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
