//! Optional request identity and strong instance affinity for resident plugins.
pub use crate::affinity_values::*;
use crate::{Call, Ctx, Result, routing::InstanceId, service};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

impl Principal {
    #[doc(hidden)]
    pub fn validate(&self) -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        if !self.valid_at(now) {
            return Err(AffinityError::Denied.into());
        }
        Ok(())
    }
}

pub(crate) use crate::affinity_values::bounded;

pub use crate::infrastructure::{
    BindingHandoff, BindingHandoffClient, BindingHandoffExt, BindingHandoffHandle,
    BindingHandoffService, BindingRecovery, BindingRecoveryClient, BindingRecoveryExt,
    BindingRecoveryHandle, BindingRecoveryService, BindingStore, BindingStoreClient,
    BindingStoreExt, BindingStoreHandle, BindingStoreService,
};

/// Same activation as the typed routing proxy. The adapter resolves the
/// namespace from trusted identity and the host's pool configuration.
#[doc(hidden)]
#[service(key = "ctx.affinity", accessor = "affinity_control", version = "1.2")]
pub trait AffinityControl {
    async fn lookup(&self, ctx: &Ctx<'_, Call>, key: String) -> Result<Option<Binding>>;
    async fn bind(&self, ctx: &Ctx<'_, Call>, key: String, instance: InstanceId)
    -> Result<Binding>;
    async fn release(&self, ctx: &Ctx<'_, Call>, expected: Binding) -> Result<bool>;
    async fn state(&self, ctx: &Ctx<'_, Call>, key: String) -> Result<BindingState>;
    async fn prepare_handoff(&self, ctx: &Ctx<'_, Call>, expected: Binding) -> Result<()>;
    async fn commit_handoff(
        &self,
        ctx: &Ctx<'_, Call>,
        expected: Binding,
        instance: InstanceId,
    ) -> Result<Binding>;
    async fn recover(
        &self,
        ctx: &Ctx<'_, Call>,
        expected: Binding,
        destination: InstanceId,
        evidence: String,
    ) -> Result<Binding>;
}

/// Untrusted selection passed to the routing proxy for revalidation.
#[doc(hidden)]
pub struct BoundCall(pub Binding);

/// Certified by the receiving adapter for a single dispatch.
#[doc(hidden)]
#[derive(PartialEq)]
pub struct Admission {
    pub binding: Binding,
    pub service: kernel::ServiceId,
    pub method: String,
    pub hold: Option<InvocationHold>,
}

/// A host-only lifetime pin. A queued image invocation retains this pin
/// even if its caller stops waiting. It carries no reusable authority.
#[doc(hidden)]
#[derive(Clone)]
pub struct InvocationHold(Arc<dyn Send + Sync>);

impl InvocationHold {
    pub fn new(pin: impl Send + Sync + 'static) -> Self {
        Self(Arc::new(pin))
    }
}

impl PartialEq for InvocationHold {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<'a> Ctx<'a, Call> {
    pub fn principal(&self) -> Option<&Principal> {
        self.0
            .certified::<Principal>()
            .filter(|value| value.validate().is_ok())
    }

    /// Called only by the host-authorized issuer after verifying credentials.
    pub fn with_principal(
        &self,
        grant: &kernel::InvocationGrant<Principal>,
        value: Principal,
    ) -> Result<Self> {
        value.validate()?;
        Ok(Ctx(self.0.certify_delegable(grant, value)?))
    }

    pub fn binding(&self) -> Option<&Binding> {
        self.0.certified::<Admission>().map(|value| &value.binding)
    }

    #[doc(hidden)]
    pub fn binding_hold(&self) -> Option<InvocationHold> {
        self.0.certified::<Admission>()?.hold.clone()
    }

    #[doc(hidden)]
    pub fn with_affinity_admission(
        &self,
        grant: &kernel::InvocationGrant<Admission>,
        value: Admission,
    ) -> Result<Self> {
        Ok(Ctx(self.0.certify(grant, value)?))
    }

    /// Obtain a view tied to this call and to one declared routed service.
    pub fn affinity<S: crate::Contract>(
        &self,
        pool: &'static str,
        key: &str,
    ) -> Result<Affinity<'_, S>> {
        let principal = self.principal().ok_or(AffinityError::Denied)?;
        if !bounded(key, 256) {
            return Err(AffinityError::Denied.into());
        }
        Ok(Affinity {
            ctx: &self.0,
            pool,
            key: key.into(),
            isolation: &principal.isolation,
            marker: std::marker::PhantomData,
        })
    }
}

// Explicit paired routes are the only SDK calls that relay an inbound
// delegable principal. Never relay the previous dispatch's Admission.
// Keep the returned client borrowed from the caller, even though the
// proxy owns the derived request view.
pub(crate) fn routed_client<'a, S: kernel::ClientService, D: kernel::ClientService>(
    ctx: &'a kernel::CallContext<'a>,
    pool: &'static str,
    attachment: impl Send + Sync + 'static,
) -> Result<S::Client<'a>> {
    Ok(ctx
        .relay_delegable::<Principal>()
        .paired_client::<S, D>(pool, attachment)?)
}

#[doc(hidden)]
pub fn bound_client<'a, S: crate::Contract>(
    ctx: &'a Ctx<'_, Call>,
    pool: &'static str,
    binding: &Binding,
) -> Result<S::Client<'a>> {
    if ctx
        .principal()
        .is_none_or(|p| p.isolation != binding.key.isolation)
    {
        return Err(AffinityError::Denied.into());
    }
    routed_client::<S, AffinityControlService>(&ctx.0, pool, BoundCall(binding.clone()))
}

#[doc(hidden)]
pub fn require_binding(
    ctx: &kernel::CallContext<'_>,
    service: kernel::ServiceId,
    method: &str,
) -> Result<()> {
    if ctx
        .certified::<Admission>()
        .is_some_and(|v| v.service == service && v.method == method)
        && ctx
            .certified::<Principal>()
            .is_some_and(|p| p.validate().is_ok())
    {
        return Ok(());
    }
    Err(AffinityError::Denied.into())
}

pub struct Affinity<'a, S> {
    ctx: &'a kernel::CallContext<'a>,
    pool: &'static str,
    key: String,
    isolation: &'a str,
    marker: std::marker::PhantomData<fn() -> S>,
}

// A control-call deadline can win the race against the adapter's own
// reply. Never turn that interruption into a definite negative receipt.
fn interrupted(error: &crate::ComponentError) -> bool {
    let mut cause = error.downcast_ref::<crate::CallError>();
    while let Some(crate::CallError::NamedService { error, .. }) = cause {
        cause = Some(error);
    }
    matches!(
        cause,
        Some(crate::CallError::Scheduling(
            crate::ScheduleError::DeadlineExceeded | crate::ScheduleError::Cancelled
        ))
    )
}

fn read_error(error: crate::ComponentError) -> crate::ComponentError {
    if interrupted(&error) {
        AffinityError::Unavailable.into()
    } else {
        error
    }
}

fn write_error(error: crate::ComponentError) -> crate::ComponentError {
    if interrupted(&error) {
        crate::channel::OutcomeUnknown.into()
    } else {
        error
    }
}

impl<S: crate::Contract> Affinity<'_, S> {
    fn check(&self, binding: &Binding) -> Result<()> {
        if binding.key.isolation != self.isolation || binding.key.key != self.key {
            return Err(AffinityError::Denied.into());
        }
        Ok(())
    }

    pub async fn lookup(&self) -> Result<Option<Binding>> {
        routed_client::<AffinityControlService, S>(self.ctx, self.pool, ())?
            .lookup(self.key.clone())
            .await
            .map_err(read_error)
    }

    /// Inspect all phases, including after an indeterminate write receipt.
    pub async fn state(&self) -> Result<BindingState> {
        routed_client::<AffinityControlService, S>(self.ctx, self.pool, ())?
            .state(self.key.clone())
            .await
            .map_err(read_error)
    }

    /// Fence this exact binding and wait for its earlier calls to finish.
    /// If the caller is interrupted, use state() before deciding to resume.
    pub async fn prepare_handoff(&self, expected: &Binding) -> Result<()> {
        self.check(expected)?;
        routed_client::<AffinityControlService, S>(self.ctx, self.pool, ())?
            .prepare_handoff(expected.clone())
            .await
            .map_err(write_error)
    }

    /// Commit only from Ready. The plugin chooses the destination and
    /// arranges its state. Resuming on the same live owner also advances
    /// the generation. A stale commit cannot overwrite the winner.
    pub async fn commit_handoff(
        &self,
        expected: &Binding,
        instance: &InstanceId,
    ) -> Result<Binding> {
        self.check(expected)?;
        routed_client::<AffinityControlService, S>(self.ctx, self.pool, ())?
            .commit_handoff(expected.clone(), instance.clone())
            .await
            .map_err(write_error)
    }

    /// Ask the configured authority to recover an exact prior binding using
    /// application-verified fencing and checkpoint evidence. After an unknown
    /// outcome, inspect state before deciding what to do next.
    pub async fn recover(
        &self,
        expected: &Binding,
        destination: &InstanceId,
        evidence: &str,
    ) -> Result<Binding> {
        self.check(expected)?;
        if !bounded(evidence, 512) {
            return Err(AffinityError::Denied.into());
        }
        routed_client::<AffinityControlService, S>(self.ctx, self.pool, ())?
            .recover(expected.clone(), destination.clone(), evidence.to_owned())
            .await
            .map_err(write_error)
    }

    /// Return the winning binding, which may belong to another candidate.
    /// After a lost receipt, reconcile with lookup using the same key.
    pub async fn bind_if_absent(&self, instance: &InstanceId) -> Result<Binding> {
        routed_client::<AffinityControlService, S>(self.ctx, self.pool, ())?
            .bind(self.key.clone(), instance.clone())
            .await
            .map_err(write_error)
    }

    pub fn bound(&self, binding: &Binding) -> Result<S::Client<'_>> {
        self.check(binding)?;
        routed_client::<S, AffinityControlService>(self.ctx, self.pool, BoundCall(binding.clone()))
    }

    /// A missing receipt does not establish that the key is still active.
    pub async fn release(&self, expected: &Binding) -> Result<bool> {
        self.check(expected)?;
        routed_client::<AffinityControlService, S>(self.ctx, self.pool, ())?
            .release(expected.clone())
            .await
            .map_err(write_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallError, ScheduleError, channel::OutcomeUnknown};
    use std::num::NonZeroU64;

    fn sample() -> Binding {
        Binding {
            key: BindingKey {
                key: "42".into(),
                isolation: "tenant".into(),
                target: "deployment".into(),
                service: "render@1".into(),
            },
            instance: InstanceId::from_host("first".into()),
            generation: NonZeroU64::MIN,
        }
    }

    #[test]
    fn handoff_requires_every_field_of_the_previous_owner_and_never_wraps() {
        use BindingState::*;
        use HandoffStep::*;
        let b = sample();
        let next = InstanceId::from_host("second".into());
        let activate = Activate(next.clone());
        let active = Active(b.clone());
        let draining = Draining(b.clone());
        let ready = Ready(b.clone());
        let stale = Err(AffinityError::Stale);
        for (from, step, to) in [
            (&active, Freeze, &draining),
            (&draining, Freeze, &draining),
            (&draining, Quiesce, &ready),
            (&ready, Quiesce, &ready),
            (&ready, Freeze, &ready),
            (
                &ready,
                activate.clone(),
                &Active(b.successor(next.clone()).unwrap()),
            ),
        ] {
            assert_eq!(from.advance(&b, &step, false).as_ref(), Ok(to));
            for field in 0..6 {
                let mut different = b.clone();
                match field {
                    0 => different.key.isolation.push('x'),
                    1 => different.key.key.push('x'),
                    2 => different.key.target.push('x'),
                    3 => different.key.service.push('x'),
                    4 => different.instance = next.clone(),
                    _ => different.generation = NonZeroU64::MAX,
                }
                assert_eq!(from.advance(&different, &step, false), stale);
            }
            assert_eq!(Vacant.advance(&b, &step, false), stale);
            assert_eq!(Closed.advance(&b, &step, false), Err(AffinityError::Closed));
        }
        assert_eq!(active.advance(&b, &Quiesce, false), stale);
        assert_eq!(active.advance(&b, &activate, false), stale);
        assert_eq!(draining.advance(&b, &activate, false), stale);
        assert_eq!(
            ready.advance(&b, &activate, true),
            Err(AffinityError::Retired)
        );
        let end = Binding {
            generation: NonZeroU64::MAX,
            ..b
        };
        assert_eq!(
            Active(end.clone()).advance(&end, &Freeze, false),
            Err(AffinityError::Exhausted)
        );
        assert_eq!(
            Ready(end.clone()).advance(&end, &activate, false),
            Err(AffinityError::Exhausted)
        );
        assert_eq!(end.successor(next), Err(AffinityError::Exhausted));
    }

    #[test]
    fn recovery_compares_the_exact_previous_binding_and_destination_seal() {
        use BindingState::*;
        let old = sample();
        let mut request = RecoveryRequest {
            authority: "directory".into(),
            expected: old.clone(),
            destination: InstanceId::from_host("second".into()),
            evidence: "checked-checkpoint".into(),
        };
        let intended = old.successor(request.destination.clone()).unwrap();
        for state in [Active(old.clone()), Draining(old.clone())] {
            assert_eq!(state.recover(&request, true), Err(AffinityError::Retired));
            assert_eq!(state.recover(&request, false), Ok(intended.clone()));
            assert_eq!(
                Active(intended.clone()).recover(&request, false),
                Err(AffinityError::Stale)
            );
            for field in 0..6 {
                let mut other = request.clone();
                match field {
                    0 => other.expected.key.isolation.push('x'),
                    1 => other.expected.key.key.push('x'),
                    2 => other.expected.key.target.push('x'),
                    3 => other.expected.key.service.push('x'),
                    4 => other.expected.instance = InstanceId::from_host("third".into()),
                    _ => other.expected.generation = NonZeroU64::MAX,
                }
                assert_eq!(state.recover(&other, false), Err(AffinityError::Stale));
            }
        }
        assert_eq!(Vacant.recover(&request, false), Err(AffinityError::Stale));
        assert_eq!(Closed.recover(&request, false), Err(AffinityError::Closed));
        assert_eq!(
            Ready(old.clone()).recover(&request, false),
            Err(AffinityError::Stale)
        );
        request.expected.generation = NonZeroU64::MAX;
        assert_eq!(
            Active(request.expected.clone()).recover(&request, false),
            Err(AffinityError::Exhausted)
        );
        request.destination = old.instance;
        assert_eq!(
            Active(request.expected.clone()).recover(&request, false),
            Err(AffinityError::Denied)
        );
    }

    #[test]
    fn lost_directory_read_is_unavailable_and_a_lost_write_has_no_receipt() {
        for cause in [ScheduleError::DeadlineExceeded, ScheduleError::Cancelled] {
            let error = || crate::ComponentError::from(CallError::Scheduling(cause));
            assert_eq!(
                read_error(error()).downcast_ref(),
                Some(&AffinityError::Unavailable)
            );
            assert!(write_error(error()).is::<OutcomeUnknown>());
            let named = || CallError::NamedService {
                name: "pool",
                error: Box::new(CallError::Scheduling(cause)),
            };
            assert!(write_error(named().into()).is::<OutcomeUnknown>());
            assert_eq!(
                read_error(named().into()).downcast_ref(),
                Some(&AffinityError::Unavailable)
            );
        }
        for translate in [read_error, write_error] {
            let err = translate(AffinityError::Closed.into());
            assert_eq!(err.downcast_ref(), Some(&AffinityError::Closed));
        }
    }
}
