//! Normalize only the author's spelling. Keep the shared contract generators
//! responsible for validation, signatures and all image metadata.
use crate::binding;
use proc_macro2::TokenStream;
use quote::quote;
use syn::{LitStr, Token, Type, parse::ParseStream, parse::Parser};

pub(super) enum Kind {
    Service,
    Event,
}

impl Kind {
    pub(super) fn expand(self, args: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
        let (field, backend) = match self {
            Self::Service => (quote!(key), quote!(::plugin_sdk::__service)),
            Self::Event => (quote!(topic), quote!(::plugin_sdk::__event)),
        };
        // A Rust rename must never silently rename a public contract.
        let mut prefix = TokenStream::new();
        let options = |input: ParseStream| {
            if input.peek(LitStr) {
                let name = input.parse::<LitStr>()?;
                prefix.extend(quote!(#field = #name,));
                if !input.is_empty() {
                    input.parse::<Token![,]>()?;
                }
            }
            input.parse::<TokenStream>()
        };
        let options = options.parse2(args)?;
        let (mut version, mut dispatch, mut payload) = (false, false, false);
        syn::meta::parser(|meta| {
            version |= meta.path.is_ident("version");
            dispatch |= meta.path.is_ident("dispatch");
            payload |= meta.path.is_ident("payload");
            if meta.input.peek(Token![=]) {
                // Types may contain commas or identifiers named like options.
                if meta.path.is_ident("payload") || meta.path.is_ident("result") {
                    meta.value()?.parse::<Type>()?;
                } else {
                    meta.value()?.parse::<syn::Lit>()?;
                }
            }
            Ok(())
        })
        .parse2(options.clone())?;
        if !version {
            prefix.extend(quote!(version = "1.0",));
        }
        if matches!(self, Self::Event) {
            if !dispatch {
                prefix.extend(quote!(dispatch = "emit",));
            }
            if !payload {
                prefix.extend(quote!(payload = (),));
            }
        }
        let attribute = quote!(#[#backend(#prefix #options)]);
        if matches!(self, Self::Service)
            && let Ok(block) = syn::parse2::<syn::ItemImpl>(item.clone())
        {
            return binding::expand(block, attribute);
        }
        Ok(quote!(#attribute #item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorthand_keeps_the_exact_explicit_contract() {
        let item = quote!(
            pub trait Reader {}
        );
        let service = |args| {
            Kind::Service
                .expand(args, item.clone())
                .unwrap()
                .to_string()
        };
        assert_eq!(
            service(quote!("store.reader", accessor = "read", wire)),
            service(quote!(
                key = "store.reader",
                version = "1.0",
                accessor = "read",
                wire
            ))
        );
        let item = quote!(
            pub struct Ready;
        );
        let event = |args| Kind::Event.expand(args, item.clone()).unwrap().to_string();
        assert_eq!(
            event(quote!("store/ready")),
            event(quote!(
                topic = "store/ready",
                version = "1.0",
                dispatch = "emit",
                payload = (),
            ))
        );
        assert_eq!(
            event(
                quote!("lookup", dispatch = "serial", payload = Map<version, String>, result = bool)
            ),
            event(
                quote!(topic = "lookup", version = "1.0", dispatch = "serial", payload = Map<version, String>, result = bool)
            )
        );
    }

    #[test]
    fn explicit_options_reach_the_existing_validator_unchanged() {
        let options = quote!(
            topic = "store/filter",
            version = "2.4",
            dispatch = "waterfall",
            asynchronous = true,
            payload = String,
            result = u32,
            wire
        );
        let item = quote!(
            pub struct Filter;
        );
        assert_eq!(
            Kind::Event
                .expand(options.clone(), item.clone())
                .unwrap()
                .to_string(),
            quote!(#[::plugin_sdk::__event(#options)] #item).to_string()
        );
        // A second key must still be rejected by the backend, not overwritten.
        let args = quote!("first", key = "second", version = "2.1");
        let item = quote!(
            pub trait Reader {}
        );
        assert_eq!(
            Kind::Service.expand(args, item.clone()).unwrap().to_string(),
            quote!(#[::plugin_sdk::__service(key = "first", key = "second", version = "2.1")] #item).to_string()
        );
    }
}
