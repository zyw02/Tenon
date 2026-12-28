//! Explicit, one-hop metadata issued by an authorized service activation.
use super::*;

struct Delegable<T>(std::marker::PhantomData<fn() -> T>);

/// The host issues this authority to a specific activation. Copying a value
/// read from a call does not allow a plugin to certify a subsequent call.
pub struct InvocationGrant<T> {
    owner: crate::Context,
    marker: std::marker::PhantomData<fn(T)>,
}

impl<S: Service> ServiceHandle<S> {
    pub fn grant_invocation<T>(&self) -> Result<InvocationGrant<T>, CallError> {
        if self.grant.is_some() {
            return Err(ScheduleError::PermissionDenied.into());
        }
        let (_admission, binding) = self.admit()?;
        Ok(InvocationGrant {
            owner: binding.instance.context.clone(),
            marker: std::marker::PhantomData,
        })
    }
}

impl CallContext<'_> {
    /// Derive an outgoing view. The value is visible in this view and at the
    /// next service only. It is never inherited by tasks or later calls.
    #[doc(hidden)]
    pub fn certify<T: PartialEq + Send + Sync + 'static>(
        &self,
        grant: &InvocationGrant<T>,
        value: T,
    ) -> Result<Self, CallError> {
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(ScheduleError::PermissionDenied.into());
        };
        if self.invocation.is_none()
            || !self.origin.same_instance(&grant.owner)
            || self.local.labels.certified::<T>().is_some()
            || self
                .certified::<T>()
                .is_some_and(|current| current != &value)
        {
            return Err(ScheduleError::PermissionDenied.into());
        }
        generation.provider_available(self.origin.component())?;
        let mut child = self.derive_request();
        child.local.labels = self.local.labels.certify(value);
        Ok(child)
    }

    /// A grant may mark its assertion as delegable. Dispatch admissions
    /// use certify() and cannot be copied onto a child request.
    #[doc(hidden)]
    pub fn certify_delegable<T: PartialEq + Send + Sync + 'static>(
        &self,
        grant: &InvocationGrant<T>,
        value: T,
    ) -> Result<Self, CallError> {
        if self.local.labels.certified::<Delegable<T>>().is_some()
            || self
                .delegable::<T>()
                .is_some_and(|current| current != &value)
        {
            return Err(ScheduleError::PermissionDenied.into());
        }
        let mut child = self.certify(grant, value)?;
        // Store the delegable marker separately from the typed assertion.
        // Copying that assertion from opaque metadata cannot create it.
        child.local.labels = child
            .local
            .labels
            .certify(Delegable::<T>(std::marker::PhantomData));
        Ok(child)
    }

    #[doc(hidden)]
    pub fn delegable<T: 'static>(&self) -> Option<&T> {
        self.certified::<Delegable<T>>()?;
        self.certified::<T>()
    }

    #[doc(hidden)]
    pub fn relay_delegable<T: Clone + Send + Sync + 'static>(&self) -> Self {
        let mut child = self.derive_request();
        if self.local.labels.certified::<Delegable<T>>().is_none()
            && let Some(value) = self.delegable::<T>()
        {
            child.local.labels = self
                .local
                .labels
                .certify(value.clone())
                .certify(Delegable::<T>(std::marker::PhantomData));
        }
        child
    }

    #[doc(hidden)]
    pub fn certified<T: 'static>(&self) -> Option<&T> {
        self.local
            .labels
            .certified::<T>()
            .or_else(|| self.invocation?.derived?.certified::<T>())
    }
}
