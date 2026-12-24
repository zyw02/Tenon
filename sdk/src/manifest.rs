//! Export the native declarations, without running a plugin or loading its code.
use crate::{Contract, Event, Manifest, Result, ServicePolicy};
use kernel::{Service, ServiceKey, TopicContract, TopicId};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// An assembly hint. The product still decides which services can be inherited.
#[derive(Default, Clone, Copy, Debug)]
pub enum Scope {
    #[default]
    Local,
    Inheritable,
}

/// Only a decision or a continuation can occupy a Hook slot.
pub trait HookMode {}
impl HookMode for crate::events::Bail {}
impl HookMode for crate::events::Serial {}
impl HookMode for crate::events::Waterfall {}
impl HookMode for crate::events::AsyncWaterfall {}

#[derive(Default, Clone)]
struct Description {
    name: Option<&'static str>,
    entry: Option<&'static str>,
    scope: Scope,
    inject: BTreeMap<&'static str, Value>,
    intercept: BTreeMap<&'static str, bool>,
    hooks: BTreeMap<TopicId, Option<String>>,
    invalid: Option<&'static str>,
}
fn describe(manifest: Manifest, f: impl FnOnce(&mut Description)) -> Manifest {
    let mut data = manifest
        .sdk_descriptor::<Description>()
        .cloned()
        .unwrap_or_default();
    f(&mut data);
    manifest.with_sdk_descriptor(data)
}

/// Portable metadata. Import this trait or the prelude with the wire feature.
pub trait ManifestExt: Sized {
    /// Host-only authorization for services learned after this plugin was built.
    /// Never serialized into the plugin's portable self-description.
    fn allow_discovery(self, grants: &[String]) -> Result<Self>;
    fn name(self, name: &'static str) -> Self;
    fn entry(self, entry: &'static str) -> Self;
    fn scope(self, scope: Scope) -> Self;
    /// P carries both the target service and the typed merge rule.
    fn inject_with<P: ServicePolicy>(self, minor: u16, value: P::Value) -> Self
    where
        P::Service: Contract,
        P::Value: Eq + serde::Serialize;
    fn intercept<S: Contract>(self, enabled: bool) -> Self;
    fn hooks<E: Event>(self) -> Self
    where
        E::Mode: HookMode;
    fn hook_phase<E: Event>(self, phase: &'static str) -> Self
    where
        E::Mode: HookMode;
}
impl ManifestExt for Manifest {
    fn allow_discovery(self, grants: &[String]) -> Result<Self> {
        Ok(self.allow_service_discovery::<crate::discovery::IncrementalServiceService>(grants)?)
    }
    fn name(self, name: &'static str) -> Self {
        describe(self, |d| d.name = Some(name))
    }
    fn entry(self, entry: &'static str) -> Self {
        describe(self, |d| d.entry = Some(entry))
    }
    fn scope(self, scope: Scope) -> Self {
        describe(self, |d| d.scope = scope)
    }
    fn inject_with<P: ServicePolicy>(self, minor: u16, value: P::Value) -> Self
    where
        P::Service: Contract,
        P::Value: Eq + serde::Serialize,
    {
        let encoded = serde_json::to_value(&value);
        // Cordis retains a null entry as a required dependency, but does
        // not pass it to the service's intercept merge function.
        let manifest = if matches!(encoded, Ok(Value::Null)) {
            self.inject::<P::Service>(minor)
        } else {
            self.inject_policy::<P>(minor, value)
        };
        describe(manifest, |d| match encoded {
            Ok(v) => {
                d.inject.insert(P::Service::ID.name, v);
            }
            Err(_) => d.invalid = Some("injection metadata is not JSON"),
        })
    }
    fn intercept<S: Contract>(self, enabled: bool) -> Self {
        describe(self, |d| {
            d.intercept.insert(S::ID.name, enabled);
        })
    }
    fn hooks<E: Event>(self) -> Self
    where
        E::Mode: HookMode,
    {
        describe(self.observes::<E>(), |d| {
            d.hooks.insert(E::ID, None);
        })
    }
    fn hook_phase<E: Event>(self, phase: &'static str) -> Self
    where
        E::Mode: HookMode,
    {
        describe(self.observes::<E>(), |d| {
            d.hooks.insert(E::ID, Some(phase.into()));
        })
    }
}

/// Record portable metadata for a dynamically admitted Hook. The host has already
/// checked the mode and phase against its contract catalog.
#[doc(hidden)]
pub fn hook_contract(manifest: Manifest, contract: TopicContract, phase: Option<&str>) -> Manifest {
    describe(manifest.observes_contract(contract), |d| {
        d.hooks.insert(contract.id(), phase.map(str::to_owned));
    })
}

fn identifier(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn entry(
    key: ServiceKey,
    minor: u16,
    contract: Option<(u16, &'static [&'static str])>,
    field: &str,
) -> Result<Value> {
    let Some((v, methods)) = contract else {
        return Err("contract missing #[service]".into());
    };
    if key.service.name.trim().is_empty()
        || minor != v
        || methods.is_empty()
        || methods.iter().any(|m| !identifier(m))
        || key.name.is_some_and(|v| !identifier(v))
    {
        return Err("contract version, method or name differs from the service declaration".into());
    }
    let mut item = json!({"key":key.service.name,"methods":methods});
    item[field] = json!(format!("{}.{minor}", key.service.major));
    if let Some(name) = key.name {
        item["name"] = json!(name);
    }
    Ok(item)
}
fn event(contract: &TopicContract) -> Value {
    json!({"topic":contract.id().name,"version":format!("{}.{}",contract.id().major,contract.minor)})
}
/// Render the portable 0.2 subset of a native SDK declaration. Unsupported
/// host-only policies are rejected instead of silently removing requirements.
pub fn plugin_json(manifest: &Manifest, package: &str, version: &str) -> Result<Value> {
    if !identifier(manifest.id)
        || package.trim().is_empty()
        || version.split('.').count() != 3
        || !version.split('.').all(|s| {
            !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit())
                && (s == "0" || !s.starts_with('0'))
        })
    {
        return Err("expected an id, package and MAJOR.MINOR.PATCH".into());
    }
    if manifest.has_service_schedule()
        || manifest.observes_lifecycle
        || !manifest.writes_settings.is_empty()
        || !manifest.reads_settings.is_empty()
    {
        return Err("host-only declarations are not portable".into());
    }
    let default = Description::default();
    let info = manifest.sdk_descriptor::<Description>().unwrap_or(&default);
    if let Some(e) = info.invalid {
        return Err(e.into());
    }
    let entry_name = info.entry.unwrap_or(manifest.id);
    if entry_name.trim().is_empty() || info.intercept.keys().any(|k| k.trim().is_empty()) {
        return Err("empty entry or intercept key".into());
    }
    let scope = match info.scope {
        Scope::Local => "local",
        Scope::Inheritable => "inheritable",
    };
    let mut doc = json!({"manifestVersion":"0.2","package":package,"version":version,
                        "id":manifest.id,"entry":entry_name,"scope":scope});
    if let Some(name) = info.name {
        doc["name"] = json!(name);
    }
    if !info.intercept.is_empty() {
        doc["intercept"] = json!(info.intercept);
    }
    if let Some(policy) = manifest.scheduling_declaration() {
        doc["scheduling"] = crate::policy::write_plugin(policy)?;
    }
    let mut registry = kernel::Catalog::new();
    registry.register(manifest.clone())?;
    let mut keys = BTreeSet::new();
    let mut exports = Vec::new();
    let mut provide = Vec::new();
    for dep in &manifest.exports {
        if !keys.insert(dep.key()) {
            return Err("duplicate provider binding".into());
        }
        if !provide.contains(&dep.id().name) {
            provide.push(dep.id().name);
        }
        exports.push(entry(dep.key(), dep.minor(), dep.descriptor(), "version")?);
    }
    if !exports.is_empty() {
        doc["provide"] = if provide.len() == 1 {
            json!(provide[0])
        } else {
            json!(provide)
        };
        doc["contracts"]["provide"] = json!(exports);
    }
    let mut requirements = BTreeMap::new();
    let mut imports = Vec::new();
    let mut inject = Vec::new();
    keys.clear();
    for dep in &manifest.imports {
        if !keys.insert(dep.key()) {
            return Err("duplicate import binding".into());
        }
        let key = dep.id().name;
        if let Some(prev) = requirements.insert(key, dep.is_required()) {
            if info.inject.contains_key(key) {
                return Err("ambiguous metadata on multiple imports with the same key".into());
            }
            if prev != dep.is_required() {
                return Err("0.2 cannot mix required and optional imports of one key".into());
            }
        } else if dep.is_required() {
            inject.push(key);
        }
        let mut item = entry(
            dep.key(),
            dep.minimum_minor(),
            dep.descriptor(),
            "minVersion",
        )?;
        item["multiple"] = json!(dep.is_group());
        imports.push(item);
    }
    if manifest
        .declared_policies()
        .any(|key| !info.inject.contains_key(key.service.name))
        || info.inject.keys().any(|key| !inject.contains(key))
    {
        return Err("missing or inconsistent portable injection metadata".into());
    }
    if !info.inject.is_empty() {
        let object = inject
            .into_iter()
            .map(|k| {
                (
                    k.to_owned(),
                    info.inject.get(k).cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        doc["inject"] = Value::Object(object);
    } else if !inject.is_empty() {
        doc["inject"] = json!(inject);
    }
    if !imports.is_empty() {
        doc["contracts"]["inject"] = json!(imports);
    }
    for (k, items) in [("emits", &manifest.emits), ("observes", &manifest.observes)] {
        if !items.is_empty() {
            let mut seen = BTreeSet::new();
            if items
                .iter()
                .any(|t| t.id().name.trim().is_empty() || !seen.insert(t.id()))
            {
                return Err("invalid or duplicate topic".into());
            }
            let mut ordinary = Vec::new();
            let mut hooks = Vec::new();
            for t in items {
                if k == "observes"
                    && let Some(phase) = info.hooks.get(&t.id())
                {
                    let mut hook =
                        json!({"hook":t.id().name,"version":format!("{}.{}",t.id().major,t.minor)});
                    if let Some(p) = phase {
                        if p.trim().is_empty() {
                            return Err("empty Hook phase".into());
                        }
                        hook["phase"] = json!(p);
                    }
                    hooks.push(hook);
                } else {
                    ordinary.push(event(t));
                }
            }
            if !ordinary.is_empty() {
                doc[k] = Value::Array(ordinary);
            }
            if !hooks.is_empty() {
                doc["hooks"] = Value::Array(hooks);
            }
        }
    }
    if doc
        .get("hooks")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
        != info.hooks.len()
    {
        return Err("Hook declaration is missing its notification grant".into());
    }
    for (k, ids) in [
        ("children", &manifest.mounts),
        ("exclusiveResources", &manifest.exclusive_resources),
    ] {
        if !ids.is_empty() {
            if ids.iter().any(|id| !identifier(id))
                || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
            {
                return Err("invalid child or resource id".into());
            }
            doc[k] = json!(ids)
        }
    }
    Ok(doc)
}
