//! Local operator previews. No second lifecycle or application-specific policy.
//! Only the existing load path may register, start and publish a candidate.
#[cfg(feature = "bridge")]
use super::Engine;
use super::{
    Artifact, Host, LoadResult, Profile, Result,
    profile::{self, Approved, Row},
};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::Serialize;
use std::{fmt, fs, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

/// A build name alone is mutable. Retain the admitted digest with the selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ImageVersion {
    pub name: String,
    pub sha256: String,
    /// Optional opaque build input supplied by the author, not an authorization.
    pub source_id: Option<String>,
}

impl Approved {
    pub(super) fn version(&self, name: &str) -> ImageVersion {
        ImageVersion {
            name: name.to_owned(),
            sha256: self.digest.clone(),
            source_id: self.source_id.clone(),
        }
    }
}

/// Installation metadata is separate from live selection and next startup.
#[derive(Debug, Serialize)]
pub struct Inspection {
    pub id: String,
    pub current: Option<ImageVersion>,
    pub startup: Option<String>,
    pub versions: Vec<ImageVersion>,
}

/// Static preflight, not a reservation or a promise of successful startup.
#[derive(Debug, Serialize)]
pub struct LoadPlan {
    pub id: &'static str,
    pub current: Option<ImageVersion>,
    pub candidate: ImageVersion,
    pub action: &'static str,
    /// Currently selected direct consumers declaring a matching service key.
    /// Runtime discovery, events, transitive and remote calls are not included.
    pub declared_consumers: Vec<&'static str>,
    pub manifest: serde_json::Value,
    /// Valid only on this host, for this selection, approval and profile.
    pub token: String,
}

#[derive(Debug)]
pub struct StalePlan;
impl fmt::Display for StalePlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "stale load plan, inspect the current selection and plan again"
        )
    }
}
impl std::error::Error for StalePlan {}

/// The target changed before retirement reported an error. Do not replay.
#[derive(Debug)]
pub struct PublishedLoadError(pub(crate) Box<dyn std::error::Error + Send + Sync>);
impl fmt::Display for PublishedLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "selection published, inspect the host before continuing: {}",
            self.0
        )
    }
}
impl std::error::Error for PublishedLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

pub(super) struct Candidate {
    pub(super) id: &'static str,
    pub(super) approval: Approved,
    pub(super) row: Row,
    pub(super) image: Artifact,
    pub(super) owner: Option<&'static str>,
    pub(super) force_activation: bool,
    token: Option<String>,
}

impl Host {
    // Pair with the installer and profile writer. A conditional load retains
    // this shared lock until publication/retirement finishes. The operator
    // still exclusively controls this directory, including all approvals.
    fn read_installation(&self) -> Result<fs::File> {
        let source = self
            .source
            .as_ref()
            .ok_or("no plugin directory configured")?;
        let lock = fs::File::open(&source.directory)?;
        lock.try_lock_shared()
            .map_err(|e| format!("plugin directory is busy: {e}"))?;
        Ok(lock)
    }

    /// Enumerate local approvals for a slot. The selected version is captured
    /// at publication and does not follow later overwrites of an on-disk name.
    pub fn inspect(&self, id: &str) -> Result<Inspection> {
        let _read = self.read_installation()?;
        let source = self
            .source
            .as_ref()
            .ok_or("no plugin directory configured")?;
        let profile = Profile::read(&source.directory, &source.profile)?;
        // Operators may revoke admission before withdrawing a live selection.
        // Keep the same visibility as remove(), without admitting a new ID.
        let current = self.active.get(id).map(|s| s.version.clone());
        if current.is_none() {
            profile.slot(id)?;
        }
        let startup = profile
            .rows
            .get(id)
            .filter(|row| !row.disabled)
            .map(|row| row.name.clone());
        let mut versions = Vec::new();
        for entry in fs::read_dir(&source.directory)? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(name) = filename
                .to_str()
                .and_then(|s| s.strip_suffix(".approved.json"))
            else {
                continue;
            };
            if !profile::safe_name(name) || !entry.file_type()?.is_file() {
                continue;
            }
            let record = profile::approved(&source.directory, name)?;
            if record.description.name == id {
                versions.push(record.version(name));
            }
        }
        versions.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Inspection {
            id: id.into(),
            current,
            startup,
            versions,
        })
    }

    /// Read only local metadata and verify the image bytes. No plugin code runs.
    pub fn plan(&mut self, name: &str) -> Result<LoadPlan> {
        let _read = self.read_installation()?;
        if self.plan_nonce.is_none() {
            let mut bytes = [0; 32];
            SystemRandom::new()
                .fill(&mut bytes)
                .map_err(|_| "cannot initialize plan nonce")?;
            self.plan_nonce = Some(bytes);
        }
        let Candidate {
            id,
            approval,
            row,
            image,
            owner,
            token,
            ..
        } = self.candidate(name, None)?;
        let source = self
            .source
            .as_ref()
            .ok_or("no plugin directory configured")?;
        check_digest(
            &source.directory.join(format!("{name}.so")),
            &approval.digest,
        )?;
        if let Some(slot) = self.registered.get(id)
            && !row.groups.is_empty()
        {
            row.apply_groups(slot.registration.select(self.scope(), image.clone()))?;
        }
        let action = match self.active.get(id) {
            None => "load",
            Some(old)
                if old.image.same_input(&image)
                    && old.groups == row.groups
                    && old.owner == owner =>
            {
                "unchanged"
            }
            Some(_) => "replace",
        };
        let declared_consumers = self
            .registered
            .iter()
            .filter_map(|(&key, slot)| {
                let description = &slot.description;
                (key != id
                    && self.active.contains_key(key)
                    && description
                        .inject
                        .iter()
                        .chain(&description.optional)
                        .any(|client| {
                            approval
                                .description
                                .provide
                                .iter()
                                .any(|s| s.key == client.key)
                        }))
                .then_some(key)
            })
            .collect();
        let manifest = self.contracts.preview(
            id,
            approval.description.clone(),
            approval.contracts.as_deref().unwrap_or_default(),
            row.grants(&approval),
            name,
            "0.1.0",
        )?;
        Ok(LoadPlan {
            id,
            action,
            declared_consumers,
            manifest,
            candidate: approval.version(name),
            current: self.active.get(id).map(|s| s.version.clone()),
            token: token.expect("plan nonce initialized"),
        })
    }

    /// Check and submit within the same exclusive host operation. As for
    /// load(), retirement can report failure after the new selection was made.
    pub async fn load_if(&mut self, name: &str, token: &str) -> Result<LoadResult> {
        let _read = self.read_installation()?;
        let issued = self.plan_nonce.is_some();
        let result = self.load_selected(name, Some(token)).await;
        if issued && self.plan_nonce.is_none() {
            // The publication point clears the nonce *before* collection.
            result.map_err(|e| PublishedLoadError(e).into())
        } else {
            result
        }
    }

    pub(super) fn candidate(&self, name: &str, expected: Option<&str>) -> Result<Candidate> {
        if self.stopped {
            return Err("host already stopped".into());
        }
        let source = self
            .source
            .as_ref()
            .ok_or("no plugin directory configured")?;
        let bytes = profile::approval_bytes(&source.directory, name)?;
        let approval: Approved = serde_json::from_slice(&bytes)?;
        let mut hash = self.plan_nonce.map(|nonce| {
            let mut hash = digest::Context::new(&digest::SHA256);
            hash.update(&nonce);
            hash
        });
        let mut track = |bytes: &[u8]| {
            if let Some(hash) = &mut hash {
                hash.update(&(bytes.len() as u64).to_be_bytes());
                hash.update(bytes);
            }
        };
        track(name.as_bytes());
        track(&bytes);
        let mut profile = Profile::read_tracked(&source.directory, &source.profile, track)?;
        let token = hash.map(|hash| hex(&hash.finish()));
        if !super::rules::admit_plan(
            expected.is_some(),
            token.is_some(),
            expected == token.as_deref(),
        ) {
            return Err(StalePlan.into());
        }
        if expected.is_some() {
            // A no-op or a suspended slot may not reach the loader immediately.
            check_digest(
                &source.directory.join(format!("{name}.so")),
                &approval.digest,
            )?;
        }
        if self.execution != profile.execution {
            return Err("execution budget changed, restart the host".into());
        }
        #[cfg(feature = "bridge")]
        match (&self.kernel, &profile.bridge) {
            (Engine::Network(runtime), Some(spec)) if spec == &runtime.grants.spec => (),
            (Engine::Local(_), None) => (),
            _ => return Err("bridge configuration changed; restart the host".into()),
        }
        let id = profile.slot(&approval.description.name)?;
        let row = profile.rows.remove(id).expect("validated slot");
        let image = approval.artifact(&source.directory, name, row.config.as_ref())?;
        let discover = row.grants(&approval);
        let owner = row.owner.as_deref().map(|v| profile.slot(v)).transpose()?;
        #[cfg(feature = "bridge")]
        let force_activation = match &self.kernel {
            Engine::Network(runtime) => {
                if runtime.grants.spec.activation_owner(id).is_some() {
                    return Err("member-owned plugin requires its approved connection".into());
                }
                runtime.grants.check(id, &row, &approval.description)?
            }
            Engine::Local(_) => false,
        };
        #[cfg(not(feature = "bridge"))]
        let force_activation = false;
        #[cfg(feature = "bridge")]
        if let Engine::Network(running) = &self.kernel
            && self.active.get(id).is_some_and(|selected| {
                !selected.image.same_input(&image)
                    || selected.groups != row.groups
                    || selected.owner != owner
            })
        {
            running.check_planned_plugin_change(id)?;
        }
        if let Some(existing) = self.registered.get(id) {
            if existing.discover.as_deref() != discover {
                return Err(
                    "discovery grants changed; remove the plugin before reloading it".into(),
                );
            }
            if approval.description != existing.description {
                self.contracts
                    .validate_replacement(id, approval.description)?;
                return Err(
                    "incompatible plugin interface; review the new declaration first".into(),
                );
            }
            // An unchanged declaration may still hide a changed client type,
            // even when the profile disables all undeclared service lookups.
            existing
                .registration
                .validate_clients(approval.contracts.as_deref().unwrap_or_default())?;
        }
        Ok(Candidate {
            id,
            approval,
            row,
            image,
            owner,
            force_activation,
            token,
        })
    }
}

fn hex(hash: &digest::Digest) -> String {
    hash.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn check_digest(path: &Path, expected: &str) -> Result<()> {
    let image = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !image.metadata()?.is_file() {
        return Err("expected a regular image file".into());
    }
    let mut image = image.take(64 * 1024 * 1024 + 1);
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut buf = [0u8; 65536];
    loop {
        let n = image.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    if image.limit() == 0 || hex(&hash.finish()) != expected {
        return Err("image exceeds budget or does not match approved digest".into());
    }
    Ok(())
}
