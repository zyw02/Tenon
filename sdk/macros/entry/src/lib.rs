#![forbid(unsafe_code)]
//! Plugin entry syntax is a compiler input. The shared runtime and service
//! contract generators do not depend on the way an author writes a callback.
use proc_macro::TokenStream;

mod calls;
mod plugin;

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
