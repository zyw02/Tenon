use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use aios_kernel::StartContext;
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;

use super::reachable::reachable;
use super::{Settings, Source};
use crate::Result;

const MAX_MANIFEST: u64 = 1024 * 1024;
const MAX_MODULES: usize = 4096;
const MAX_IMPORTS: usize = 16384;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    files: Vec<Module>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Module {
    path: PathBuf,
    sha256: String,
    #[serde(default)]
    imports: Vec<PathBuf>,
}

pub(super) struct Release {
    root: PathBuf,
    ids: BTreeMap<PathBuf, usize>,
    modules: Vec<Module>,
    imports: Vec<Vec<usize>>,
}

/// A plugin is identified by the paths and contents of its reachable files.
/// Absolute source locations never come from the release manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) root: PathBuf,
    pub(super) files: BTreeMap<PathBuf, String>,
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut result, "{byte:02x}").expect("format into String");
    }
    result
}

pub(super) fn absolute(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path.file_name().is_none()
        || path.to_str().is_none()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(format!(
            "code paths must be absolute and normalized: {}",
            path.display()
        )
        .into());
    }
    Ok(())
}

fn relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
    {
        return Err(format!("invalid relative module path: {}", path.display()).into());
    }
    Ok(())
}

// The publisher owns the input directory. It publishes regular files by rename.
// Never follow a link from the manifest into another directory.
pub(super) fn regular_file(path: &Path) -> Result<File> {
    absolute(path)?;
    for part in path.ancestors() {
        if fs::symlink_metadata(part)?.file_type().is_symlink() {
            return Err(format!("symlink in code path: {}", path.display()).into());
        }
    }
    if !path.is_file() {
        return Err(format!("expected regular code file: {}", path.display()).into());
    }
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err("code is not a regular file".into());
    }
    Ok(file)
}

impl Release {
    pub(super) fn read(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        regular_file(path)?
            .take(MAX_MANIFEST + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_MANIFEST {
            return Err("code manifest exceeds 1 MiB".into());
        }
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        if manifest.version != 1 || manifest.files.is_empty() || manifest.files.len() > MAX_MODULES
        {
            return Err("invalid code manifest version or file count".into());
        }
        let mut ids = BTreeMap::new();
        let mut edges = 0;
        for (index, module) in manifest.files.iter().enumerate() {
            relative(&module.path)?;
            edges += module.imports.len();
            if edges > MAX_IMPORTS
                || module.sha256.len() != 64
                || !module
                    .sha256
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            {
                return Err("invalid code manifest SHA-256 or import count".into());
            }
            let mut seen = BTreeSet::new();
            for import in &module.imports {
                relative(import)?;
                if !seen.insert(import) {
                    return Err("duplicate code import".into());
                }
            }
            if ids.insert(module.path.clone(), index).is_some() {
                return Err("duplicate code module".into());
            }
        }
        let mut imports = Vec::with_capacity(ids.len());
        for module in &manifest.files {
            let mut row = Vec::with_capacity(module.imports.len());
            for imported in &module.imports {
                let id = ids
                    .get(imported)
                    .ok_or_else(|| format!("undeclared code import: {}", imported.display()))?;
                row.push(*id);
            }
            imports.push(row);
        }
        Ok(Self {
            root: path.parent().expect("absolute manifest").to_owned(),
            ids,
            modules: manifest.files,
            imports,
        })
    }

    pub(super) fn closure(&self, entries: &[PathBuf]) -> Result<Plan> {
        let mut roots = vec![false; self.modules.len()];
        for entry in entries {
            let path = entry
                .strip_prefix(&self.root)
                .map_err(|_| "code entry outside release directory")?;
            let index = self
                .ids
                .get(path)
                .ok_or_else(|| format!("missing code entry: {}", path.display()))?;
            roots[*index] = true;
        }
        let visited = reachable(&roots, &self.imports).ok_or("invalid code import graph")?;
        let files = self
            .modules
            .iter()
            .zip(visited)
            .filter(|(_, selected)| *selected)
            .map(|(module, _)| (module.path.clone(), module.sha256.clone()))
            .collect();
        Ok(Plan {
            root: self.root.clone(),
            files,
        })
    }
}

fn transfer(path: &Path, mut output: impl Write, remaining: &mut u64) -> Result<String> {
    let mut input =
        regular_file(path).map_err(|e| format!("cannot read code {}: {e}", path.display()))?;
    let mut digest = digest::Context::new(&digest::SHA256);
    let mut buffer = [0; 32 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        *remaining = remaining
            .checked_sub(n as u64)
            .ok_or("code exceeds snapshot byte budget")?;
        digest.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    Ok(hex(digest.finish().as_ref()))
}

pub(super) fn hash_file(path: &Path, remaining: &mut u64) -> Result<String> {
    transfer(path, std::io::sink(), remaining)
}

impl Plan {
    pub(super) fn scan(
        source: &Source,
        release: Option<&Release>,
        budget: &mut u64,
    ) -> Result<Self> {
        if let Some(release) = release {
            return release.closure(&source.entries);
        }
        let [entry] = source.entries.as_slice() else {
            return Err("multiple local code files require a release manifest".into());
        };
        let root = entry.parent().ok_or("missing code parent")?.to_owned();
        let digest = hash_file(entry, budget)?;
        let files = BTreeMap::from([(entry.strip_prefix(&root)?.to_owned(), digest)]);
        Ok(Self { root, files })
    }

    pub(super) fn digest(&self) -> String {
        if self.files.len() == 1 {
            return self.files.first_key_value().expect("one module").1.clone();
        }
        let mut digest = digest::Context::new(&digest::SHA256);
        for (path, sha) in &self.files {
            let name = path.as_os_str().as_encoded_bytes();
            digest.update(&(name.len() as u64).to_le_bytes());
            digest.update(name);
            digest.update(sha.as_bytes());
        }
        hex(digest.finish().as_ref())
    }
}

/// One read-only copy per plugin version. A retired component may still perform
/// lazy imports, even after the host has advanced beyond its rollback window.
pub(crate) struct Image {
    pub(super) plan: Plan,
    directory: PathBuf,
    pub(super) bytes: u64,
}

impl Drop for Image {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.directory) {
            eprintln!(
                "cannot retire code snapshot {}: {error}",
                self.directory.display()
            );
        }
    }
}

impl Image {
    pub(super) fn stage(plan: Plan, settings: &Settings, budget: &mut u64) -> Result<Arc<Self>> {
        let mut nonce = [0u8; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "no random code directory nonce")?;
        let parent = settings.cache.clone().unwrap_or_else(std::env::temp_dir);
        let directory = parent.join(format!("aios-code-{}", hex(&nonce)));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        let mut image = Image {
            plan,
            directory,
            bytes: 0,
        };
        let initial = *budget;
        for (path, expected) in &image.plan.files {
            let target = image.directory.join(path);
            fs::create_dir_all(target.parent().expect("snapshot file"))?;
            let source = image.plan.root.join(path);
            let file = File::create_new(&target)?;
            let hash = transfer(&source, &file, budget)?;
            if &hash != expected {
                return Err(format!("code SHA-256 mismatch: {}", source.display()).into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if fs::metadata(source)?.permissions().mode() & 0o111 != 0 {
                    0o500
                } else {
                    0o400
                };
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
        }
        image.bytes = initial - *budget;
        Ok(Arc::new(image))
    }

    pub(crate) fn project(&self, source: &Path) -> Result<PathBuf> {
        let relative = source.strip_prefix(&self.plan.root)?;
        if !self.plan.files.contains_key(relative) {
            return Err("unmanaged code path in plugin activation".into());
        }
        Ok(self.directory.join(relative))
    }

    pub(crate) fn pin(self: &Arc<Self>, ctx: &mut StartContext<'_>) -> Result<()> {
        // Recheck the actual bytes on every activation, including a rollback.
        let mut remaining = self.bytes;
        for (path, expected) in &self.plan.files {
            if transfer(&self.directory.join(path), std::io::sink(), &mut remaining)? != *expected {
                return Err("code snapshot integrity check failed".into());
            }
        }
        let held = self.clone();
        ctx.defer(move |_| {
            drop(held);
            Ok(())
        });
        Ok(())
    }
}
