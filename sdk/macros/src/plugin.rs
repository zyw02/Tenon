use proc_macro2::TokenStream;
use quote::quote;
use syn::{Error, ItemFn, LitStr, Path, Token, parenthesized, punctuated::Punctuated};

pub fn expand(
    args: TokenStream,
    entry: ItemFn,
    image: bool,
    sdk: &syn::Ident,
) -> syn::Result<TokenStream> {
    use syn::parse::Parser;
    let mut name: Option<LitStr> = None;
    let mut declarations = Vec::new();
    let mut services = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let parser = syn::meta::parser(|meta| {
        let key = meta
            .path
            .get_ident()
            .ok_or_else(|| meta.error("expected a plugin field"))?;
        let named = matches!(
            key.to_string().as_str(),
            "provide_named" | "inject_named" | "optional_named" | "uses_group"
        );
        if !seen.insert(key.to_string()) && key != "hook_phase" && !named {
            return Err(meta.error("duplicate plugin field"));
        }
        if key == "name" {
            let value = meta.value()?.parse::<LitStr>()?;
            if value.value().trim().is_empty() {
                return Err(meta.error("plugin name cannot be empty"));
            }
            name = Some(value);
            return Ok(());
        }
        if key == "scheduling" {
            let policy: syn::Expr = meta.value()?.parse()?;
            declarations.push(quote!(.scheduling(#policy)));
            return Ok(());
        }
        if named {
            let body;
            parenthesized!(body in meta.input);
            let path: Path = body.parse()?;
            body.parse::<Token![,]>()?;
            let alias: LitStr = body.parse()?;
            let text = alias.value();
            if !body.is_empty()
                || text.len() > 128
                || !text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                || !text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err(meta.error("expected service type and a valid binding name"));
            }
            if image {
                services.push(path.clone());
                declarations.push(quote!(.#key::<#path>(#alias)));
            } else {
                let method = if key == "optional_named" {
                    quote!(uses_optional_named)
                } else {
                    quote!(#key)
                };
                declarations
                    .push(quote!(.#method::<#path>(#alias, <#path as ::#sdk::Contract>::MINOR)));
            }
            return Ok(());
        }
        if key == "hook_phase" {
            let body;
            parenthesized!(body in meta.input);
            let path: Path = body.parse()?;
            body.parse::<Token![,]>()?;
            let phase: LitStr = body.parse()?;
            if !body.is_empty() || phase.value().trim().is_empty() {
                return Err(body.error("expected hook_phase(Topic, \"phase\")"));
            }
            declarations.push(quote!(.hook_phase::<#path>(#phase)));
            return Ok(());
        }
        let method = match key.to_string().as_str() {
            "inject" | "provide" | "emits" | "observes" | "hooks" => quote!(#key),
            "optional" => quote!(uses_optional),
            _ => {
                return Err(
                    meta.error("expected name, provide, inject, optional, provide_named, inject_named, optional_named, uses_group, emits, observes, hooks, hook_phase or scheduling")
                );
            }
        };
        let body;
        parenthesized!(body in meta.input);
        let paths = Punctuated::<Path, Token![,]>::parse_terminated(&body)?;
        if paths.is_empty() {
            return Err(body.error("expected at least one contract"));
        }
        for path in paths {
            if image {
                if key == "provide" || key == "inject" || key == "optional" {
                    services.push(path.clone());
                }
                declarations.push(quote!(.#key::<#path>()));
                continue;
            }
            let version = (key != "emits" && key != "observes" && key != "hooks")
                .then(|| quote!(<#path as ::#sdk::Contract>::MINOR));
            declarations.push(quote!(.#method::<#path>(#version)));
        }
        Ok(())
    });
    parser.parse2(args)?;
    let sig = &entry.sig;
    let name = name.ok_or_else(|| Error::new_spanned(sig, "missing plugin name"))?;
    let apply = &sig.ident;
    if apply != "apply"
        || sig.inputs.len() != 1
        || sig.unsafety.is_some()
        || sig.abi.is_some()
        || !sig.generics.params.is_empty()
        || sig.variadic.is_some()
    {
        return Err(Error::new_spanned(
            sig,
            "expected fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult, optionally async",
        ));
    }
    if image {
        let export = if sig.asyncness.is_some() {
            quote!(::#sdk::export_services!(plugin_manifest, async apply);)
        } else {
            quote!(::#sdk::export_services!(plugin_manifest, apply);)
        };
        let records = crate::image::declared_records(&services, sdk);
        return Ok(quote! {
            #records
            #entry
            pub fn plugin_manifest() -> ::#sdk::services::Description {
                ::#sdk::services::Description::new(#name) #(#declarations)*
            }
            #export
        });
    }
    let register = if sig.asyncness.is_some() {
        quote!(::#sdk::host::register_async(target, plugin_manifest(), |mut ctx| {
            ::std::boxed::Box::pin(async move { #apply(&mut ctx).await })
        }))
    } else {
        quote!(::#sdk::host::register(target, plugin_manifest(), #apply))
    };
    let vis = &entry.vis;
    let wire = (seen.contains("hooks") || seen.contains("hook_phase")).then(|| {
        quote!(
            use ::#sdk::ManifestExt as _;
        )
    });
    Ok(quote! {
        #entry
        /// Metadata only. Does not invoke the plugin.
        #vis fn plugin_manifest() -> ::#sdk::Manifest {
            #wire
            ::#sdk::Manifest::new(#name) #(#declarations)*
        }
        /// Register with an SDK builder or a live installation batch.
        #vis fn register(target: &mut impl ::#sdk::host::PluginRegistry)
            -> ::core::result::Result<(), ::#sdk::host::AssemblyError>
        {
            #register
        }
    })
}
