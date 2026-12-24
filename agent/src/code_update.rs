//! Host-side code publication. Only a successful kernel commit advances the
//! rollback window. The kernel sees the same configured component at every version.
mod files;
mod reachable;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use aios_kernel::{ComponentSelection, ComponentState, RegistrySnapshot};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Result;
pub(crate) use files::Image;
use files::{Plan, Release};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub manifest: Option<PathBuf>,
    pub cache: Option<PathBuf>,
    pub watch_ms: Option<u64>,
    pub max_bytes: Option<u64>,
    pub max_cache_bytes: Option<u64>,
    /// Fixed host libraries and bootstrap files outside a replaceable plugin.
    #[serde(default)]
    pub externals: Vec<PathBuf>,
}

impl Settings {
    fn budget(&self) -> u64 {
        self.max_bytes.unwrap_or(128 * 1024 * 1024)
    }

    fn cache_limit(&self) -> u64 {
        self.max_cache_bytes
            .unwrap_or_else(|| self.budget().saturating_mul(3))
    }
}

#[derive(PartialEq)]
pub(crate) enum Kind {
    Worker,
    Dsh,
    #[cfg(feature = "native-plugins")]
    Native,
}

pub struct Source {
    component: &'static str,
    entries: Vec<PathBuf>,
    kind: Kind,
}

impl Source {
    /// Register a library like any other versioned component. A rollback
    /// keeps the verified bytes, never a live loader handle or plugin object.
    #[cfg(feature = "native-plugins")]
    pub fn install_library(
        kernel: &aios_kernel::Kernel,
        manifest: aios_kernel::Manifest,
        path: PathBuf,
        start: impl Fn(
            &mut aios_kernel::StartContext<'_>,
            std::fs::File,
            &str,
        ) -> aios_kernel::StartResult
        + Send
        + Sync
        + 'static,
    ) -> Result<Self> {
        let source = Self::new(manifest.id, vec![path.clone()], Kind::Native)?;
        let mut batch = aios_kernel::ComponentBatch::new();
        batch.register_configured(manifest, move |ctx, image: &Arc<Image>| {
            image.pin(ctx)?;
            if image.plan.files.len() != 1 {
                return Err("unsupported: a native plugin must be a self-contained library".into());
            }
            let copy = std::fs::File::open(image.project(&path)?)?;
            start(ctx, copy, &image.plan.digest())
        })?;
        kernel.register_components(batch)?;
        Ok(source)
    }

    pub(crate) fn new(component: &'static str, entries: Vec<PathBuf>, kind: Kind) -> Result<Self> {
        for path in &entries {
            files::absolute(path)?;
        }
        Ok(Self {
            component,
            entries,
            kind,
        })
    }
}

#[derive(Clone)]
struct Version {
    image: Arc<Image>,
    selection: ComponentSelection<'static>,
}

/// A complete set of active hot plugins. Ordinary component selections are
/// unchanged. Every clone of a selection retains its kernel configuration identity.
#[derive(Clone)]
pub struct Versions {
    active: BTreeMap<&'static str, Version>,
    dsh: ComponentSelection<'static>,
}

impl Versions {
    pub(crate) fn select(&self, id: &'static str) -> ComponentSelection<'static> {
        self.active
            .get(id)
            .map(|version| version.selection.clone())
            .unwrap_or_else(|| ComponentSelection::new(id))
    }

    pub fn dsh_runtime(&self) -> ComponentSelection<'static> {
        self.dsh.clone()
    }

    fn plans(&self) -> Plans {
        self.active
            .iter()
            .map(|(&id, v)| (id, v.image.plan.clone()))
            .collect()
    }
}

type Plans = BTreeMap<&'static str, Plan>;
type Fingerprint = BTreeMap<&'static str, String>;

fn fingerprint(plans: &Plans) -> Fingerprint {
    plans
        .iter()
        .map(|(&id, plan)| (id, plan.digest()))
        .collect()
}

/// The host serializes configuration changes, file notifications and rollback.
/// In-flight calls continue to use their already admitted kernel generation.
pub struct CodeUpdates {
    settings: Settings,
    #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
    native: Option<aios_native::Loader>,
    sources: BTreeMap<&'static str, (String, Source)>,
    current: Versions,
    previous: Option<Versions>,
    observed: Option<Fingerprint>,
    last_error: Option<String>,
    images: Vec<Weak<Image>>,
    externals: BTreeMap<PathBuf, String>,
    restart_required: Vec<PathBuf>,
}

impl CodeUpdates {
    pub fn new(settings: Settings) -> Result<Self> {
        if let Some(path) = &settings.manifest {
            files::absolute(path)?;
        }
        if let Some(path) = &settings.cache
            && (!path.is_absolute() || !path.is_dir())
        {
            return Err("code cache must be an absolute directory".into());
        }
        if settings
            .watch_ms
            .is_some_and(|ms| !(50..=3_600_000).contains(&ms))
            || settings.budget() == 0
            || settings.cache_limit() == 0
        {
            return Err("invalid code watch interval or byte budget".into());
        }
        let mut externals = BTreeMap::new();
        let mut budget = settings.budget();
        for path in &settings.externals {
            if externals
                .insert(path.clone(), files::hash_file(path, &mut budget)?)
                .is_some()
            {
                return Err("duplicate fixed code dependency".into());
            }
        }
        Ok(Self {
            settings,
            #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
            native: None,
            sources: BTreeMap::new(),
            current: Versions {
                active: BTreeMap::new(),
                dsh: ComponentSelection::configured("dsh-runtime", ()),
            },
            previous: None,
            observed: None,
            last_error: None,
            images: Vec::new(),
            externals,
            restart_required: Vec::new(),
        })
    }

    pub fn interval(&self) -> Option<Duration> {
        self.settings.watch_ms.map(Duration::from_millis)
    }

    #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
    pub fn use_native_budget(&mut self, loader: aios_native::Loader) {
        self.native = Some(loader);
    }

    pub fn track(&mut self, id: String, source: Source) {
        self.sources.insert(source.component, (id, source));
    }

    /// Called only after successful unregistration of a detached component.
    pub fn forget(&mut self, component: &str) {
        self.sources.remove(component);
    }

    fn scan(&self, plugins: &BTreeSet<&'static str>) -> Result<Plans> {
        let release = self
            .settings
            .manifest
            .as_deref()
            .map(Release::read)
            .transpose()?;
        let mut budget = self.settings.budget();
        plugins
            .iter()
            .map(|&id| {
                let (name, source) = &self.sources[id];
                let plan = Plan::scan(source, release.as_ref(), &mut budget)
                    .map_err(|e| format!("plugin {name}: {e}"))?;
                Ok((id, plan))
            })
            .collect()
    }

    fn check_externals(&mut self) -> Result<()> {
        let mut budget = self.settings.budget();
        self.restart_required = self
            .externals
            .iter()
            .filter_map(|(path, original)| {
                let actual = files::hash_file(path, &mut budget);
                (!actual.is_ok_and(|digest| &digest == original)).then(|| path.clone())
            })
            .collect();
        if let Some(path) = self.restart_required.first() {
            return Err(format!(
                "restart_required: fixed code changed or unavailable: {}",
                path.display()
            )
            .into());
        }
        Ok(())
    }

    fn cache_bytes(&self) -> u64 {
        self.images
            .iter()
            .filter_map(Weak::upgrade)
            .map(|i| i.bytes)
            .sum()
    }

    fn prepare(&mut self, plans: Plans) -> Result<Versions> {
        #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
        if let Some(loader) = &self.native {
            let mut changes = BTreeMap::new();
            for (id, plan) in &plans {
                let (name, source) = &self.sources[id];
                if source.kind == Kind::Native
                    && self
                        .current
                        .active
                        .get(id)
                        .is_none_or(|old| old.image.plan != *plan)
                {
                    use std::os::unix::fs::PermissionsExt;
                    let entry = &source.entries[0];
                    let dir = entry.parent().ok_or("missing native plugin directory")?;
                    let file = files::regular_file(entry)?.metadata()?;
                    if (dir.metadata()?.permissions().mode() | file.permissions().mode()) & 0o022
                        != 0
                    {
                        return Err(format!(
                            "native library {name} or its directory is writable by other users"
                        )
                        .into());
                    }
                    changes.insert(name.as_str(), file.len());
                }
            }
            loader.check_capacity(&changes)?;
        }
        self.images.retain(|image| image.strong_count() > 0);
        let mut space = self
            .settings
            .cache_limit()
            .saturating_sub(self.cache_bytes());
        let mut budget = self.settings.budget();
        let mut active = BTreeMap::new();
        let mut shared = BTreeMap::new();
        for plan in plans.values() {
            for (path, hash) in &plan.files {
                let absolute = plan.root.join(path);
                if self.externals.contains_key(&absolute) {
                    return Err("fixed code dependencies cannot be hot-replaced".into());
                }
                if shared
                    .insert(absolute, hash)
                    .is_some_and(|prior| prior != hash)
                {
                    return Err("shared code versions disagree; reload active plugins first".into());
                }
            }
        }
        let mut changed_dsh = self
            .current
            .active
            .keys()
            .any(|id| !plans.contains_key(id) && self.sources[id].1.kind == Kind::Dsh);
        for (id, plan) in plans {
            let version = match self.current.active.get(id) {
                Some(old) if old.image.plan == plan => {
                    budget = budget
                        .checked_sub(old.image.bytes)
                        .ok_or("code exceeds snapshot byte budget")?;
                    old.clone()
                }
                _ => {
                    let (name, source) = &self.sources[id];
                    let mut available = space.min(budget);
                    let image = Image::stage(plan, &self.settings, &mut available)
                        .map_err(|e| format!("plugin {name}: {e}"))?;
                    self.images.push(Arc::downgrade(&image));
                    space -= image.bytes;
                    budget -= image.bytes;
                    changed_dsh |= source.kind == Kind::Dsh;
                    Version {
                        selection: ComponentSelection::configured(id, image.clone()),
                        image,
                    }
                }
            };
            active.insert(id, version);
        }
        // Node caches imports for the lifetime of a runtime. Replace that cache
        // along with the DSH cohort. Ordinary worker changes reuse it.
        let dsh = if changed_dsh {
            ComponentSelection::configured("dsh-runtime", ())
        } else {
            self.current.dsh.clone()
        };
        Ok(Versions { active, dsh })
    }

    /// Profile changes retain the selected versions of existing plugins. A
    /// rollback must never reintroduce a plugin removed by a later layout.
    pub fn assemble(
        &mut self,
        components: impl Iterator<Item = &'static str>,
        publish: impl FnOnce(&Versions) -> Result<u64>,
    ) -> Result<u64> {
        let requested: BTreeSet<_> = components
            .filter(|id| self.sources.contains_key(id))
            .collect();
        if requested.iter().eq(self.current.active.keys()) {
            return publish(&self.current);
        }
        let added = requested
            .iter()
            .filter(|id| !self.current.active.contains_key(**id))
            .copied()
            .collect::<BTreeSet<_>>();
        let mut plans = self.current.plans();
        plans.retain(|id, _| requested.contains(id));
        if !added.is_empty() {
            self.check_externals()?;
            plans.extend(self.scan(&added)?);
        }
        let next = self.prepare(plans)?;
        let revision = publish(&next)?;
        self.current = next;
        self.previous = None;
        self.observed = Some(fingerprint(&self.current.plans()));
        self.last_error = None;
        Ok(revision)
    }

    fn changed(&self, plans: &Plans) -> Vec<String> {
        plans
            .iter()
            .filter(|(id, plan)| self.current.active[*id].image.plan != **plan)
            .map(|(id, _)| self.sources[id].0.clone())
            .collect()
    }

    /// No callback and no revision increment for a byte-identical release.
    /// Suppress a rejected or rolled-back build on automatic polls. Explicit
    /// retries are always allowed, including after a transient startup failure.
    pub fn reload(
        &mut self,
        revision: u64,
        automatic: bool,
        publish: impl FnOnce(&Versions) -> Result<u64>,
    ) -> Result<(u64, Vec<String>)> {
        self.check_externals()?;
        if self.current.active.is_empty() {
            if automatic {
                return Ok((revision, vec![]));
            }
            return Err(
                "unsupported: no active reloadable plugin; built-in code requires restart".into(),
            );
        }
        let attempt = (|| {
            let requested = self.current.active.keys().copied().collect();
            let plans = self.scan(&requested)?;
            let key = fingerprint(&plans);
            let changed = self.changed(&plans);
            if changed.is_empty() {
                self.observed = Some(key);
                self.last_error = None;
                return Ok((revision, vec![]));
            }
            if automatic && self.observed.as_ref() == Some(&key) {
                return Ok((revision, vec![]));
            }
            let next = self.prepare(plans)?;
            self.observed = Some(key);
            let revision = publish(&next)?;
            self.previous = Some(std::mem::replace(&mut self.current, next));
            self.last_error = None;
            Ok((revision, changed))
        })();
        if let Err(error) = &attempt {
            self.last_error = Some(format!("{error}"));
        }
        attempt
    }

    pub fn rollback(
        &mut self,
        publish: impl FnOnce(&Versions) -> Result<u64>,
    ) -> Result<(u64, Vec<String>)> {
        self.check_externals()?;
        let previous = self
            .previous
            .as_ref()
            .ok_or("no prior code release for this layout")?;
        let changed = self.changed(&previous.plans());
        let revision = publish(previous)?;
        self.observed = Some(fingerprint(&self.current.plans()));
        self.current = self.previous.take().expect("approved rollback");
        self.last_error = None;
        Ok((revision, changed))
    }

    pub fn inspect(&self, snapshot: &RegistrySnapshot) -> Value {
        let withdrawn: BTreeSet<_> = snapshot
            .components
            .iter()
            .filter(|item| item.state == ComponentState::Withdrawn)
            .map(|item| item.component)
            .collect();
        self.report(snapshot.revision(), &withdrawn)
    }

    fn report(&self, revision: u64, withdrawn: &BTreeSet<&'static str>) -> Value {
        let hashes = |versions: &Versions| {
            versions
                .active
                .iter()
                .map(|(id, v)| (self.sources[id].0.as_str(), v.image.plan.digest()))
                .collect::<BTreeMap<_, _>>()
        };
        let mut active = hashes(&self.current);
        let mut unavailable = BTreeMap::new();
        for id in withdrawn {
            if let Some((name, _)) = self.sources.get(id)
                && let Some(hash) = active.remove(name.as_str())
            {
                unavailable.insert(name, hash);
            }
        }
        json!({
            "revision": revision,
            "active": active,
            "withdrawn": unavailable,
            "previous": self.previous.as_ref().map(hashes),
            "watch_ms": self.settings.watch_ms,
            "last_error": self.last_error,
            "restart_required": self.restart_required,
            "cache_bytes": self.cache_bytes(),
            "max_cache_bytes": self.settings.cache_limit(),
        })
    }
}

#[cfg(test)]
mod tests;
