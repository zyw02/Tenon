use dylib_loader::{
    Artifact,
    services::{Contracts, Deployment, Description, Plugin, Shape},
};
use plugin_sdk::{Manifest, ManifestExt, Result, host};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

/// A trusted local directory of images, approval records and profiles.
/// The path and profile are fixed for the lifetime of a host.
#[derive(Debug)]
pub struct PluginSource {
    pub(super) directory: PathBuf,
    pub(super) profile: String,
}

impl PluginSource {
    /// Only simple names can identify a local profile.
    pub fn valid_profile(name: &str) -> bool {
        safe_name(name)
    }

    /// Validate the profile structure and policy without activating plugins.
    pub fn check_profile(directory: &Path, profile: &str) -> Result<()> {
        if !safe_name(profile) {
            return Err("invalid profile name".into());
        }
        let rows = Profile::read(directory, profile)?;
        for (id, row) in &rows.rows {
            row.check_policy(rows.slot(id)?)?;
        }
        Ok(())
    }
    /// Check the operator's admission list without opening any plugin.
    pub fn check_slot(directory: &Path, profile: &str, id: &str) -> Result<()> {
        Self::admission_profile(directory, profile, id).map(drop)
    }

    /// Validate an image's contracts against the selected profile without
    /// loading it or publishing anything into a running host's catalog.
    pub fn check_contracts(
        directory: &Path,
        profile: &str,
        declaration: &Value,
        compiled: &[Shape],
    ) -> Result<()> {
        let spec = Description::deserialize(declaration)?;
        let (rows, id) = Self::admission_profile(directory, profile, &spec.name)?;
        super::Host::initial_contracts()?.preview(
            id,
            spec,
            compiled,
            rows.rows[id].discover.as_deref(),
            id,
            "0.1.0",
        )?;
        Ok(())
    }

    fn admission_profile(
        directory: &Path,
        profile: &str,
        id: &str,
    ) -> Result<(Profile, &'static str)> {
        if !safe_name(profile) {
            return Err("invalid profile name".into());
        }
        let rows = Profile::read(directory, profile)
            .map_err(|e| format!("cannot read profile {profile}: {e}"))?;
        let id = rows
            .slot(id)
            .map_err(|_| format!("unknown slot {id} in profile {profile}"))?;
        rows.rows[id].check_policy(id)?;
        Ok((rows, id))
    }

    /// Bind an existing application-controlled directory and a profile name.
    /// The profile is read at startup, then checked again for each load.
    ///
    /// # Safety
    /// Only a trusted operator may write this directory, its referenced files
    /// and approval records, including during hot replacement. Each approval
    /// must cover the exact SDK, compiler, target, allocator and unload rules
    /// of the running host. Shared images must additionally avoid private TLS,
    /// detached jobs and callbacks. A digest alone cannot make native code safe.
    pub unsafe fn trusted(directory: impl AsRef<Path>, profile: &str) -> Result<Self> {
        if !safe_name(profile) {
            return Err("invalid profile name".into());
        }
        let directory = fs::canonicalize(directory)?;
        if !directory.is_dir() {
            return Err("expected a trusted plugin directory".into());
        }
        Ok(Self {
            directory,
            profile: profile.to_owned(),
        })
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Approved {
    pub(super) digest: String,
    #[serde(default, rename = "sourceId", deserialize_with = "present")]
    pub(super) source_id: Option<String>,
    pub(super) description: Description,
    #[serde(default, deserialize_with = "present")]
    pub(super) contracts: Option<Vec<Shape>>,
    shared: bool,
    #[serde(default)]
    config: String,
}
pub(crate) const DEFAULT_PROFILE: &str = "lab";

pub(super) struct Profile {
    pub(super) execution: Option<Execution>,
    pub(super) rows: BTreeMap<String, Row>,
    #[cfg(feature = "bridge")]
    pub(super) bridge: Option<super::network::Spec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    plugins: Vec<Row>,
    execution: Option<Execution>,
    #[cfg(feature = "bridge")]
    bridge: Option<super::network::Spec>,
}

/// An explicit, host-wide budget for ctx.task_scope().spawn_blocking().
/// Images cannot create a second pool or change a running host's limits.
#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Execution {
    blocking_workers: NonZeroUsize,
    queue_capacity: usize,
    queue_bytes: usize,
    timeout_ms: Option<u64>,
}

impl Execution {
    pub(super) fn limits(self) -> Result<host::BlockingLimits> {
        let queue = host::QueueLimits::new(self.queue_capacity, self.queue_bytes)?;
        let mut limits = host::BlockingLimits::new(self.blocking_workers, queue);
        if let Some(ms) = self.timeout_ms {
            if !(1..=86_400_000).contains(&ms) {
                return Err("invalid execution timeout".into());
            }
            limits = limits.with_timeout(Duration::from_millis(ms));
        }
        Ok(limits)
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct GroupBinding {
    service: String,
    name: String,
    members: Vec<String>,
}

// Only omission selects the default. Preserve an explicit JSON null.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub(super) id: String,
    pub(super) name: String,
    #[serde(default, deserialize_with = "present")]
    pub(super) config: Option<Value>,
    #[serde(default)]
    pub(super) disabled: bool,
    #[serde(default, deserialize_with = "present")]
    pub(super) discover: Option<Vec<String>>,
    #[serde(default)]
    pub(super) groups: Vec<GroupBinding>,
    #[serde(default)]
    pub(super) owner: Option<String>,
    pub(super) scheduling: Option<Value>,
    // A local activation choice, never part of a plugin's declaration.
    #[serde(default, rename = "adaptiveAdmission")]
    adaptive_admission: bool,
}

impl Row {
    pub(super) fn channel(&self) -> Result<Option<host::ChannelLimits>> {
        let Some(policy) = &self.scheduling else {
            if self.adaptive_admission {
                return Err("adaptiveAdmission requires a scheduling budget".into());
            }
            return Ok(None);
        };
        let limits = plugin_sdk::policy::product(policy)?;
        Ok(Some(if self.adaptive_admission {
            limits.with_adaptive_admission()?
        } else {
            limits
        }))
    }

    fn check_policy(&self, slot: &'static str) -> Result<()> {
        if let Some(patterns) = &self.discover {
            Manifest::new(slot).allow_discovery(patterns)?;
        }
        self.channel()?;
        Ok(())
    }

    // Old approvals predate scoped discovery. An empty contracts array is
    // a current approval, distinct from a missing field in an old record.
    pub(super) fn grants(&self, approval: &Approved) -> Option<&[String]> {
        match (self.discover.as_deref(), &approval.contracts) {
            (None, None) => Some(&[]),
            (grants, _) => grants,
        }
    }

    pub(super) fn resolve(
        &self,
        catalog: &Contracts,
        id: &'static str,
        approval: &Approved,
    ) -> Result<Plugin> {
        catalog.resolve_with_discovery(
            id,
            approval.description.clone(),
            approval.contracts.as_deref().unwrap_or_default(),
            self.grants(approval),
        )
    }

    pub(super) fn apply_groups(&self, mut deployment: Deployment) -> Result<Deployment> {
        let mut seen = BTreeSet::new();
        for group in &self.groups {
            if !seen.insert((&group.service, &group.name)) {
                return Err("duplicate group binding".into());
            }
            deployment = deployment.bind_group(&group.service, &group.name, &group.members)?;
        }
        Ok(deployment)
    }
}

impl Profile {
    pub(super) fn read(directory: &Path, profile: &str) -> Result<Self> {
        Self::read_tracked(directory, profile, |_| {})
    }

    // Record the actual bytes used for admission. Reopening the profile
    // afterwards could bind a plan to a different import.
    pub(super) fn read_tracked(
        directory: &Path,
        profile: &str,
        mut track: impl FnMut(&[u8]),
    ) -> Result<Self> {
        let directory = directory.join("profiles").join(profile);
        let current = directory.join("profile.json");
        let legacy = !current.try_exists()?;
        let path = if legacy {
            directory.join("cordis.json")
        } else {
            current
        };
        match fs::read(path) {
            Ok(bytes) => {
                track(if legacy { b"cordis" } else { b"profile" });
                track(&bytes);
                let document = if bytes.iter().find(|c| !c.is_ascii_whitespace()) == Some(&b'{') {
                    serde_json::from_slice::<Document>(&bytes)?
                } else {
                    Document {
                        plugins: serde_json::from_slice(&bytes)?,
                        execution: None,
                        #[cfg(feature = "bridge")]
                        bridge: None,
                    }
                };
                if let Some(execution) = document.execution {
                    execution.limits()?;
                }
                let mut rows = BTreeMap::new();
                for mut row in document.plugins {
                    if legacy && row.discover.is_none() {
                        row.discover = Some(Vec::new());
                    }
                    // Discovery grants form a set. Reordering a profile must
                    // not force a live caller to drop its existing bindings.
                    if let Some(grants) = &mut row.discover {
                        grants.sort_unstable();
                        grants.dedup();
                    }
                    let id = row.id.clone();
                    if !safe_name(&row.name) || rows.insert(id, row).is_some() {
                        return Err("invalid profile entry or duplicate plugin id".into());
                    }
                }
                for id in rows.keys() {
                    let mut current = id;
                    let mut seen = BTreeSet::new();
                    while let Some(parent) = rows
                        .get(current)
                        .ok_or("unknown child owner")?
                        .owner
                        .as_ref()
                    {
                        if !seen.insert(current) {
                            return Err("child owner cycle".into());
                        }
                        current = parent;
                    }
                }
                let profile = Self {
                    rows,
                    execution: document.execution,
                    #[cfg(feature = "bridge")]
                    bridge: document.bridge,
                };
                #[cfg(feature = "bridge")]
                if let Some(bridge) = &profile.bridge {
                    bridge.validate(&profile)?;
                }
                return Ok(profile);
            }
            Err(error)
                if profile == DEFAULT_PROFILE && error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        // Keep previously prepared runtimes readable.
        let bytes = fs::read(directory.join("allowed-plugins.json"))?;
        track(b"allowed-plugins");
        track(&bytes);
        let ids: BTreeSet<String> = serde_json::from_slice(&bytes)?;
        let mut rows: BTreeMap<_, _> = ids
            .into_iter()
            .map(|id| {
                (
                    id,
                    Row {
                        disabled: true,
                        // Legacy admission lists have no way to express restrictions.
                        discover: Some(Vec::new()),
                        ..Row::default()
                    },
                )
            })
            .collect();
        match fs::read(directory.join("service-channels.json")) {
            Ok(bytes) => {
                track(&bytes);
                let policies: BTreeMap<String, Value> = serde_json::from_slice(&bytes)?;
                for (id, policy) in policies {
                    rows.get_mut(&id).ok_or("unapproved plugin id")?.scheduling = Some(policy);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        Ok(Self {
            rows,
            execution: None,
            #[cfg(feature = "bridge")]
            bridge: None,
        })
    }

    pub(super) fn slot(&self, id: &str) -> Result<&'static str> {
        if !self.rows.contains_key(id) {
            return Err("unapproved plugin id".into());
        }
        slot(id)
    }
}
// Kernel manifests use static IDs. Retain only explicitly admitted product
// IDs for the life of the process, without leaking arbitrary input strings.
// Different embedded hosts can admit different names concurrently.
static SLOTS: [OnceLock<String>; 256] = [const { OnceLock::new() }; 256];
pub(super) fn slot(name: &str) -> Result<&'static str> {
    if name.len() > 128
        || name.trim().is_empty()
        || name.split_whitespace().count() != 1
        || name.trim() != name
    {
        return Err("unapproved plugin id".into());
    }
    for cell in &SLOTS {
        // Another host may have won this cell with a different name.
        let id = cell.get_or_init(|| name.to_owned());
        if id == name {
            return Ok(id.as_str());
        }
    }
    Err("host plugin ID budget exhausted".into())
}
pub(crate) fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub(super) fn approved(dir: &Path, name: &str) -> Result<Approved> {
    Ok(serde_json::from_slice(&approval_bytes(dir, name)?)?)
}

pub(super) fn approval_bytes(dir: &Path, name: &str) -> Result<Vec<u8>> {
    if !safe_name(name) {
        return Err("invalid local artifact name".into());
    }
    Ok(fs::read(dir.join(format!("{name}.approved.json")))?)
}

impl Approved {
    pub(super) fn artifact(
        &self,
        dir: &Path,
        name: &str,
        config: Option<&Value>,
    ) -> Result<Artifact> {
        let mut hash = [0u8; 32];
        if !self.digest.is_ascii() || self.digest.len() != 64 {
            return Err("invalid digest".into());
        }
        for (i, b) in hash.iter_mut().enumerate() {
            *b = u8::from_str_radix(&self.digest[2 * i..2 * i + 2], 16)?;
        }
        // SAFETY: the operator exclusively controls the approval directory and
        // has reviewed the approved plugins for this SDK, build and allocator.
        // Third-party uploads must never be allowed to write approval records.
        let mut image = unsafe {
            Artifact::approved_with_profile(
                dir.join(format!("{name}.so")),
                hash,
                &self.config,
                config,
            )
        };
        if self.contracts.is_none() {
            image = image.name_grants_only();
        }
        if self.shared {
            // SAFETY: the extra approval covers cooperative work, no TLS or jobs.
            image = unsafe { image.allow_shared() };
        }
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::slot;
    use std::{sync::Barrier, thread};

    #[test]
    fn adaptive_admission_requires_an_explicit_singleton_budget() {
        use serde_json::json;
        let parse = |value| serde_json::from_value::<super::Row>(value);
        let mut row = json!({"id":"p", "name":"p"});
        assert!(parse(row.clone()).unwrap().channel().unwrap().is_none());
        for invalid in [json!(null), json!(1), json!("true")] {
            row["adaptiveAdmission"] = invalid;
            assert!(parse(row.clone()).is_err());
        }
        row["adaptiveAdmission"] = json!(true);
        assert!(parse(row.clone()).unwrap().check_policy("p").is_err());
        row["scheduling"] = json!({
            "maxInFlight": 4096, "queueCapacity": 0, "queueBytes": 0,
            "timeoutMs": 5000, "replicas": {"min":1,"max":1}, "scaling":"fixed"
        });
        assert!(parse(row.clone()).unwrap().channel().unwrap().is_some());
        row["scheduling"]["replicas"] = json!({"min":2,"max":2});
        assert!(parse(row.clone()).unwrap().check_policy("p").is_err());
        row["adaptiveAdmission"] = json!(false);
        assert!(parse(row).unwrap().channel().unwrap().is_some());
    }

    #[test]
    fn a_null_profile_config_is_an_explicit_override() {
        let config = |json: &str| serde_json::from_str::<super::Row>(json).unwrap().config;
        assert_eq!(config(r#"{"id":"a","name":"a"}"#), None);
        assert_eq!(
            config(r#"{"id":"a","name":"a","config":null}"#),
            Some(serde_json::Value::Null)
        );
    }

    #[test]
    fn only_an_omitted_discover_uses_scope_visibility() {
        let parse = |extra: &str| {
            serde_json::from_str::<super::Row>(&format!(
                r#"{{"id":"reader","name":"reader"{extra}}}"#
            ))
        };
        assert_eq!(parse("").unwrap().discover, None);
        assert_eq!(parse(r#","discover":[]"#).unwrap().discover, Some(vec![]));
        assert_eq!(
            parse(r#","discover":["echo"]"#).unwrap().discover,
            Some(vec!["echo".into()])
        );
        for bad in [
            r#","discover":null"#,
            r#","discover":false"#,
            r#","discover":"echo""#,
        ] {
            assert!(parse(bad).is_err());
        }
    }

    #[test]
    fn concurrent_hosts_never_get_another_profiles_component_id() {
        let barrier = Barrier::new(4);
        thread::scope(|scope| {
            for host in 0..4 {
                let start = &barrier;
                scope.spawn(move || {
                    start.wait();
                    for i in 0..16 {
                        let name = format!("test-{host}-{i}");
                        let id = slot(&name).unwrap();
                        assert_eq!(id, name);
                        assert!(std::ptr::eq(id, slot(&name).unwrap()));
                    }
                });
            }
        });
    }
}
