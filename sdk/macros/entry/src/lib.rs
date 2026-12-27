#![forbid(unsafe_code)]
//! Plugin entry syntax is a compiler input. The shared runtime and service
//! contract generators do not depend on the way an author writes a callback.
use proc_macro::TokenStream;

mod calls;
mod contracts;
mod plugin;

/// Declare a service by its stable key. The default version is 1.0.
#[proc_macro_attribute]
pub fn service(args: TokenStream, item: TokenStream) -> TokenStream {
    contracts::Kind::Service
        .expand(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Declare an event by topic. The default is an emit notification with no payload, version 1.0.
#[proc_macro_attribute]
pub fn event(args: TokenStream, item: TokenStream) -> TokenStream {
    contracts::Kind::Event
        .expand(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive configuration deserialization using the SDK's Serde.
/// Optional arguments are Serde container attributes, e.g. `#[config(deny_unknown_fields)]`.
#[proc_macro_attribute]
pub fn config(args: TokenStream, item: TokenStream) -> TokenStream {
    let args = proc_macro2::TokenStream::from(args);
    let item = proc_macro2::TokenStream::from(item);
    quote::quote! {
        #[derive(::plugin_sdk::serde::Deserialize)]
        #[serde(crate = "::plugin_sdk::serde", #args)]
        #item
    }
    .into()
}

fn expand(args: TokenStream, item: TokenStream, image: bool) -> TokenStream {
    let entry = syn::parse_macro_input!(item as syn::Item);
    plugin::expand(args.into(), entry, image, &syn::parse_quote!(plugin_sdk))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Generate the declaration and the resident entry point from a single apply.
#[proc_macro_attribute]
pub fn plugin(args: TokenStream, item: TokenStream) -> TokenStream {
    expand(args, item, false)
}

/// Generate the declaration and the dynamic plugin entry point.
#[proc_macro_attribute]
pub fn image_plugin(args: TokenStream, item: TokenStream) -> TokenStream {
    expand(args, item, true)
}
