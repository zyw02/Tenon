//! Both plugin targets resolve service names and contract markers through get.
//! No allocation or string matching is added to a typed lookup.
use crate::{Call, Ctx};
#[cfg(not(plugin_image))]
use kernel::{CallError as TypedError, ClientService as Typed};
#[cfg(plugin_image)]
use plugin_abi::services::Contract as Typed;
#[cfg(plugin_image)]
type TypedError = String;

/// Look up a service in the caller's current scope. Pass a generated marker
/// for a typed client or a service name for an invocation-scoped wire client.
/// The prelude imports this trait in both build modes.
pub trait Get: Sized {
    #[inline]
    fn get<'a, K: Key<'a, Self, Kind>, Kind>(
        &'a self,
        key: K,
    ) -> Result<Option<K::Client>, K::Error> {
        key.resolve(self)
    }
}

// Distinct inferred kinds keep native and ABI contract traits disjoint from
// string implementations without making the plugin declare a wrapper type.
#[doc(hidden)]
pub trait Key<'a, C, Kind> {
    type Client;
    type Error;
    fn resolve(self, ctx: &'a C) -> Result<Option<Self::Client>, Self::Error>;
}
pub enum Marker {}
macro_rules! typed {
    ($phase:ty) => {
        impl Get for Ctx<'_, $phase> {}
        impl<'a, S: Typed> Key<'a, Ctx<'_, $phase>, Marker> for S {
            type Client = S::Client<'a>;
            type Error = TypedError;
            #[inline]
            fn resolve(
                self,
                ctx: &'a Ctx<'_, $phase>,
            ) -> Result<Option<S::Client<'a>>, TypedError> {
                crate::compat::Get::get::<S>(ctx)
            }
        }
    };
}
typed!(Call);
typed!(crate::Setup);
typed!(crate::Cleanup);

#[cfg(any(plugin_image, feature = "wire"))]
mod names {
    use super::*;
    use crate::discovery::{self, DynamicService};
    pub enum Name {}

    impl<'a, K: AsRef<str>> Key<'a, Ctx<'_, crate::Setup>, Name> for K {
        type Client = DynamicService<'a>;
        #[cfg(plugin_image)]
        type Error = String;
        #[cfg(not(plugin_image))]
        type Error = crate::ComponentError;
        fn resolve(
            self,
            ctx: &'a Ctx<'_, crate::Setup>,
        ) -> crate::Result<Option<DynamicService<'a>>> {
            discovery::resolve_startup(ctx, self.as_ref())
        }
    }
    impl<'a, K: AsRef<str>> Key<'a, Ctx<'_, Call>, Name> for K {
        type Client = DynamicService<'a>;
        #[cfg(plugin_image)]
        type Error = String;
        #[cfg(not(plugin_image))]
        type Error = crate::ComponentError;
        fn resolve(self, ctx: &'a Ctx<'_, Call>) -> crate::Result<Option<DynamicService<'a>>> {
            discovery::resolve(ctx, self.as_ref())
        }
    }
}
