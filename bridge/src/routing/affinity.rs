use super::*;
use plugin_sdk::affinity::{BindingKey, BindingStoreClient, BindingStoreService};

impl Contract {
    pub(super) fn principal(&self, principal: Option<&Principal>) -> Result<Option<Principal>> {
        match (&self.issuer, principal) {
            (None, _) => Ok(None),
            (Some(issuer), Some(p)) if issuer == &p.issuer && self.namespace == p.isolation => {
                p.validate()?;
                Ok(Some(p.clone()))
            }
            _ => Err(AffinityError::Denied.into()),
        }
    }

    pub(super) fn binding_key(
        &self,
        principal: Option<&Principal>,
        key: &str,
    ) -> Result<BindingKey> {
        let target = self
            .affinity_target
            .as_ref()
            .ok_or(AffinityError::Unsupported)?;
        let principal = self.principal(principal)?.ok_or(AffinityError::Denied)?;
        if key.is_empty() || key.len() > 256 || key.chars().any(char::is_control) {
            return Err(AffinityError::Denied.into());
        }
        Ok(BindingKey {
            isolation: principal.isolation,
            service: self.service.clone(),
            target: target.clone(),
            key: key.into(),
        })
    }
}

pub(super) fn store<'a>(
    ctx: &'a Ctx<'_, Call>,
    name: Option<Id>,
) -> Result<BindingStoreClient<'a>> {
    // An import may already be revoked in a view that still lists its
    // binding. Resolution precedes any store call and any user dispatch.
    // Only failures at this boundary have a known, unexecuted outcome.
    ctx.get_named::<BindingStoreService>(name.ok_or(AffinityError::Unsupported)?)
        .map_err(|_| AffinityError::Unavailable)?
        .ok_or(AffinityError::Unavailable.into())
}

pub(super) fn active(state: BindingState, key: &BindingKey) -> Result<Option<Binding>> {
    owner(checked(state, key)?)
}

pub(super) fn owner(state: BindingState) -> Result<Option<Binding>> {
    match state {
        BindingState::Vacant => Ok(None),
        BindingState::Active(binding) => Ok(Some(binding)),
        BindingState::Draining(_) | BindingState::Ready(_) => {
            Err(AffinityError::InTransition.into())
        }
        BindingState::Closed => Err(AffinityError::Closed.into()),
    }
}

pub(super) fn checked(state: BindingState, key: &BindingKey) -> Result<BindingState> {
    match &state {
        BindingState::Active(b) | BindingState::Draining(b) | BindingState::Ready(b)
            if b.key != *key || !valid(b.instance.as_str()) =>
        {
            Err(AffinityError::Unavailable.into())
        }
        _ => Ok(state),
    }
}
