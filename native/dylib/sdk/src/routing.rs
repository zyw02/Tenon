//! An image selects a declared dependency. The host owns route and identity
//! authorization and performs every lookup against the original call.
pub use crate::routing_values::*;
use crate::{
    Call, Ctx, Result,
    services::{ClassifiedPending, Client, Contract, Operation, Response, Value, decode, encode},
};
use std::{borrow::Cow, marker::PhantomData, sync::Arc};

#[derive(Clone)]
pub enum Selection {
    At(InstanceId),
    // Selection crosses the image queue and may be cloned for every
    // method on the same client. Share the immutable addressing data.
    Bound(Arc<affinity::Binding>),
}
#[derive(Clone, Copy)]
pub enum Query {
    Instances,
    Watch,
    Lookup,
    Claim,
    Release,
    State,
    PrepareHandoff,
    CommitHandoff,
    Recover,
}

impl Ctx<'_, Call> {
    // Erase the transport future at the ABI boundary so an image never
    // incorporates the host runtime or its thread-local state.
    #[inline(never)]
    fn route_request<'a>(
        &'a self,
        key: &'a str,
        query: Query,
        args: Value,
    ) -> ClassifiedPending<'a> {
        Box::pin(self.request(key, Operation::Route(query), args, None))
    }

    pub fn instances(
        &self,
        pool: &'static str,
    ) -> Response<impl Future<Output = Classified<Snapshot>> + Send> {
        Response::new(async move {
            Ok(decode(
                self.route_request(pool, Query::Instances, Value::Null)
                    .await?,
            )?)
        })
    }

    pub fn watch_instances(
        &self,
        pool: &'static str,
        previous: Snapshot,
    ) -> Response<impl Future<Output = Classified<Snapshot>> + Send> {
        Response::new(async move {
            Ok(decode(
                self.route_request(pool, Query::Watch, encode(previous)?)
                    .await?,
            )?)
        })
    }

    pub fn at<S: Contract>(&self, pool: &'static str, id: &InstanceId) -> Result<S::Client<'_>> {
        let key = crate::services::named(S::KEY, pool)?;
        Ok(S::client(Client::routed(
            self,
            Cow::Owned(key),
            Selection::At(id.clone()),
        )))
    }

    pub fn affinity<S: Contract>(
        &self,
        pool: &'static str,
        key: &str,
    ) -> Result<affinity::Affinity<'_, S>> {
        if self.principal().is_none()
            || key.is_empty()
            || key.len() > 256
            || key.chars().any(char::is_control)
        {
            return Err(affinity::AffinityError::Denied.to_string());
        }
        Ok(affinity::Affinity {
            ctx: self,
            service: crate::services::named(S::KEY, pool)?,
            key: key.to_owned(),
            marker: PhantomData,
        })
    }
}

pub mod affinity {
    use super::*;
    pub use crate::affinity_values::*;
    use crate::services::View;

    impl Ctx<'_, Call> {
        fn inbound(&self) -> Option<&Principal> {
            match &self.0 {
                View::Owner(path, ..) => path.info.principal.as_ref(),
                _ => self.portal().ok()?.principal(),
            }
        }

        /// Only a profile-authorized issuer may establish identity after
        /// authentication. The host rechecks the grant on every outgoing call.
        pub fn with_principal(&self, value: Principal) -> Result<Ctx<'_, Call>> {
            let issuer = match &self.0 {
                View::Owner(path, ..) => path.info.issuer.as_deref(),
                _ => self.portal()?.issuer(),
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| AffinityError::Denied.to_string())?;
            if issuer != Some(&value.issuer)
                || self.inbound().is_some()
                || self.2.issued().is_some()
                || !value.valid_at(now.as_secs())
            {
                return Err(AffinityError::Denied.to_string());
            }
            Ok(self.decorated(self.2.issue(value)))
        }

        pub fn principal(&self) -> Option<&Principal> {
            let value = self.2.issued().or_else(|| self.inbound())?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            value.valid_at(now.as_secs()).then_some(value)
        }

        pub fn binding(&self) -> Option<&Binding> {
            match &self.0 {
                View::Owner(path, ..) => path.info.binding.as_ref(),
                _ => self.portal().ok()?.binding(),
            }
        }
    }

    pub struct Affinity<'a, S> {
        pub(super) ctx: &'a Ctx<'a, Call>,
        pub(super) service: String,
        pub(super) key: String,
        pub(super) marker: PhantomData<fn() -> S>,
    }

    impl<S: Contract> Affinity<'_, S> {
        fn checked(&self, expected: &Binding) -> Classified<()> {
            self.check(expected).map_err(|message| Failure {
                kind: FailureKind::Affinity(AffinityError::Denied),
                message,
            })
        }
        fn check(&self, binding: &Binding) -> Result<()> {
            if binding.key.key == self.key
                && self
                    .ctx
                    .principal()
                    .is_some_and(|p| binding.key.isolation == p.isolation)
            {
                Ok(())
            } else {
                Err(AffinityError::Denied.to_string())
            }
        }

        pub fn lookup(&self) -> Response<impl Future<Output = Classified<Option<Binding>>> + Send> {
            Response::new(async move {
                Ok(decode(
                    self.ctx
                        .route_request(&self.service, Query::Lookup, encode(&self.key)?)
                        .await?,
                )?)
            })
        }
        pub fn state(&self) -> Response<impl Future<Output = Classified<BindingState>> + Send> {
            Response::new(async move {
                Ok(decode(
                    self.ctx
                        .route_request(&self.service, Query::State, encode(&self.key)?)
                        .await?,
                )?)
            })
        }

        pub fn prepare_handoff(
            &self,
            expected: &Binding,
        ) -> Response<impl Future<Output = Classified<()>> + Send> {
            Response::new(async move {
                self.checked(expected)?;
                Ok(decode(
                    self.ctx
                        .route_request(&self.service, Query::PrepareHandoff, encode(expected)?)
                        .await?,
                )?)
            })
        }

        pub fn commit_handoff(
            &self,
            expected: &Binding,
            instance: &InstanceId,
        ) -> Response<impl Future<Output = Classified<Binding>> + Send> {
            Response::new(async move {
                self.checked(expected)?;
                Ok(decode(
                    self.ctx
                        .route_request(
                            &self.service,
                            Query::CommitHandoff,
                            encode((expected, instance))?,
                        )
                        .await?,
                )?)
            })
        }
        pub fn recover(
            &self,
            expected: &Binding,
            destination: &InstanceId,
            evidence: &str,
        ) -> Response<impl Future<Output = Classified<Binding>> + Send> {
            Response::new(async move {
                self.checked(expected)?;
                if !crate::affinity_values::bounded(evidence, 512) {
                    return Err(Failure {
                        kind: FailureKind::Affinity(AffinityError::Denied),
                        message: AffinityError::Denied.to_string(),
                    });
                }
                Ok(decode(
                    self.ctx
                        .route_request(
                            &self.service,
                            Query::Recover,
                            encode((expected, destination, evidence))?,
                        )
                        .await?,
                )?)
            })
        }
        pub fn bind_if_absent(
            &self,
            instance: &InstanceId,
        ) -> Response<impl Future<Output = Classified<Binding>> + Send> {
            Response::new(async move {
                Ok(decode(
                    self.ctx
                        .route_request(&self.service, Query::Claim, encode((&self.key, instance))?)
                        .await?,
                )?)
            })
        }
        pub fn bound(&self, binding: &Binding) -> Result<S::Client<'_>> {
            self.check(binding)?;
            Ok(S::client(Client::routed(
                self.ctx,
                Cow::Owned(self.service.clone()),
                Selection::Bound(Arc::new(binding.clone())),
            )))
        }

        pub fn release(
            &self,
            expected: &Binding,
        ) -> Response<impl Future<Output = Classified<bool>> + Send> {
            Response::new(async move {
                self.checked(expected)?;
                Ok(decode(
                    self.ctx
                        .route_request(&self.service, Query::Release, encode(expected)?)
                        .await?,
                )?)
            })
        }
    }
}
