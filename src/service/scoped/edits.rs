use super::*;

/// An owner-thread bridge for synchronous edits and task scopes. The host lends it to
/// the active invocation. No kernel handle, request, service, or client is
/// returned. Draining generations reject new edits.
#[doc(hidden)]
pub struct InvocationEdits {
    valid: Weak<crate::scheduling::loan::Lending>,
    generation: Weak<Generation>,
    component: &'static str,
    labels: Labels,
}

/// Lives on the dispatcher's stack. A private service callback and a worker
/// task must contend for the exact same continuation, never a second permit.
#[doc(hidden)]
pub struct InvocationLease<'a> {
    origin: &'a CallContext<'a>,
    lender: crate::scheduling::loan::Lender<'a>,
}
impl InvocationLease<'_> {
    pub fn isolate_keys(&self, keys: &[(ServiceKey, ScopeLabel)]) -> CallContext<'_> {
        let mut view = self.origin.isolate_keys(keys);
        if let Some(slot) = self.lender.slot() {
            view.request.inline = Some(slot);
        }
        view
    }
}

impl CallContext<'_> {
    /// Local transport time counts towards the next receiver's timeout.
    #[doc(hidden)]
    pub fn with_transport_start(&self, sent_at: std::time::Instant) -> Self {
        let mut view = self.derive_request();
        let sent = &mut view.request.options.sent_at;
        *sent = Some(sent.map_or(sent_at, |old| old.min(sent_at)));
        view
    }

    /// An upper bound on simultaneous borrowed return-path futures. This
    /// hint cannot admit a service or reveal a provider. Alias and group
    /// members backed by the same channel share a single allowance.
    #[doc(hidden)]
    pub fn return_window<S: Service>(&self, discovered: &[&'static str]) -> usize {
        let mut width = 0usize;
        let mut seen = std::collections::BTreeSet::new();
        let mut count = |target: ServiceKey| {
            let Some(binding) = self.bindings.services.get(&target).and_then(Weak::upgrade) else {
                return;
            };
            if let Some(pool) = binding.pool()
                && seen.insert(Arc::as_ptr(pool))
            {
                let policy = pool.policy;
                width = width
                    .saturating_add(pool.transport_window())
                    .saturating_add(policy.queue_limits().0);
            }
        };
        let routes = self.bindings.routes.get(self.component());
        for import in &self.owner.imports {
            let key = import.key();
            if let Some(route) = routes.and_then(|r| r.get(&key)) {
                for &target in route.targets() {
                    count(target);
                }
            } else {
                count(key);
            }
        }
        for &key in discovered {
            let target = ServiceKey::named(S::ID, key);
            if self.discoverable::<S>(target) {
                count(target);
            }
        }
        // Keep a return path for a control request or a dynamically scoped
        // import even while all known handlers have an active call.
        width.saturating_add(1)
    }

    #[doc(hidden)]
    pub fn invocation_edits(&self) -> Option<(InvocationLease<'_>, InvocationEdits)> {
        let ServiceAccess::Committed(view) = self.access else {
            return None;
        };
        let (active, valid) = crate::scheduling::loan::lend(self.request);
        let edits = InvocationEdits {
            valid,
            generation: Arc::downgrade(view),
            component: self.component(),
            labels: self.local.labels.persistent(),
        };
        Some((
            InvocationLease {
                origin: self,
                lender: active,
            },
            edits,
        ))
    }
}

impl InvocationEdits {
    pub fn task_scope(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<crate::InvocationScope, CallError> {
        let active = crate::scheduling::loan::Lending::active(&self.valid)?;
        let view = self.generation.upgrade().ok_or(CallError::Retired)?;
        active.create(&view, self.component, self.labels.tasks(), deadline)
    }

    fn edit<T>(
        &self,
        keys: &[(ServiceKey, ScopeLabel)],
        action: impl FnOnce(&CallContext<'_>) -> Result<T, ComponentError>,
    ) -> Result<T, ComponentError> {
        let generation = self.generation.upgrade().ok_or(CallError::Retired)?;
        if crate::scheduling::loan::Lending::active(&self.valid).is_err() {
            return Err(CallError::Retired.into());
        }
        let owner = generation
            .registration_owner(self.component)
            .ok_or(CallError::Retired)?;
        let _pin = generation.admit(self.component, None, None)?;
        let labels = self.labels.isolated(keys);
        if labels.branch().is_some_and(Fiber::is_disposed) {
            return Err(CallError::Retired.into());
        }
        action(&CallContext {
            origin: &owner.context,
            owner: &owner.manifest,
            local: View::published(labels),
            bindings: &generation.bindings,
            access: ServiceAccess::Committed(&generation),
            request: Request::default(),
            invocation: None,
        })
    }
    pub fn set<S: Service>(
        &self,
        keys: &[(ServiceKey, ScopeLabel)],
        name: Option<&'static str>,
        value: Box<S::Api>,
    ) -> StartResult {
        self.edit(keys, |c| {
            c.set_key::<S>(
                ServiceKey {
                    service: S::ID,
                    name,
                },
                value,
            )
        })
    }
    pub fn present<S: ClientService>(
        &self,
        keys: &[(ServiceKey, ScopeLabel)],
        name: Option<&'static str>,
    ) -> Result<bool, ComponentError> {
        self.edit(keys, |c| {
            Ok(match name {
                Some(name) => c.get_named::<S>(name)?.is_some(),
                None => c.get::<S>()?.is_some(),
            })
        })
    }
    pub fn effect(
        &self,
        undo: impl FnOnce() -> StartResult + Send + 'static,
    ) -> Result<crate::EffectDisposer, ComponentError> {
        self.edit(&[], |c| c.effect_owned(|| Ok(undo)))
    }
    pub fn dispose(&self, effect: &crate::EffectDisposer) -> Result<bool, ComponentError> {
        self.edit(&[], |c| effect.dispose(c))
    }
    pub fn effect_group(&self, label: String) -> Result<crate::EffectGroup, ComponentError> {
        self.edit(&[], |ctx| ctx.effect_group(label))
    }
    pub fn discard_empty_group(&self, group: &crate::EffectGroup) {
        let _ = self.edit(&[], |ctx| {
            ctx.discard_empty_group(group);
            Ok(())
        });
    }
    pub fn get_effects(&self) -> Result<Vec<crate::EffectInfo>, ComponentError> {
        self.edit(&[], |ctx| Ok(ctx.get_effects()))
    }
    pub fn registry(&self) -> Result<Vec<crate::Fiber>, ComponentError> {
        self.edit(&[], |ctx| Ok(ctx.local_registry()))
    }
    pub fn fiber(&self) -> Result<Option<crate::Fiber>, ComponentError> {
        self.edit(&[], |ctx| Ok(ctx.fiber().cloned()))
    }
}
