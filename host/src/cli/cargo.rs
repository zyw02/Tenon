//! Cargo owns the dependency graph, feature selection and the build cache.
//! Only the final library uses the SDK selected by the prepared kernel.
//! The resulting bytes go through the same description and approval as a file.
use super::{compiler, files};
use plugin_host::Result;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(super) enum Source {
    File(PathBuf),
    Cargo(Project),
}

pub(super) fn adjacent_manifest(source: &Path) -> Option<PathBuf> {
    if !source.ends_with("src/lib.rs") {
        return None;
    }
    Some(source.parent()?.parent()?.join("Cargo.toml"))
}

pub(super) struct Project {
    manifest: PathBuf,
    name: String,
    target: PathBuf,
    inputs: BTreeSet<PathBuf>,
    declared_sdk: bool,
}

fn cargo(manifest: &Path, subcommand: &str) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(manifest.parent().unwrap())
        .env("RUSTUP_TOOLCHAIN", compiler::TOOLCHAIN)
        .arg(subcommand)
        .arg("--manifest-path")
        .arg(manifest)
        .stderr(Stdio::inherit());
    cmd
}

fn watch(info: Option<&Path>, paths: &BTreeSet<PathBuf>) -> Result<()> {
    if let Some(info) = info {
        let mut file = fs::File::create(info)?;
        for path in paths {
            writeln!(file, "{}:", path.display())?;
        }
    }
    Ok(())
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("missing Cargo field: {key}").into())
}

impl Source {
    pub(super) fn resolve(source: PathBuf, info: Option<&Path>) -> Result<Self> {
        let explicit = source.ends_with("Cargo.toml");
        let manifest = if explicit {
            source.clone()
        } else if let Some(path) = adjacent_manifest(&source) {
            if !path.try_exists()? {
                return Ok(Self::File(source));
            }
            path
        } else {
            return Ok(Self::File(source));
        };
        let manifest = manifest.canonicalize()?;
        let mut inputs = BTreeSet::from([manifest.clone()]);
        watch(info, &inputs)?;
        let meta = cargo(&manifest, "metadata")
            .args(["--format-version=1", "--no-deps"])
            .output()?;
        if !meta.status.success() {
            return Err(format!("cannot read Cargo project {}", manifest.display()).into());
        }
        let metadata: Value = serde_json::from_slice(&meta.stdout)?;
        let package = metadata["packages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|pkg| pkg["manifest_path"].as_str().map(Path::new) == Some(&manifest))
            .ok_or("select a plugin package's Cargo.toml instead of the virtual workspace")?;
        let targets = package["targets"]
            .as_array()
            .ok_or("missing Cargo targets")?;
        let lib =
            targets
                .iter()
                .find(|t| {
                    t["kind"].as_array().into_iter().flatten().any(|kind| {
                        matches!(kind.as_str(), Some("lib" | "rlib" | "dylib" | "cdylib"))
                    })
                })
                .ok_or("kernel build expects a library target, usually src/lib.rs")?;
        let entry = Path::new(field(lib, "src_path")?);
        inputs.insert(entry.to_owned());
        for target in targets.iter().filter(|t| t["kind"][0] == "custom-build") {
            inputs.insert(PathBuf::from(field(target, "src_path")?));
        }
        watch(info, &inputs)?;
        let entry = entry.canonicalize()?;
        if !explicit && source != entry {
            // An unrelated --src file is never replaced by the project's lib.
            return Ok(Self::File(source));
        }
        let deps = package["dependencies"]
            .as_array()
            .ok_or("missing Cargo dependencies")?;
        let normal = |dep: &&Value| dep["kind"] != "dev";
        let declared_sdk = deps.iter().filter(normal).any(|dep| {
            matches!(
                dep["name"].as_str(),
                Some("plugin-sdk" | "plugin-contracts")
            )
        });
        // Keep legacy single-file builds of dual-use plugins independent
        // of the resident SDK. An explicit manifest always selects Cargo.
        if !explicit
            && deps.iter().filter(normal).any(|dep| {
                dep["name"] == "plugin-sdk"
                    && dep["features"]
                        .as_array()
                        .is_some_and(|features| features.iter().any(|feature| feature == "wire"))
            })
            && deps.iter().filter(normal).all(|dep| {
                dep["rename"].is_null()
                    && matches!(
                        dep["name"].as_str(),
                        Some("plugin-sdk" | "plugin-contracts")
                    )
            })
            && !targets.iter().any(|t| t["kind"][0] == "custom-build")
            && package["features"]
                .as_object()
                .is_some_and(|features| features.is_empty())
        {
            return Ok(Self::File(entry));
        }
        let workspace = Path::new(field(&metadata, "workspace_root")?);
        inputs.extend([
            entry,
            workspace.join("Cargo.toml"),
            workspace.join("Cargo.lock"),
        ]);
        for dep in deps
            .iter()
            .filter(normal)
            .filter_map(|dep| dep["path"].as_str())
        {
            inputs.insert(Path::new(dep).join("Cargo.toml"));
            inputs.insert(Path::new(dep).join("src/lib.rs"));
        }
        watch(info, &inputs)?;
        Ok(Self::Cargo(Project {
            manifest,
            name: field(package, "name")?.to_owned(),
            target: Path::new(field(&metadata, "target_directory")?).join("kernel-plugins"),
            inputs,
            declared_sdk,
        }))
    }
}

impl Project {
    pub(super) fn build(
        mut self,
        home: &Path,
        spec: &Value,
        rustc: &Command,
        image: &Path,
        info: Option<&Path>,
    ) -> Result<()> {
        // Cargo's exported .so is an unversioned hard link. Isolate the
        // SDK/package pair and keep it stable until we have a private copy.
        let key = files::hash(&files::canonical(&serde_json::json!([
            self.manifest,
            spec
        ]))?);
        let target = self.target.join(key);
        fs::create_dir_all(&target)?;
        let guard = fs::File::open(&target)?;
        guard.lock()?;
        let compatibility = compiler::compatibility(spec)?;
        let mut build = cargo(&self.manifest, "rustc");
        build
            .args([
                "--lib",
                "--crate-type=dylib",
                "--release",
                "--message-format=json-render-diagnostics",
            ])
            .args([
                "--package",
                &self.name,
                "--target",
                field(&compatibility, "target")?,
            ])
            .arg("--target-dir")
            .arg(&target)
            .env("PLUGIN_SDK_HOME", home)
            .envs(rustc.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
            .env("CARGO_PROFILE_RELEASE_PANIC", "unwind")
            .env("CARGO_PROFILE_RELEASE_LTO", "false")
            .arg("--")
            // The author's manifest sets the Rust edition.
            .args(rustc.get_args().filter(|arg| *arg != "--edition=2024"));
        if self.declared_sdk {
            compiler::bind_sdk(&mut build, home);
        }
        let output = build.output()?;
        let mut library = None;
        for line in output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let msg: Value = serde_json::from_slice(line)?;
            if msg["reason"] != "compiler-artifact" {
                continue;
            }
            let path = Path::new(field(&msg, "manifest_path")?);
            if field(&msg, "package_id")?.starts_with("path+") {
                self.inputs.insert(path.to_owned());
            }
            if path == self.manifest && msg["target"]["crate_types"][0] == "dylib" {
                let file = msg["filenames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(PathBuf::from)
                    .find(|p| p.extension().is_some_and(|ext| ext == "so"));
                library = file;
            }
        }
        watch(info, &self.inputs)?;
        if !output.status.success() {
            return Err(format!("Cargo build failed for {}", self.manifest.display()).into());
        }
        let library = library.ok_or("Cargo did not report a plugin library")?;
        if info.is_some() {
            // Cargo aggregates rustc inputs from the plugin and path
            // dependencies into one Makefile rule next to the final library.
            let deps = fs::read_to_string(library.with_extension("d"))?;
            self.inputs.extend(local_inputs(&deps));
            watch(info, &self.inputs)?;
        }
        fs::copy(&library, image)?;
        Ok(())
    }
}

fn local_inputs(rule: &str) -> Vec<PathBuf> {
    let mut inputs = Vec::new();
    let mut word = String::new();
    let mut chars = rule
        .split_once(": ")
        .map_or("", |(_, paths)| paths)
        .trim_end()
        .chars()
        .peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => word.push(chars.next().unwrap()),
            ' ' if !word.is_empty() => inputs.push(PathBuf::from(std::mem::take(&mut word))),
            ' ' => (),
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        inputs.push(PathBuf::from(word));
    }
    inputs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_dep_info_includes_local_dependencies_in_paths_with_spaces() {
        let rule = "/tmp/demo\\ project/target/libdemo.so: /tmp/demo\\ project/src/lib.rs /work/helper/src/lib.rs\n";
        assert_eq!(
            local_inputs(rule),
            [
                PathBuf::from("/tmp/demo project/src/lib.rs"),
                PathBuf::from("/work/helper/src/lib.rs"),
            ]
        );
    }
}
