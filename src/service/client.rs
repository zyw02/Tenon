//! Borrowed transport used by generated SDK clients. Only the contract crate
//! knows the method set. The kernel does not depend on any application API.
use super::{
    CallContext, CallError, Service, ServiceAccess, ServiceFuture, ServiceKey, StartContext,
};
use std::marker::PhantomData;
use std::sync::Arc;

type Resolved<'a, S> = (super::DependencyMember<'a, S>, Arc<super::Binding>);

/// Implemented by the SDK for a service that exposes a typed client.
pub trait ClientService: Service + Sized {
    type Client<'ctx>;

    #[doc(hidden)]
    fn client(proxy: ServiceProxy<'_, Self>) -> Self::Client<'_>;
}

/// Transport for generated clients. Holds the calling view, never the service,
/// a lease on a worker, or an authorization surviving the enclosing call.
#[doc(hidden)]
pub struct ServiceProxy<'ctx, S> {
    view: CallContext<'ctx>,
    address: Address,
    marker: PhantomData<fn() -> S>,
}

#[derive(Clone, Copy)]
enum Address {
    Single(Option<&'static str>),
    Group(&'static str, usize),
}

impl<'ctx> CallContext<'ctx> {
    fn checked_member<S: ClientService>(
        &self,
        name: Option<&'static str>,
    ) -> Result<Option<Resolved<'ctx, S>>, CallError> {
        let key = ServiceKey {
            service: S::ID,
            name,
        };
        let member = self.dependency::<S>(key)?;
        let Ok(binding) = member.binding() else {
            // A withdrawn caller must not probe even an absent optional service.
            if let ServiceAccess::Committed(generation) = self.access {
                generation.provider_available(self.component())?;
            }
            #[cfg(feature = "ctx")]
            if member.local_binding.is_some() {
                return Ok(None);
            }
            if self
                .owner
                .imports
                .iter()
                .any(|i| i.matches::<S>(key) && !i.is_required())
            {
                return Ok(None);
            }
            return Err(CallError::Unavailable(key.service).with_name(key.name));
        };
        binding.checked_view::<S>(
            member.bindings,
            member.access,
            member.target,
            Some(member.consumer),
        )?;
        Ok(Some((member, binding)))
    }

    /// A transport that looks up and immediately calls a named dependency
    /// can reuse the selected route. The member still checks the binding
    /// after admission, including any withdrawal during the wait.
    #[cfg(all(feature = "scheduling", feature = "contract-metadata"))]
    #[doc(hidden)]
    pub async fn invoke_named_charged_async<S: ClientService, R>(
        &self,
        name: &'static str,
        bytes: usize,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<Option<R>, CallError> {
        let Some((mut member, binding)) = self.checked_member::<S>(Some(name))? else {
            return Ok(None);
        };
        member.request.options = member.request.options.at_least_bytes(bytes);
        member.call_resolved(run, Some(binding)).await.map(Some)
    }
}

impl<'ctx, S: ClientService> ServiceProxy<'ctx, S> {
    fn new(view: CallContext<'ctx>, name: Option<&'static str>) -> Self {
        Self {
            view,
            address: Address::Single(name),
            marker: PhantomData,
        }
    }

    fn lookup(self) -> Result<Option<S::Client<'ctx>>, CallError> {
        let Address::Single(name) = self.address else {
            unreachable!()
        };
        Ok(self
            .view
            .checked_member::<S>(name)?
            .map(|_| S::client(self)))
    }

    #[cfg(feature = "scheduling")]
    #[inline]
    pub fn with_charge(&self, bytes: usize) -> Self {
        Self {
            view: self.view.with_payload_floor(bytes),
            address: self.address,
            marker: PhantomData,
        }
    }

    pub fn invoke<R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> R,
    ) -> Result<R, CallError> {
        match self.address {
            Address::Single(None) => self.view.with_dependency::<S, R>(run),
            Address::Single(Some(name)) => self.view.with_dependency_named::<S, R>(name, run),
            Address::Group(name, index) => self
                .view
                .dependency_group::<S>(name)?
                .nth(index)
                .ok_or(CallError::Unavailable(S::ID))?
                .call(run),
        }
    }

    fn selected(&self) -> Result<super::DependencyMember<'ctx, S>, CallError> {
        match self.address {
            Address::Single(name) => self.view.dependency::<S>(ServiceKey {
                service: S::ID,
                name,
            }),
            Address::Group(name, index) => self
                .view
                .dependency_group::<S>(name)?
                .nth(index)
                .ok_or(CallError::Unavailable(S::ID)),
        }
    }

    pub async fn invoke_async<R>(
        &self,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<R, CallError> {
        let member = self.selected()?;
        member.call_operation(run).await
    }

    /// SDK transport only. Charge this hop on its selected member. The
    /// proxy and the request of a concurrent sibling stay untouched.
    #[cfg(feature = "scheduling")]
    #[doc(hidden)]
    pub async fn invoke_charged_async<R>(
        &self,
        bytes: usize,
        run: impl for<'call> FnOnce(&'call S::Api, CallContext<'call>) -> ServiceFuture<'call, R>,
    ) -> Result<R, CallError> {
        let mut member = self.selected()?;
        member.request.options = member.request.options.at_least_bytes(bytes);
        member.call_operation(run).await
    }
}

/// Construct a typed client only when both named capabilities refer to
/// the same installed instance. This keeps one-hop metadata from being
/// silently ignored by an unrelated implementation of the service.
#[cfg(feature = "ctx")]
impl<'ctx> CallContext<'ctx> {
    // The proxy owns its derived view. A temporary view can be dropped
    // immediately, but the client still cannot outlive this invocation.
    #[doc(hidden)]
    pub fn paired_client<S: ClientService, D: ClientService>(
        &self,
        name: &'static str,
        attachment: impl Send + Sync + 'static,
    ) -> Result<S::Client<'ctx>, CallError> {
        let unavailable = || CallError::Unavailable(S::ID).with_name(Some(name));
        let companion = self.dependency::<D>(ServiceKey::named(D::ID, name))?;
        let target = self.dependency::<S>(ServiceKey::named(S::ID, name))?;
        self.get_named::<D>(name)?.ok_or_else(unavailable)?;
        if !crate::rules::paired_imports(
            target.target.name == companion.target.name,
            target.local_binding.is_some() || companion.local_binding.is_some(),
            std::sync::Arc::ptr_eq(&target.binding()?.instance, &companion.binding()?.instance),
        ) {
            return Err(unavailable());
        }
        ServiceProxy::<S>::new(self.with_call_attachment(attachment), Some(name))
            .lookup()?
            .ok_or_else(unavailable)
    }
}

macro_rules! clients {
    ($context:ident, $view:ident) => {
        impl $context<'_> {
            /// Check a declared dependency in this view. Only an unbound optional
            /// import yields None. Calling the result checks access again.
            pub fn get<S: ClientService>(&self) -> Result<Option<S::Client<'_>>, CallError> {
                ServiceProxy::<S>::new(self.$view(), None).lookup()
            }

            /// Query the named import without falling back to the default one.
            pub fn get_named<S: ClientService>(
                &self,
                name: &'static str,
            ) -> Result<Option<S::Client<'_>>, CallError> {
                ServiceProxy::<S>::new(self.$view(), Some(name)).lookup()
            }
            /// Preserve configured order and the declared group edge. A
            /// member is never upgraded into a named standalone import.
            pub fn get_group<S: ClientService>(
                &self,
                name: &'static str,
            ) -> Result<Vec<S::Client<'_>>, CallError> {
                let view = self.$view();
                let size = view.dependency_group::<S>(name)?.len();
                Ok((0..size)
                    .map(|index| {
                        S::client(ServiceProxy {
                            view: view.derive_request(),
                            address: Address::Group(name, index),
                            marker: PhantomData,
                        })
                    })
                    .collect())
            }

            /// The dynamic adapter must not allocate a list of every proxy
            /// on each member call. Use the same request view and group edge.
            #[doc(hidden)]
            pub fn group_size<S: ClientService>(
                &self,
                name: &'static str,
            ) -> Result<usize, CallError> {
                Ok(self.$view().dependency_group::<S>(name)?.len())
            }
            #[doc(hidden)]
            pub fn group_member<S: ClientService>(
                &self,
                name: &'static str,
                index: usize,
            ) -> Result<S::Client<'_>, CallError> {
                let view = self.$view();
                if index >= view.dependency_group::<S>(name)?.len() {
                    return Err(CallError::Unavailable(S::ID));
                }
                Ok(S::client(ServiceProxy {
                    view,
                    address: Address::Group(name, index),
                    marker: PhantomData,
                }))
            }

            /// For generated accessors. The first operation performs lookup
            /// and admission together, without an extra availability probe.
            #[doc(hidden)]
            #[inline]
            pub fn service_client<S: ClientService>(&self) -> S::Client<'_> {
                S::client(ServiceProxy::new(self.$view(), None))
            }
        }
    };
}

clients!(StartContext, context);
clients!(CallContext, derive_request);

#[cfg(feature = "ctx")]
impl CallContext<'_> {
    /// Resolve names from this invocation's scope and generation only.
    /// Inherited names participate only if imported into this scope. Neither
    /// this method nor `get_discovered` searches the parent registry directly.
    /// Never intern a string supplied by a caller.
    pub fn discovered_names<S: ClientService>(&self) -> Result<Vec<&'static str>, CallError> {
        if !self.owner.has_discovery::<S>() {
            return Ok(Vec::new());
        }
        let ServiceAccess::Committed(view) = self.access else {
            return Ok(Vec::new());
        };
        view.provider_available(self.component())?;
        let mut names = Vec::new();
        for &key in view.imports.named::<S>(&view.bindings) {
            if let Some(name) = key.name
                && self.discoverable::<S>(key)
                && self.bindings.ready(key)
                && self.get_named::<S>(name)?.is_some()
            {
                names.push(name);
            }
        }
        Ok(names)
    }

    /// Both an absent and an ungranted key are invisible. The borrowed
    /// client still enters the normal service channel on every invocation.
    pub fn get_discovered<S: ClientService>(
        &self,
        name: &str,
    ) -> Result<Option<S::Client<'_>>, CallError> {
        if !self.owner.discovery_granted::<S>(name) {
            return Ok(None);
        }
        let ServiceAccess::Committed(view) = self.access else {
            return Ok(None);
        };
        view.provider_available(self.component())?;
        let entries = view.imports.named::<S>(&view.bindings);
        let Ok(i) = entries.binary_search_by(|key| key.name.cmp(&Some(name))) else {
            return Ok(None);
        };
        let key = entries[i];
        if !self.discoverable::<S>(key) || !self.bindings.ready(key) {
            return Ok(None);
        }
        self.get_named::<S>(key.name.expect("named discovery"))
    }
}
