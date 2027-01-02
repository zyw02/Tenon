//! Bind service access to a generation and release admission quotas on exit.

use std::sync::{Arc, Weak};
use std::time::Duration;

use super::{Activity, Admission, Gate, Generation, Kernel, Scope, State, wake_retirement_waiters};

#[cfg(feature = "scheduling")]
use crate::message::WakeBatch;
use crate::quota::Quota;
use crate::service::Binding;
use crate::task::TaskOwner;
use crate::{CallError, RegistrySnapshot, Service, ServiceHandle, ServiceKey, StaleRegistry};

impl Kernel {
    pub fn service<S: Service>(&self, scope: &str) -> Option<ServiceHandle<S>> {
        self.service_key::<S>(scope, ServiceKey::unnamed(S::ID))
    }

    /// Acquire the current service for this name and interface.
    pub fn service_named<S: Service>(
        &self,
        scope: &str,
        name: &'static str,
    ) -> Option<ServiceHandle<S>> {
        self.service_key::<S>(scope, ServiceKey::named(S::ID, name))
    }

    fn service_key<S: Service>(&self, scope: &str, key: ServiceKey) -> Option<ServiceHandle<S>> {
        let state = self.core.state.lock().expect("kernel state");
        let generation = state.scopes.get(scope)?.active.as_ref()?;
        self.service_handle::<S>(scope, generation, key)
    }

    /// Acquire a service from the assembly inspected by the caller. If the
    /// scope has changed, take a fresh registry before retrying the lookup.
    pub fn service_at<S: Service>(
        &self,
        snapshot: &RegistrySnapshot,
    ) -> Result<Option<ServiceHandle<S>>, StaleRegistry> {
        self.service_key_at::<S>(snapshot, ServiceKey::unnamed(S::ID))
    }

    /// Acquire a named service only from the inspected scope revision.
    pub fn service_named_at<S: Service>(
        &self,
        snapshot: &RegistrySnapshot,
        name: &'static str,
    ) -> Result<Option<ServiceHandle<S>>, StaleRegistry> {
        self.service_key_at::<S>(snapshot, ServiceKey::named(S::ID, name))
    }

    fn service_key_at<S: Service>(
        &self,
        snapshot: &RegistrySnapshot,
        key: ServiceKey,
    ) -> Result<Option<ServiceHandle<S>>, StaleRegistry> {
        let state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get(&snapshot.scope)
            .filter(|scope| scope.matches_registry(snapshot))
            .ok_or(StaleRegistry)?;
        Ok(scope
            .active
            .as_ref()
            .and_then(|generation| self.service_handle::<S>(&snapshot.scope, generation, key)))
    }

    fn service_handle<S: Service>(
        &self,
        scope: &str,
        generation: &Generation,
        key: ServiceKey,
    ) -> Option<ServiceHandle<S>> {
        let expected = generation.bindings.services.get(&key)?;
        let binding = expected.upgrade()?;
        (generation.parents_current()
            && binding.matches::<S>(key)
            && generation.provider_available(binding.component()).is_ok())
        .then(|| ServiceHandle {
            #[cfg(feature = "scheduling")]
            pool: binding.pool().map(Arc::downgrade),
            #[cfg(feature = "scheduling")]
            clock: self.core.clock.clone(),
            state: Arc::downgrade(&self.core.state),
            scope: scope.to_owned(),
            key,
            expected: expected.clone(),
            grant: generation
                .plan
                .inherited(key)
                .map(|item| Arc::downgrade(&item.grant)),
            marker: std::marker::PhantomData,
        })
    }
}

impl State {
    #[cfg(feature = "scheduling")]
    pub(crate) fn exhausted(&self, scope: &str, error: &CallError) -> Option<Arc<Quota>> {
        match error {
            CallError::ScopeCallLimit(_) => self.scopes.get(scope)?.call_quota.clone(),
            CallError::KernelCallLimit(_) => self.call_quota.clone(),
            _ => None,
        }
    }

    // The checked binding and admission refer to exactly the same view.
    // Keep this strong reference through the call, avoiding a second
    // registry lookup and a second Weak::upgrade on every invocation.
    pub(crate) fn admit(
        &self,
        scope: &str,
        service: ServiceKey,
        expected: &Weak<Binding>,
        grant: Option<&Weak<()>>,
    ) -> Result<(Admission, Arc<Binding>), CallError> {
        let scope = self.scopes.get(scope).ok_or(CallError::Retired)?;
        let (generation, binding) = Self::authorized(scope, service, expected, grant)?;
        let admission = generation.admit(
            binding.component(),
            scope.call_quota.as_ref(),
            self.call_quota.as_ref(),
        )?;
        Ok((admission, binding))
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn recheck(
        &self,
        scope: &str,
        service: ServiceKey,
        expected: &Weak<Binding>,
        grant: Option<&Weak<()>>,
    ) -> Result<(), CallError> {
        let scope = self.scopes.get(scope).ok_or(CallError::Retired)?;
        let (generation, binding) = Self::authorized(scope, service, expected, grant)?;
        generation.check_effect_registration(binding.component())
    }

    fn authorized<'a>(
        scope: &'a Scope,
        service: ServiceKey,
        expected: &Weak<Binding>,
        grant: Option<&Weak<()>>,
    ) -> Result<(&'a Arc<Generation>, Arc<Binding>), CallError> {
        let generation = scope.active.as_ref().ok_or(CallError::Retired)?;
        let current = generation.plan.inherited(service);
        let binding = generation
            .bindings
            .services
            .get(&service)
            .filter(|binding| {
                crate::rules::handle_authorized(
                    binding.ptr_eq(expected),
                    grant.is_some(),
                    current.is_some(),
                    grant.zip(current).is_some_and(|(issued, now)| {
                        std::ptr::eq(issued.as_ptr(), Arc::as_ptr(&now.grant))
                    }),
                )
            })
            .and_then(Weak::upgrade)
            .ok_or(CallError::Retired)?;
        Ok((generation, binding))
    }

    pub(crate) fn admit_task(&self, owner: &TaskOwner) -> Result<Admission, CallError> {
        let scope = self
            .scopes
            .get(owner.scope.as_ref())
            .ok_or(CallError::Retired)?;
        let generation = scope.generation_for(owner).ok_or(CallError::Retired)?;
        generation.admit(
            owner.id.component,
            scope.call_quota.as_ref(),
            self.call_quota.as_ref(),
        )
    }
}

impl Generation {
    #[cfg(feature = "scheduling")]
    pub(crate) fn routing_grant(&self, key: ServiceKey) -> Option<Weak<()>> {
        self.plan
            .inherited(key)
            .map(|item| Arc::downgrade(&item.grant))
    }

    /// An inherited provider can remain healthy even when its caller loses
    /// the route. Wake the caller to validate its own handle before dispatch.
    #[cfg(feature = "scheduling")]
    pub(super) fn recheck_waiters(&self, wakes: &mut WakeBatch) {
        for binding in self.bindings.services.values().filter_map(Weak::upgrade) {
            if let Some(pool) = binding.pool() {
                pool.recheck(wakes);
            }
        }
    }

    pub(crate) fn admit(
        self: &Arc<Self>,
        component: &'static str,
        scope_quota: Option<&Arc<Quota>>,
        kernel_quota: Option<&Arc<Quota>>,
    ) -> Result<Admission, CallError> {
        if !self.parents_current() {
            return Err(CallError::Retired);
        }
        let mut activity = self.gate.state.lock().expect("call gate");
        activity.check_open(component)?;
        let scope_permit = scope_quota
            .map(|quota| quota.acquire(CallError::ScopeCallLimit))
            .transpose()?;
        let kernel_permit = kernel_quota
            .map(|quota| quota.acquire(CallError::KernelCallLimit))
            .transpose()?;
        let revoked = activity.withdrawn.contains(component);
        if !crate::rules::take_call(&mut activity.count, revoked) {
            // check_open already excluded a revoked/retired call under this lock.
            return Err(CallError::ScopeCallLimit(usize::MAX));
        }
        Ok(Admission {
            generation: Some(self.clone()),
            scope_permit,
            kernel_permit,
        })
    }

    pub(crate) fn provider_available(&self, component: &'static str) -> Result<(), CallError> {
        // Only for a pinned, already-admitted view. Retirement alone allows
        // it to finish. New top-level calls always check the gate under lock.
        if crate::rules::pinned_fast_path(
            self.gate
                .withdrawals
                .load(std::sync::atomic::Ordering::Acquire),
        ) {
            return Ok(());
        }
        self.gate
            .state
            .lock()
            .expect("call gate")
            .provider_available(component)
    }
}

impl Activity {
    pub(super) fn check_open(&self, component: &'static str) -> Result<(), CallError> {
        if !crate::rules::may_enter(false, self.count.closed, self.withdrawn.contains(component)) {
            return Err(if self.count.closed {
                CallError::Retired
            } else {
                CallError::Withdrawn(component)
            });
        }
        Ok(())
    }

    fn provider_available(&self, component: &'static str) -> Result<(), CallError> {
        if !crate::rules::may_enter(true, self.count.closed, self.withdrawn.contains(component)) {
            return Err(CallError::Withdrawn(component));
        }
        Ok(())
    }
}

impl Gate {
    pub(super) fn close(&self) {
        crate::rules::retire(&mut self.state.lock().expect("call gate").count);
        self.idle.notify_all();
    }

    pub(super) fn wait_for_idle(&self, budget: Duration) -> bool {
        let state = self.state.lock().expect("call gate");
        let (state, _) = self
            .idle
            .wait_timeout_while(state, budget, |state| state.count.calls != 0)
            .expect("call gate");
        state.count.calls == 0
    }

    pub(super) fn is_idle(&self) -> bool {
        self.state.lock().expect("call gate").count.calls == 0
    }
}

impl Admission {
    #[cfg(all(feature = "scheduling", feature = "contract-metadata"))]
    pub(crate) fn shared_quota(&self) -> bool {
        self.scope_permit.is_some() || self.kernel_permit.is_some()
    }

    pub(crate) fn generation(&self) -> &Arc<Generation> {
        self.generation.as_ref().expect("admission")
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let generation = self.generation.take().expect("admission");
        let gate = &generation.gate;
        #[cfg(feature = "scheduling")]
        let mut wakes = WakeBatch::default();
        let mut state = gate.state.lock().expect("call gate");
        #[cfg(feature = "scheduling")]
        {
            if let Some(p) = self.scope_permit.take() {
                p.release_call(&mut wakes);
            }
            if let Some(p) = self.kernel_permit.take() {
                p.release_call(&mut wakes);
            }
        }
        #[cfg(not(feature = "scheduling"))]
        {
            drop(self.scope_permit.take());
            drop(self.kernel_permit.take());
        }
        let (idle, retired) =
            crate::rules::release_call(&mut state.count).expect("owned admission");
        drop(state);
        if crate::rules::wake_after_return(idle, retired) {
            // Only retired generations enter wait_for_idle. If close races
            // this drop, it takes the same lock and also notifies waiters.
            gate.idle.notify_all();
            let state = generation.state.clone();
            let scope = generation.scope.clone();
            let pool = generation.task_pool.clone();
            drop(generation);
            wake_retirement_waiters(&state, &scope, &pool);
        }
    }
}
