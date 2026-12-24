//! Pre-resolve required, single-service imports for one immutable generation.
//! No service object, admission, derived context or readiness decision is cached.
use super::{Binding, Bindings, Service, ServiceKey, Weak};
use crate::configuration::ImportRoute;
use crate::resource::Owners;
use std::any::TypeId;

impl Bindings {
    pub(super) fn single_target(&self, owner: &str, key: ServiceKey) -> ServiceKey {
        self.routes
            .get(owner)
            .and_then(|routes| routes.get(&key))
            .and_then(ImportRoute::single_target)
            .unwrap_or(key)
    }
}

// A Rust service marker determines its ServiceId. Include the requested name
// and the consumer, since two imports can route to different implementations.
type Key = (usize, TypeId, Option<&'static str>);

struct Slot {
    key: Key,
    target_name: Option<&'static str>,
    provider: Weak<Binding>,
}

pub(crate) struct ImportIndex {
    required: Box<[Slot]>,
    // No allocation for scopes without late lookups. Cache stable names only,
    // never a permission decision, guest pointer, or admission token.
    #[cfg(feature = "ctx")]
    named: std::sync::OnceLock<Box<[ServiceKey]>>,
}

impl ImportIndex {
    pub(crate) fn new(owners: &Owners, bindings: &Bindings) -> Self {
        let mut entries = Vec::new();
        for owner in owners.values() {
            let caller = &owner.manifest;
            for &import in &caller.imports {
                if !import.is_required() || import.is_group() {
                    continue;
                }
                let target = bindings.single_target(caller.id, import.key());
                if let Some(provider) = bindings.services.get(&target) {
                    entries.push(Slot {
                        key: (
                            owner.context.instance_key(),
                            import.service_type(),
                            import.key().name,
                        ),
                        target_name: target.name,
                        provider: provider.clone(),
                    });
                }
            }
        }
        entries.sort_unstable_by_key(|slot| slot.key);
        // Repeated declarations can impose different minimum versions, but
        // the planner has already checked them against the same destination.
        entries.dedup_by_key(|slot| slot.key);
        Self {
            required: entries.into_boxed_slice(),
            #[cfg(feature = "ctx")]
            named: Default::default(),
        }
    }

    #[cfg(feature = "ctx")]
    pub(super) fn named<S: Service>(&self, bindings: &Bindings) -> &[ServiceKey] {
        let keys = self.named.get_or_init(|| {
            // BTreeMap already orders by (ServiceId, name).
            bindings
                .services
                .keys()
                .filter(|key| key.name.is_some())
                .copied()
                .collect()
        });
        let start = keys.partition_point(|key| key.service < S::ID);
        let end = keys.partition_point(|key| key.service <= S::ID);
        &keys[start..end]
    }

    #[inline]
    pub(super) fn find<S: Service>(
        &self,
        caller: &crate::Context,
        requested: ServiceKey,
    ) -> Option<(ServiceKey, &Weak<Binding>)> {
        let key = (caller.instance_key(), TypeId::of::<S>(), requested.name);
        let slot = match &*self.required {
            [] => return None,
            [one] => (one.key == key).then_some(one)?,
            many => &many[many.binary_search_by_key(&key, |slot| slot.key).ok()?],
        };
        // A named route selects an implementation of the same interface.
        Some((
            ServiceKey {
                name: slot.target_name,
                ..requested
            },
            &slot.provider,
        ))
    }
}
