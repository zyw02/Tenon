use super::{
    BIN, cargo, compiler,
    files::{self, Stage, regular, write_json},
    manifest,
};
use plugin_host::{Host, PluginSource, Result};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(super) fn artifact(name: &str) -> Result<()> {
    if name.len() > 80
        || !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err("invalid artifact name".into());
    }
    Ok(())
}

fn check_dir(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(metadata) if !metadata.is_dir() => {
            Err("plugin package directory must be a directory, not a symlink".into())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

// A fresh process calls only the SDK metadata export on our own local build.
// Any failure, including a malformed export, leaves the previous package intact.
fn describe(home: &Path, image: &Path) -> Result<Value> {
    let data = image.with_extension("description");
    let mut child = Command::new(home.join(BIN))
        .env_clear()
        .arg("__describe-local-build")
        .arg(image)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&data)?)
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(format!("plugin description failed ({status})").into());
            }
            break;
        }
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            child.wait()?;
            return Err("plugin description timed out".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let value = manifest::read(&data)?;
    fs::remove_file(data)?;
    Ok(value)
}

// Caller-supplied opaque label. Never inspect a repository or infer a path.
fn source_id(value: &str) -> Result<&str> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-:+@".contains(&c))
    {
        return Err("invalid source ID (expected 1-128 letters, digits or ._-:+@)".into());
    }
    Ok(value)
}

pub(super) fn source_path(source: &Path) -> Result<std::path::PathBuf> {
    let path = source.canonicalize().map_err(|e| {
        format!(
            "{}: {e}, specify the plugin source with --src FILE",
            source.display()
        )
    })?;
    if !path.is_file() {
        return Err(format!("expected a plugin source file: {}", source.display()).into());
    }
    Ok(path)
}

pub(super) fn compile(
    home: &Path,
    name: &str,
    source: &Path,
    dist: &Path,
    dependencies: Option<&Path>,
    source_label: Option<&str>,
    diagnostics: Option<&mut Vec<Value>>,
) -> Result<Value> {
    artifact(name)?;
    let label = source_label.map(source_id).transpose()?;
    let source = source_path(source)?;
    let (spec, mut rustc) = compiler::plugin_compiler(home)?;
    fs::create_dir_all(dist)?;
    let dist = dist.canonicalize()?;
    let stage = Stage::new(&dist)?;
    let output = dist.join(name);
    let filename = format!("{name}.so");
    let image = stage.0.join(&filename);
    rustc.env("PLUGIN_BUILD_NAME", name);
    if dependencies.is_some() {
        // Only dev builds disposable images. Keep release cfg and overflow
        // semantics while saving the optimizer pass on every edit.
        rustc.args([
            "-Copt-level=0",
            "-Cdebug-assertions=no",
            "-Coverflow-checks=no",
        ]);
    } else {
        rustc.arg(compiler::OPTIMIZE);
    }
    if !spec["contract"].is_null() {
        rustc.arg("--extern").arg(format!(
            "plugin_contracts={}",
            home.join(compiler::CONTRACT).display()
        ));
    }
    match cargo::Source::resolve(source, dependencies)? {
        cargo::Source::Cargo(project) => {
            project.build(home, &spec, &rustc, &image, dependencies, diagnostics)?
        }
        cargo::Source::File(source) => {
            if let Some(path) = dependencies {
                rustc.arg(format!("--emit=link,dep-info={}", path.display()));
            }
            rustc
                .args([
                    "--crate-type",
                    "dylib",
                    "--crate-name",
                    &name.replace('-', "_"),
                ])
                .arg(source)
                .arg("-o")
                .arg(&image);
            if let Some(messages) = diagnostics {
                let output = rustc.arg("--error-format=json").output()?;
                for line in output
                    .stderr
                    .split(|b| *b == b'\n')
                    .filter(|l| !l.is_empty())
                {
                    match serde_json::from_slice::<Value>(line) {
                        Ok(message) if message.is_object() => messages.push(message),
                        _ => eprintln!("{}", String::from_utf8_lossy(line)),
                    }
                }
                if !output.status.success() {
                    return Err(format!("rustc failed ({})", output.status).into());
                }
            } else {
                compiler::run(&mut rustc)?;
            }
        }
    }
    let declaration = describe(home, &image)?;
    let mut doc = Host::package_manifest(name, declaration.clone())?;
    doc["dylib"] =
        json!({"description":declaration,"compatibility":compiler::compatibility(&spec)?});
    if let Some(label) = label {
        doc["dylib"]["sourceId"] = json!(label);
    }
    let sha = manifest::bind(&image, &doc)?;
    // Validate the final file after binding the manifest. A compiler can
    // retain extra contracts even if they are absent from the declaration.
    dylib_loader::services::check_image(&image)?;
    doc["dylib"]["sha256"] = json!(sha);
    write_json(&stage.0.join("plugin.json"), &doc)?;
    let guard = files::lock(&dist)?;
    check_dir(&output)?;
    if output.try_exists()? {
        for file in fs::read_dir(&output)? {
            let file = file?;
            if !file.file_type()?.is_file()
                || (file.file_name() != filename.as_str() && file.file_name() != "plugin.json")
            {
                return Err(
                    format!("refusing to mix unrelated files into {}", output.display()).into(),
                );
            }
        }
        publish(&stage.0, &output, &[filename.clone(), "plugin.json".into()])?;
    } else {
        fs::rename(&stage.0, &output)?;
    }
    drop(guard);
    Ok(
        json!({"id":doc["id"], "name":name, "sha256":sha, "source_id":label,
        "image":output.join(filename).to_string_lossy(), "manifest":output.join("plugin.json").to_string_lossy(),
        "compatibility":doc["dylib"]["compatibility"]}),
    )
}

fn compare(spec: &Value, submitted: &Value) -> Result<()> {
    let mut expected = compiler::compatibility(spec)?;
    let fields = expected.as_object_mut().unwrap();
    let actual = submitted
        .as_object()
        .ok_or("invalid plugin.json compatibility fields")?;
    if !fields.keys().eq(actual.keys()) {
        return Err("invalid plugin.json compatibility fields".into());
    }
    if actual["contract"].is_null() {
        fields.insert("contract".into(), Value::Null);
    }
    let mismatches = fields
        .iter()
        .filter(|(key, value)| actual[*key] != **value)
        .map(|(key, _)| format!("{key} mismatch"))
        .collect::<Vec<_>>();
    if !mismatches.is_empty() {
        return Err(format!(
            "incompatible SDK or contract: {}. Compare {BIN} sdk-id on both machines and build with the target SDK",
            mismatches.join(", ")
        ).into());
    }
    Ok(())
}

// Commit the admission record last. The runtime independently verifies the
// exact bytes before activation. Preserve pre-existing files on I/O failures.
fn publish(stage: &Path, dest: &Path, files: &[String]) -> Result<()> {
    let backup = stage.join("previous");
    fs::create_dir(&backup)?;
    for name in files {
        let old = dest.join(name);
        if old.try_exists()? {
            regular(&old)?;
            fs::hard_link(old, backup.join(name))?;
        }
    }
    for (i, name) in files.iter().enumerate() {
        if let Err(e) = fs::rename(stage.join(name), dest.join(name)) {
            for prior in files.iter().take(i).rev() {
                let copy = backup.join(prior);
                if copy.try_exists()? {
                    fs::rename(copy, dest.join(prior))?;
                } else {
                    fs::remove_file(dest.join(prior))?;
                }
            }
            return Err(e.into());
        }
    }
    Ok(())
}

pub(super) struct Admission<'a> {
    pub home: &'a Path,
    pub dest: &'a Path,
    pub profile: &'a str,
    pub dist: &'a Path,
    pub sha: &'a str,
    pub shared: bool,
}

impl Admission<'_> {
    pub fn verify(&self, name: &str, install: bool, no_clobber: bool) -> Result<Value> {
        artifact(name)?;
        let package = self.dist.join(name);
        check_dir(&package)?;
        let mut doc = manifest::read(&package.join("plugin.json"))?;
        if doc["package"] != name {
            return Err(format!("plugin.json package must match {name}").into());
        }
        let native = doc["dylib"]
            .as_object_mut()
            .filter(|map| {
                map.len() == 3 + usize::from(map.contains_key("sourceId"))
                    && ["description", "compatibility", "sha256"]
                        .iter()
                        .all(|k| map.contains_key(*k))
            })
            .ok_or("missing or invalid plugin.json dylib metadata")?;
        let label = native
            .get("sourceId")
            .map(|id| source_id(id.as_str().ok_or("invalid source ID")?).map(str::to_owned))
            .transpose()?;
        if self.sha.len() != 64
            || !self
                .sha
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err("unapproved artifact digest".into());
        }
        if native.remove("sha256").unwrap() != self.sha {
            return Err("plugin.json does not match the approved .so".into());
        }
        compare(
            &compiler::check(self.home, false)?,
            &native["compatibility"],
        )?;
        let description = native["description"].clone();
        let id = description["name"]
            .as_str()
            .ok_or("invalid plugin.json description")?;
        if doc["id"] != id {
            return Err("invalid plugin.json description".into());
        }
        PluginSource::check_slot(self.dest, self.profile, id)?;
        let filename = format!("{name}.so");
        let stage = Stage::new(self.dest)?;
        let image = stage.0.join(&filename);
        // Hash our private copy. A concurrent writer in an incoming directory
        // cannot change what we will publish after the digest check.
        let mut source = regular(&package.join(&filename))?;
        if source.metadata()?.len() > 64 * 1024 * 1024 {
            return Err("plugin exceeds the host image budget".into());
        }
        let mut output = fs::File::create(&image)?;
        let copied = io::copy(
            &mut std::io::Read::take(&mut source, 64 * 1024 * 1024 + 1),
            &mut output,
        )?;
        drop(output);
        if copied > 64 * 1024 * 1024 || files::sha(&image)? != self.sha {
            return Err("unapproved artifact digest".into());
        }
        manifest::verify(&image, &manifest::binding(&doc)?)?;
        let contracts = dylib_loader::services::check_image(&image)?;
        doc.as_object_mut().unwrap().remove("dylib");
        // The portable manifest lists explicit declarations only. Discovery
        // grants belong to the local profile and cannot change this document.
        let public = Host::package_manifest(name, description.clone())?;
        if public != doc {
            return Err("plugin.json does not match the declaration".into());
        }
        let staged = if install {
            let record = format!("{name}.approved.json");
            let catalog = format!("{name}.plugin.json");
            write_json(&stage.0.join(&catalog), &public)?;
            let mut approval = json!({"description":description,"digest":self.sha,"shared":self.shared,"contracts":contracts});
            if let Some(label) = &label {
                approval["sourceId"] = json!(label);
            }
            write_json(&stage.0.join(&record), &approval)?;
            Some([filename, catalog, record])
        } else {
            None
        };
        // The early slot check is a preflight. Re-read the profile under
        // the same lock as profile imports and hold it through publication.
        let _guard = if install {
            files::lock(self.dest)?
        } else {
            files::lock_shared(self.dest)?
        };
        PluginSource::check_contracts(self.dest, self.profile, &description, &contracts)?;
        if let Some(staged) = staged {
            if no_clobber {
                for file in &staged {
                    match self.dest.join(file).symlink_metadata() {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                        Err(e) => return Err(e.into()),
                        Ok(_) => {
                            return Err(format!(
                                "artifact {name} already exists, choose a new build name"
                            )
                            .into());
                        }
                    }
                }
            }
            publish(&stage.0, self.dest, &staged)?;
        }
        Ok(
            json!({"name":name, "id":id, "profile":self.profile, "sha256":self.sha,
            "source_id":label,"installed":install}),
        )
    }
}

/// An explicit kit selection must never fall back to a same-named file in
/// the current workspace. The package still goes through check and install.
pub(super) fn standard(home: &Path, name: &str) -> Result<std::path::PathBuf> {
    artifact(name)?;
    let dir = home.join("standard").join(name);
    ["Cargo.toml", "src/lib.rs"]
        .map(|file| dir.join(file))
        .into_iter()
        .find(|file| file.is_file())
        .ok_or_else(|| format!("standard plugin {name} is not in this SDK").into())
}

pub(super) fn source(name: &str) -> Result<std::path::PathBuf> {
    ["plugins", ""]
        .iter()
        .flat_map(|p| ["Cargo.toml", "src/lib.rs"].map(|file| Path::new(p).join(name).join(file)))
        .chain([Path::new("sdk/interop").join(name).join("src/lib.rs")])
        .find(|p| p.is_file())
        .ok_or_else(|| format!("missing source for {name}, specify --src FILE").into())
}
