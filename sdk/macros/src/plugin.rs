use crate::calls;
use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    Error, FnArg, Ident, Item, ItemFn, LitStr, Pat, Path, Token, Type, parenthesized, parse_quote,
    punctuated::Punctuated,
};

pub fn expand(
    args: TokenStream,
    item: Item,
    image: bool,
    sdk: &syn::Ident,
) -> syn::Result<TokenStream> {
    match item {
        Item::Fn(entry) => expand_entry(args, entry, image, sdk, Vec::new()),
        Item::Mod(mut module) if image => {
            let Some((_, items)) = &mut module.content else {
                return Err(Error::new_spanned(module, "expected inline plugin module"));
            };
            let index = items
                .iter()
                .position(|i| matches!(i, Item::Fn(f) if f.sig.ident == "apply"))
                .ok_or_else(|| Error::new_spanned(&module.ident, "missing fn apply"))?;
            let Item::Fn(entry) = items.remove(index) else {
                unreachable!()
            };
            let mut extra = Vec::new();
            for item in items.iter_mut() {
                match item {
                    Item::Impl(block)
                        if !conditional(&block.attrs) && block.generics.params.is_empty() =>
                    {
                        for method in &mut block.items {
                            if let syn::ImplItem::Fn(f) = method
                                && !conditional(&f.attrs)
                            {
                                scan_helper(&f.sig, &mut f.block, &mut extra);
                            }
                        }
                    }
                    Item::Fn(f) if !conditional(&f.attrs) => {
                        scan_helper(&f.sig, &mut f.block, &mut extra)
                    }
                    _ => {}
                }
            }
            items.insert(
                index,
                Item::Verbatim(expand_entry(args, entry, true, sdk, extra)?),
            );
            Ok(quote!(#module))
        }
        other => Err(Error::new_spanned(other, "expected fn apply")),
    }
}

fn expand_entry(
    args: TokenStream,
    mut entry: ItemFn,
    image: bool,
    sdk: &Ident,
    extra: Vec<TokenStream>,
) -> syn::Result<TokenStream> {
    use syn::parse::Parser;
    let mut name: Option<LitStr> = None;
    let mut declarations = Vec::new();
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
    let mut inferred = Vec::new();
    if image {
        prepare(&mut entry, sdk, &mut inferred)?;
        inferred.extend(extra);
    }
    let sig = &entry.sig;
    let name = match name {
        Some(name) => quote!(#name),
        None if image => {
            quote!(::core::option_env!("PLUGIN_BUILD_NAME").unwrap_or(::core::module_path!()))
        }
        None => return Err(Error::new_spanned(sig, "missing plugin name")),
    };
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
        return Ok(quote! {
            #entry
            pub fn plugin_manifest() -> ::#sdk::services::Description {
                let __sdk_manifest = ::#sdk::services::Description::new(#name) #(#declarations)*;
                #(#inferred)*
                __sdk_manifest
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

// Only inspect syntax inside the annotated item. In particular, never read
// sibling files, execute apply, or infer public exports from a child scope.
pub(crate) fn conditional(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
}

fn prepare(entry: &mut ItemFn, sdk: &Ident, inferred: &mut Vec<TokenStream>) -> syn::Result<()> {
    let sig = &mut entry.sig;
    let config = if sig.inputs.len() == 2 {
        sig.inputs.pop().map(|v| v.into_value())
    } else {
        None
    };
    let Some(FnArg::Typed(input)) = sig.inputs.first_mut() else {
        return Err(Error::new_spanned(sig, "expected a setup context"));
    };
    if matches!(*input.ty, Type::Infer(_)) {
        *input.ty = parse_quote!(&mut ::#sdk::Ctx<'_, ::#sdk::Setup>);
    }
    if let Pat::Ident(ctx) = &*input.pat {
        let ident = &ctx.ident;
        calls::expand(&mut entry.block, ident, true, inferred);
        if let Some(FnArg::Typed(config)) = config {
            entry
                .block
                .stmts
                .insert(0, parse_quote!(let #config = #ident.config_as()?;));
        }
    } else if config.is_some() {
        return Err(Error::new_spanned(
            input,
            "typed config needs a named context",
        ));
    }
    if matches!(sig.output, syn::ReturnType::Default) {
        sig.output = parse_quote!(-> ::#sdk::StartResult);
        if !matches!(entry.block.stmts.last(), Some(syn::Stmt::Expr(_, None))) {
            entry.block.stmts.push(syn::Stmt::Expr(
                parse_quote!(::core::result::Result::Ok(())),
                None,
            ));
        }
    }
    Ok(())
}

fn scan_helper(sig: &syn::Signature, body: &mut syn::Block, inferred: &mut Vec<TokenStream>) {
    if !sig.generics.params.is_empty() {
        return;
    }
    for input in &sig.inputs {
        if let FnArg::Typed(arg) = input
            && let Pat::Ident(ctx) = &*arg.pat
            && let Type::Reference(r) = &*arg.ty
            && let Type::Path(p) = &*r.elem
            && p.path.segments.last().is_some_and(|s| s.ident == "Ctx")
        {
            calls::expand(body, &ctx.ident, false, inferred);
        }
    }
}
