//! A local development session owns a disposable approval directory. Only
//! its own compiler output is auto-approved, never a caller-supplied package.
use super::{
    files::{self, Stage},
    manifest, package,
};
use crate::{control, process};
use plugin_host::Result;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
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

type Inputs = BTreeMap<PathBuf, Option<String>>;
fn snapshot(paths: impl IntoIterator<Item = PathBuf>) -> Inputs {
    paths
        .into_iter()
        .map(|path| {
            let digest = files::sha(&path).ok();
            (path, digest)
        })
        .collect()
}

fn local_sources(source: &Path) -> BTreeMap<PathBuf, std::time::SystemTime> {
    let mut files = BTreeMap::new();
    let Some(parent) = source.parent() else {
        return files;
    };
    // rustc can reject a nested module before emitting any dep-info. Bound
    // the fallback even if the entry file is at the root of a monorepo.
    let mut budget = 4096;
    let mut pending = vec![parent.to_owned()];
    while let Some(dir) = pending.pop() {
        // A missing include_str! or include_bytes! input may not have an
        // entry in dep-info yet. Watch directory membership for creations
        // without reacting to writes to unrelated files such as build logs.
        if let Ok(modified) = dir.metadata().and_then(|m| m.modified()) {
            files.insert(dir.clone(), modified);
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
                    pending.push(entry.path());
                }
            } else if kind.is_file()
                && entry.path().extension().is_some_and(|ext| ext == "rs")
                && let Ok(modified) = entry.metadata().and_then(|m| m.modified())
            {
                files.insert(entry.path(), modified);
            }
        }
    }
    files
}

impl Session<'_> {
    fn rebuild(&self, inputs: &mut Inputs) -> Result<()> {
        let dist = Stage::new(self.directory)?;
        let dep = dist.0.join("inputs.d");
        let build = package::compile(self.home, self.name, &self.source, &dist.0, Some(&dep));
        if let Err(error) = build {
            // Even a failed type check may emit dep-info. Keep previous paths
            // as well, so fixing a broken module can recover the session.
            let info = fs::read_to_string(dep).unwrap_or_default();
            for path in dependencies(&info) {
                inputs
                    .entry(path.clone())
                    .or_insert_with(|| files::sha(&path).ok());
            }
            return Err(error);
        }
        let info = fs::read_to_string(dep)?;
        // Preserve pre-build digests so edits made during compilation trigger
        // a second build, even if rustc already read the previous contents.
        let mut next = snapshot(dependencies(&info).chain([self.source.clone()]));
        for (path, old) in inputs.iter() {
            if let Some(current) = next.get_mut(path) {
                *current = old.clone();
            }
        }
        *inputs = next;
        let doc = manifest::read(&dist.0.join(self.name).join("plugin.json"))?;
        let id = doc["id"].as_str().ok_or("missing plugin id")?;
        let sha = doc["dylib"]["sha256"]
            .as_str()
            .ok_or("missing build digest")?;
        if manifest::read(&self.profile)? == json!([]) {
            let draft = dist.0.join("profile.json");
            let mut row = json!({"id": id, "name": self.name, "disabled": true});
            if let Some(config) = &self.config {
                row["config"] = config.clone();
            }
            files::write_json(&draft, &Value::Array(vec![row]))?;
            fs::rename(draft, &self.profile)?;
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
        control::request(self.directory, PROFILE, &format!("load {}", self.name))
    }

    fn watch(&self, stop: mpsc::Receiver<()>) {
        let mut inputs = snapshot([self.source.clone()]);
        loop {
            // Syntax errors can prevent rustc from listing a new module.
            // Track local source edits until it can provide a complete list.
            let mut local = self.rebuild(&mut inputs).err().map(|e| {
                let files = local_sources(&self.source);
                eprintln!("dev: {e}; waiting for changes");
                files
            });
            let mut dirty = false;
            loop {
                if !matches!(
                    stop.recv_timeout(POLL),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return;
                }
                let current = snapshot(inputs.keys().cloned());
                if let Some(previous) = &mut local {
                    let files = local_sources(&self.source);
                    if *previous != files {
                        *previous = files;
                        dirty = true;
                        inputs = current;
                        continue;
                    }
                }
                if current != inputs {
                    inputs = current;
                    dirty = true;
                } else if dirty {
                    break;
                }
            }
        }
    }
}

pub(super) fn run(home: &Path, name: &str, source: &Path, config: Option<Value>) -> Result<()> {
    package::artifact(name)?;
    let source = package::source_path(source)?;
    let kit = fs::File::open(home)?;
    kit.try_lock_shared()
        .map_err(|e| format!("runtime is being prepared: {e}"))?;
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
    process::send(
        json!({"state":"watching","source":session.source,"plugins":directory,"profile":PROFILE}),
    )?;
    thread::scope(|scope| {
        let (stop, rx) = mpsc::channel();
        scope.spawn(move || session.watch(rx));
        let result = host.run();
        drop(stop);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
