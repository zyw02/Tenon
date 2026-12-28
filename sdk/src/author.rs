#![forbid(unsafe_code)]
//! The build driver exposes this facade as plugin_sdk to plugin sources.
//! The host and shared contract packages only link the underlying SDK.
pub use plugin_entry::author_plugin as plugin;
pub use plugin_entry::{config, event, service};
pub use plugin_image_sdk::*;
// The image SDK (sdk/src/image.rs) exports plugin_abi's image_event and
// image_service generators. Never route these aliases through the public
// plugin_entry attributes above: they expand to __event and __service.
#[doc(hidden)]
pub use plugin_image_sdk::{event as __event, service as __service};
pub use serde_json::{self, json};

#[doc(hidden)]
pub trait __Provided {
    type Service;
}

// Cargo dependencies compiled by a plugin can have a different crate
// identity. The SDK's JSON constructor must produce the ABI's exact Value.
const _: fn(serde_json::Value) -> Value = |value| value;

pub mod prelude {
    pub use crate::{config, event, plugin, service};
    pub use plugin_image_sdk::prelude::*;
}

// Named functions need no macro-visible definition. Resolve their arguments
// and result for each invocation lifetime, including futures borrowing input.
#[doc(hidden)]
pub mod __callback {
    use super::{
        Call, Cleanup, Ctx, Dependencies, Event, Fiber, PluginConfig, Result, ServiceFuture, Setup,
        StartResult,
        events::{Input, Output},
    };
    use std::sync::Arc;

    // Resolve the return type in the generated listener, where Rust knows
    // whether the callback has already boxed its future. In that case the
    // inherent method wins over the generic Future adapter.
    pub struct Reply<R>(R);
    impl<'a, T> Reply<ServiceFuture<'a, T>> {
        pub fn into_response(self) -> ServiceFuture<'a, T> {
            self.0
        }
    }
    pub trait Response<T> {
        fn into_response(self) -> T;
    }
    impl<T> Response<Result<T>> for Reply<Result<T>> {
        fn into_response(self) -> Result<T> {
            self.0
        }
    }
    impl<'a, T, F: Future<Output = T> + Send + 'a> Response<ServiceFuture<'a, T>> for Reply<F> {
        fn into_response(self) -> ServiceFuture<'a, T> {
            Box::pin(self.0)
        }
    }

    #[diagnostic::on_unimplemented(
        message = "callback signature or result does not match event `{E}`",
        note = "use (), (&payload) or (&Ctx<'_, Call>, &payload), with async fn for async events"
    )]
    pub trait Listener<'a, E: Event, const ARITY: u8, R> {
        fn call(&self, ctx: &'a Ctx<'a, Call>, input: &'a Input<'a, E>) -> Reply<R>;
    }

    impl<'a, E: Event, F, R> Listener<'a, E, 0, R> for F
    where
        F: Fn() -> R,
        Reply<R>: Response<Output<'a, E>>,
    {
        fn call(&self, _: &'a Ctx<'a, Call>, _: &'a Input<'a, E>) -> Reply<R> {
            Reply(self())
        }
    }

    impl<'a, E: Event, F, R> Listener<'a, E, 1, R> for F
    where
        F: Fn(&'a Input<'a, E>) -> R,
        Reply<R>: Response<Output<'a, E>>,
    {
        fn call(&self, _: &'a Ctx<'a, Call>, input: &'a Input<'a, E>) -> Reply<R> {
            Reply(self(input))
        }
    }

    impl<'a, E: Event, F, R> Listener<'a, E, 2, R> for F
    where
        F: Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> R,
        Reply<R>: Response<Output<'a, E>>,
    {
        fn call(&self, ctx: &'a Ctx<'a, Call>, input: &'a Input<'a, E>) -> Reply<R> {
            Reply(self(ctx, input))
        }
    }

    // Async setup and cleanup each own their context. Setup can repeat
    // (invoke &F), while cleanup may consume its captures (invoke F).
    pub struct Immediate<const N: u8>;
    pub struct Async<const N: u8>;

    #[diagnostic::on_unimplemented(
        message = "invalid callback for `{P}`",
        note = "borrow the context for a synchronous function, or take it by value for async fn"
    )]
    pub trait Task<'a, P, C, Kind> {
        fn run(self, ctx: Ctx<'a, P>, config: C) -> ServiceFuture<'a, StartResult>;
    }
    impl<'a, P, C, F, R> Task<'a, P, C, Async<0>> for F
    where
        F: FnOnce() -> R,
        R: Future<Output = StartResult> + Send + 'a,
    {
        fn run(self, _: Ctx<'a, P>, _: C) -> ServiceFuture<'a, StartResult> {
            Box::pin(self())
        }
    }
    impl<'a, P, C, F, R> Task<'a, P, C, Async<1>> for F
    where
        F: FnOnce(Ctx<'a, P>) -> R,
        R: Future<Output = StartResult> + Send + 'a,
    {
        fn run(self, ctx: Ctx<'a, P>, _: C) -> ServiceFuture<'a, StartResult> {
            Box::pin(self(ctx))
        }
    }
    impl<'a, C, F, R> Task<'a, Setup, Arc<C>, Async<2>> for F
    where
        F: FnOnce(Ctx<'a, Setup>, Arc<C>) -> R,
        R: Future<Output = StartResult> + Send + 'a,
    {
        fn run(self, ctx: Ctx<'a, Setup>, config: Arc<C>) -> ServiceFuture<'a, StartResult> {
            Box::pin(self(ctx, config))
        }
    }
    impl<'a, F> Task<'a, Cleanup, (), Immediate<0>> for F
    where
        F: FnOnce() -> StartResult + Send + 'static,
    {
        fn run(self, _: Ctx<'a, Cleanup>, _: ()) -> ServiceFuture<'a, StartResult> {
            Box::pin(async move { self() })
        }
    }
    impl<'a, F> Task<'a, Cleanup, (), Immediate<1>> for F
    where
        F: FnOnce(&Ctx<'_, Cleanup>) -> StartResult + Send + 'static,
    {
        fn run(self, ctx: Ctx<'a, Cleanup>, _: ()) -> ServiceFuture<'a, StartResult> {
            Box::pin(async move { self(&ctx) })
        }
    }

    // Keep synchronous children on the synchronous mount path. Setup can
    // mount immediately; Call returns the existing future without boxing it.
    macro_rules! mounts {
        ($name:ident, $phase:ty, ($($mutable:tt)*), $out:ty) => {
            #[diagnostic::on_unimplemented(
                message = "invalid plugin callback",
                note = "use &mut Ctx<'_, Setup> and optional &config, or Ctx<'_, Setup> and optional Arc<config> for async fn"
            )]
            pub trait $name<C, F, Kind> {
                fn __sdk_mount<D: Dependencies>(&$($mutable)* self, config: PluginConfig<C>, f: F) -> $out;
            }
            impl<C, F> $name<C, F, Immediate<0>> for Ctx<'_, $phase>
            where
                C: Send + Sync + 'static,
                F: Fn() -> StartResult + Send + Sync + 'static,
            {
                fn __sdk_mount<D: Dependencies>(&$($mutable)* self, config: PluginConfig<C>, f: F) -> $out {
                    self.inject_configured::<D, C>(config, move |_, _| f())
                }
            }
            impl<C, F> $name<C, F, Immediate<1>> for Ctx<'_, $phase>
            where
                C: Send + Sync + 'static,
                F: Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
            {
                fn __sdk_mount<D: Dependencies>(&$($mutable)* self, config: PluginConfig<C>, f: F) -> $out {
                    self.inject_configured::<D, C>(config, move |ctx, _| f(ctx))
                }
            }
            impl<C, F> $name<C, F, Immediate<2>> for Ctx<'_, $phase>
            where
                C: Send + Sync + 'static,
                F: Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
            {
                fn __sdk_mount<D: Dependencies>(&$($mutable)* self, config: PluginConfig<C>, f: F) -> $out {
                    self.inject_configured::<D, C>(config, f)
                }
            }
            impl<C, F, const N: u8> $name<C, F, Async<N>> for Ctx<'_, $phase>
            where
                C: Send + Sync + 'static,
                F: Send + Sync + 'static,
                for<'a, 'b> &'b F: Task<'a, Setup, Arc<C>, Async<N>>,
            {
                fn __sdk_mount<D: Dependencies>(&$($mutable)* self, config: PluginConfig<C>, f: F) -> $out {
                    self.inject_configured_async::<D, C>(config, move |ctx, c| (&f).run(ctx, c))
                }
            }
        };
    }
    mounts!(SetupMount, Setup, (mut), Result<Fiber>);
    mounts!(
        CallMount,
        Call,
        (),
        impl Future<Output = Result<Fiber>> + Send
    );
}
