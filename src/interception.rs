//! Immutable per-service and per-import configuration. No provider global or
//! thread-local is mutated when a different caller enters the same service.
use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::configuration::Configuration;
use crate::runtime::run_component;
use crate::{
    CallContext, CallError, Catalog, Context, Plan, PrepareError, Service, ServiceKey, Setting,
    Target,
};

/// Typed metadata for one service interface. Merge receives the admitting
/// injection (if any), outer-to-inner scope policies and consumer intercepts.
/// The empty slice defines the service's default. Merge must be deterministic.
pub trait ServicePolicy: Setting {
    type Service: Service;
    /// Optional stable policy name for independently compiled adapters.
    const KEY: &'static str = "";
}

#[derive(Clone, Debug)]
struct Layer {
    service_type: TypeId,
    value: Configuration,
    #[cfg(feature = "ctx")]
    injected: bool,
}

// Value comparisons may execute component code. Normalize outside runtime
// locks, then only compare identities during planning and reuse.
impl PartialEq for Layer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.value.identity, &other.value.identity)
    }
}
impl Eq for Layer {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Key {
    service: ServiceKey,
    kind: TypeId,
}

impl Key {
    fn of<P: ServicePolicy>(name: Option<&'static str>) -> Self {
        Self {
            service: ServiceKey {
                service: P::Service::ID,
                name,
            },
            kind: TypeId::of::<P>(),
        }
    }
}

type Layers = BTreeMap<Key, Vec<Layer>>;

#[cfg(feature = "ctx")]
#[derive(Clone, Debug, Default)]
struct Discovery {
    // Restrictions alone never grant discovery. Once supplied, an explicit
    // list (even empty) takes precedence over a scope-wide opt-in.
    scoped: bool,
    patterns: Option<BTreeSet<String>>,
    reserve_types: bool,
    reserved: BTreeSet<&'static str>,
    separators: BTreeSet<char>,
}

#[cfg(feature = "ctx")]
#[derive(Clone, Debug, Default)]
pub(crate) struct Declarations {
    injection: Layers,
    discovery: BTreeMap<TypeId, Discovery>,
    #[cfg(feature = "contract-metadata")]
    descriptor: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

#[cfg(feature = "ctx")]
impl crate::Manifest {
    /// Host-approved *optional* named lookups. No activation edge, no grant
    /// on the unnamed interface, and no implicit access to other types.
    /// 'a.b' names a single service; 'a.*' requires the literal 'a.' boundary.
    /// Nonempty lists add grants. An empty list clears them. A scoped
    /// opt-in never overrides an explicit list, regardless of call order.
    pub fn allow_service_discovery<S: Service>(
        mut self,
        patterns: &[String],
    ) -> Result<Self, &'static str> {
        let data = Arc::make_mut(self.declarations.get_or_insert_default());
        let allowed = data
            .discovery
            .entry(TypeId::of::<S>())
            .or_default()
            .patterns
            .get_or_insert_default();
        if patterns.is_empty() {
            allowed.clear();
        }
        for pattern in patterns {
            let name = pattern.strip_suffix(".*").unwrap_or(pattern);
            if name.is_empty()
                || pattern.len() > 128
                || name.contains('*')
                || name.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err("expected an exact service name or a namespace ending in .*");
            }
            allowed.insert(pattern.clone());
            if allowed.len() > 64 {
                return Err("too many service discovery grants");
            }
        }
        Ok(self)
    }

    /// Host opt-in for named services of one type in the current scope.
    /// Invocation visibility, route exclusions and readiness still apply.
    #[doc(hidden)]
    pub fn allow_scoped_service_discovery<S: Service>(mut self) -> Self {
        let data = Arc::make_mut(self.declarations.get_or_insert_default());
        data.discovery.entry(TypeId::of::<S>()).or_default().scoped = true;
        self
    }

    /// Combine exact reservations and adapter-private separators at assembly.
    /// No host callback runs during lookup. Changing a draft cannot affect
    /// the policy of an already registered component.
    #[doc(hidden)]
    pub fn restrict_service_discovery<S: Service>(
        mut self,
        reserved: impl IntoIterator<Item = &'static str>,
        separators: &[char],
    ) -> Self {
        let data = Arc::make_mut(self.declarations.get_or_insert_default());
        let policy = data.discovery.entry(TypeId::of::<S>()).or_default();
        policy.reserved.extend(reserved);
        policy.separators.extend(separators);
        self
    }

    /// For adapters that share one namespace across typed and named services.
    /// Apply this to the final adapter manifest, before handing it to the host.
    #[doc(hidden)]
    pub fn reserve_declared_service_names<S: Service>(mut self) -> Self {
        let data = Arc::make_mut(self.declarations.get_or_insert_default());
        let policy = data.discovery.entry(TypeId::of::<S>()).or_default();
        policy.reserve_types = true;
        policy
            .reserved
            .extend(self.imports.iter().map(|i| i.key().service.name));
        policy
            .reserved
            .extend(self.exports.iter().map(|e| e.key().service.name));
        self
    }

    pub(crate) fn reserve_added_lookup(&mut self, name: &'static str) {
        if let Some(data) = &mut self.declarations
            && data.discovery.values().any(|policy| policy.reserve_types)
        {
            for policy in Arc::make_mut(data).discovery.values_mut() {
                if policy.reserve_types {
                    policy.reserved.insert(name);
                }
            }
        }
    }

    pub(crate) fn reserves_service_names<S: Service>(&self) -> bool {
        self.declarations
            .as_ref()
            .and_then(|d| d.discovery.get(&TypeId::of::<S>()))
            .is_some_and(|policy| policy.reserve_types)
    }

    #[doc(hidden)]
    pub fn has_discovery<S: Service>(&self) -> bool {
        self.declarations
            .as_ref()
            .and_then(|d| d.discovery.get(&TypeId::of::<S>()))
            .is_some_and(|policy| {
                policy
                    .patterns
                    .as_ref()
                    .map_or(policy.scoped, |p| !p.is_empty())
            })
    }

    /// Inspect the configured grant during host assembly. This alone does
    /// not establish that a service is visible in an invocation.
    #[doc(hidden)]
    pub fn discovery_granted<S: Service>(&self, name: &str) -> bool {
        let Some(policy) = self
            .declarations
            .as_ref()
            .and_then(|d| d.discovery.get(&TypeId::of::<S>()))
        else {
            return false;
        };
        let granted = policy.patterns.as_ref().map_or(policy.scoped, |patterns| {
            patterns.contains(name)
                || patterns.iter().any(|p| {
                    p.strip_suffix('*')
                        .is_some_and(|prefix| name.len() > prefix.len() && name.starts_with(prefix))
                })
        });
        granted
            && !policy.reserved.contains(name)
            && !policy.separators.iter().any(|&sep| name.contains(sep))
    }

    /// Declare the required service associated with a policy. The supplied
    /// value belongs to this consumer, before any inherited intercept layers.
    pub fn inject_policy<P: ServicePolicy>(mut self, minor: u16, value: P::Value) -> Self
    where
        P::Value: Eq,
    {
        let data = Arc::make_mut(self.declarations.get_or_insert_default());
        data.injection
            .entry(Key::of::<P>(None))
            .or_default()
            .push(Layer {
                injected: true,
                ..Layer::new::<P>(value)
            });
        self.inject::<P::Service>(minor)
    }

    /// SDK-managed export data. It confers no authority on the plugin.
    #[cfg(feature = "contract-metadata")]
    #[doc(hidden)]
    pub fn sdk_descriptor<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.declarations
            .as_ref()?
            .descriptor
            .as_ref()?
            .downcast_ref()
    }
    #[cfg(feature = "contract-metadata")]
    #[doc(hidden)]
    pub fn with_sdk_descriptor<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        Arc::make_mut(self.declarations.get_or_insert_default()).descriptor = Some(Arc::new(value));
        self
    }
    #[cfg(feature = "contract-metadata")]
    #[doc(hidden)]
    pub fn declared_policies(&self) -> impl Iterator<Item = ServiceKey> + '_ {
        self.declarations
            .iter()
            .flat_map(|d| d.injection.keys().map(|k| k.service))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PolicyRules {
    scoped: Layers,
    direct: BTreeMap<&'static str, Layers>,
    isolated: BTreeSet<Key>,
}

impl Target {
    /// Append a scope value for calls to this actual service address.
    /// Repeated calls preserve the order in which the values were added.
    pub fn intercept<P: ServicePolicy>(
        mut self,
        name: Option<&'static str>,
        value: P::Value,
    ) -> Self
    where
        P::Value: Eq,
    {
        self.policies
            .scoped
            .entry(Key::of::<P>(name))
            .or_default()
            .push(Layer::new::<P>(value));
        self
    }

    /// Append a value for a specific consumer's declared import. The value
    /// follows a routed import and applies to every member of a declared group.
    pub fn intercept_for<P: ServicePolicy>(
        mut self,
        consumer: &'static str,
        name: Option<&'static str>,
        value: P::Value,
    ) -> Self
    where
        P::Value: Eq,
    {
        self.policies
            .direct
            .entry(consumer)
            .or_default()
            .entry(Key::of::<P>(name))
            .or_default()
            .push(Layer::new::<P>(value));
        self
    }

    /// Start fresh for this metadata type while still inheriting the service.
    pub fn isolate_interception<P: ServicePolicy>(mut self, name: Option<&'static str>) -> Self {
        self.policies.isolated.insert(Key::of::<P>(name));
        self
    }
}

impl Layer {
    fn new<P: ServicePolicy>(value: P::Value) -> Self
    where
        P::Value: Eq,
    {
        Self {
            service_type: TypeId::of::<P::Service>(),
            value: Configuration::comparable(value),
            #[cfg(feature = "ctx")]
            injected: false,
        }
    }
}

type Values = BTreeMap<TypeId, Vec<Layer>>;
#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct Imports(BTreeMap<(ServiceKey, ServiceKey), Values>);

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct Policies {
    offered: BTreeMap<ServiceKey, Values>,
    consumers: BTreeMap<&'static str, Imports>,
}

impl Policies {
    pub(crate) fn imports(&self, component: &str) -> Option<&Imports> {
        self.consumers.get(component)
    }
}

impl PolicyRules {
    pub(crate) fn validate_names(&self, selected: &BTreeSet<&str>) -> Result<(), PrepareError> {
        for consumer in self.direct.keys() {
            if !selected.contains(consumer) {
                return Err(PrepareError::InvalidTarget(format!(
                    "unknown policy consumer {consumer}"
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn validate_types(&self, catalog: &Catalog) -> Result<(), PrepareError> {
        for (owner, values) in self
            .direct
            .iter()
            .map(|(id, m)| (Some(*id), m))
            .chain(std::iter::once((None, &self.scoped)))
        {
            for (key, layers) in values {
                if catalog
                    .service_type(key.service.service)
                    .is_some_and(|t| layers.iter().any(|v| t != v.service_type))
                {
                    return Err(PrepareError::InvalidTarget(format!(
                        "incorrect policy type for {}",
                        key.service
                    )));
                }
                if let Some(id) = owner
                    && let Some(m) = catalog.manifest(id)
                    && !m.imports.iter().any(|i| i.key() == key.service)
                {
                    return Err(PrepareError::InvalidTarget(format!(
                        "{id} has no declared import for policy on {}",
                        key.service
                    )));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn normalize(&mut self, old: &Self) -> Result<(), PrepareError> {
        fn canonicalize(new: &mut Layers, old: &Layers) -> Result<(), PrepareError> {
            for (id, items) in new {
                let Some(previous) = old.get(id) else {
                    continue;
                };
                for (item, prior) in items.iter_mut().zip(previous) {
                    if let Some(compare) = item.value.equals
                        && item != prior
                        && run_component(|| Ok(compare(&item.value, &prior.value)))
                            .map_err(PrepareError::InvalidTarget)?
                    {
                        *item = prior.clone();
                    }
                }
            }
            Ok(())
        }
        canonicalize(&mut self.scoped, &old.scoped)?;
        for (id, values) in &mut self.direct {
            if let Some(previous) = old.direct.get(id) {
                canonicalize(values, previous)?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply(&self, plan: &mut Plan, catalog: &Catalog, parent: Option<&Policies>) {
        if self.scoped.is_empty() && self.direct.is_empty() && parent.is_none() {
            #[cfg(feature = "ctx")]
            if !plan.startup_order().iter().any(|id| {
                catalog
                    .manifest(id)
                    .and_then(|m| m.declarations.as_ref())
                    .is_some_and(|d| !d.injection.is_empty())
            }) {
                return;
            }
            #[cfg(not(feature = "ctx"))]
            return;
        }
        let mut policies = Policies::default();
        if let Some(parent) = parent {
            for (&service, layers) in &parent.offered {
                for (&kind, values) in layers {
                    if crate::rules::inherit_policy(
                        plan.inherited(service).is_some(),
                        self.isolated.contains(&Key { service, kind }),
                    ) {
                        policies
                            .offered
                            .entry(service)
                            .or_default()
                            .insert(kind, values.clone());
                    }
                }
            }
        }
        for (key, layers) in &self.scoped {
            policies
                .offered
                .entry(key.service)
                .or_default()
                .entry(key.kind)
                .or_default()
                .extend_from_slice(layers);
        }
        // Resolve the specific edge, not all metadata of this provider. The
        // same service can appear under multiple imports with different rules.
        for &id in plan.startup_order() {
            let manifest = catalog.manifest(id).expect("planned component");
            for import in &manifest.imports {
                let declared = import.key();
                let bound = plan.dependency_target(id, declared).unwrap_or(declared);
                let targets = plan
                    .group_targets(id, declared)
                    .unwrap_or(std::slice::from_ref(&bound));
                for &actual in targets {
                    let mut values = policies.offered.get(&actual).cloned().unwrap_or_default();
                    #[cfg(feature = "ctx")]
                    if let Some(data) = &manifest.declarations {
                        for (key, layers) in &data.injection {
                            if key.service == declared {
                                values
                                    .entry(key.kind)
                                    .or_default()
                                    .splice(..0, layers.iter().cloned());
                            }
                        }
                    }
                    if let Some(direct) = self.direct.get(id) {
                        for (key, layers) in direct {
                            if key.service == declared {
                                values
                                    .entry(key.kind)
                                    .or_default()
                                    .extend_from_slice(layers);
                            }
                        }
                    }
                    if !values.is_empty() {
                        policies
                            .consumers
                            .entry(id)
                            .or_default()
                            .0
                            .insert((declared, actual), values);
                    }
                }
            }
        }
        plan.policies = Some(Arc::new(policies));
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Invocation<'a> {
    pub(crate) caller: Option<(&'a Context, ServiceKey)>,
    pub(crate) key: ServiceKey,
    pub(crate) policies: Option<&'a Policies>,
    #[cfg(feature = "ctx")]
    pub(crate) derived: Option<&'a crate::service::scoped::Labels>,
}

impl CallContext<'_> {
    /// The immediate caller. Host entry points have no plugin caller.
    pub fn caller(&self) -> Option<&Context> {
        self.invocation.as_ref()?.caller.map(|(ctx, _)| ctx)
    }

    /// Read the policy for the service receiving this invocation. The lookup
    /// uses the calling scope before traversing into an inherited provider.
    pub fn interception<P: ServicePolicy>(&self) -> Result<P::Value, CallError> {
        let call = self.invocation.as_ref().ok_or(CallError::OutsideService)?;
        if !self
            .owner
            .exports
            .iter()
            .any(|e| e.matches::<P::Service>(call.key))
        {
            return Err(CallError::InterfaceMismatch(P::Service::ID));
        }
        let layers = call
            .policies
            .and_then(|p| match call.caller {
                None => p.offered.get(&call.key),
                // Reading the provider's own export has no import edge.
                Some((caller, requested))
                    if caller.same_instance(self.origin) && requested == call.key =>
                {
                    p.offered.get(&call.key)
                }
                Some((caller, requested)) => {
                    p.imports(caller.component())?.0.get(&(requested, call.key))
                }
            })
            .and_then(|v| v.get(&TypeId::of::<P>()))
            .into_iter()
            .flatten();
        // A local inject([service]) is a fresh, metadata-free declaration.
        // It hides only the manifest's injection for this import. Ordinary
        // child plugins and all intercept layers keep their inherited view.
        #[cfg(feature = "ctx")]
        let redeclared = matches!((call.derived, call.caller),
            (Some(labels), Some((_, requested))) if labels.shadows_injection(requested));
        #[cfg(feature = "ctx")]
        let layers =
            layers.filter(|item| crate::rules::keep_policy_layer(item.injected, redeclared));
        let inputs: Vec<_> = layers
            .map(|item| item.value.get::<P::Value>().expect("typed service policy"))
            .collect();
        #[cfg(feature = "ctx")]
        let inputs = {
            let mut values = inputs;
            if let Some(layers) = call.derived {
                layers.policies::<P>(&mut values);
            }
            values
        };
        Ok(P::merge(&inputs))
    }
}
