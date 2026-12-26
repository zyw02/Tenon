use crate::calls::{self, Binding};
use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    Error, FnArg, Ident, Item, ItemFn, LitStr, Pat, Path, Token, Type, parenthesized, parse_quote,
    punctuated::Punctuated,
};

pub(super) fn check_binding(alias: &LitStr) -> syn::Result<()> {
    let text = alias.value();
    if text.len() > 128
        || !text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(Error::new(
            alias.span(),
            "invalid service binding name: start with a letter and use up to 128 ASCII letters, digits, '.', '_' or '-'",
        ));
    }
    Ok(())
}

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
            let roots = sdk_roots(items, sdk);
            let mut extra = Vec::new();
            for item in items.iter_mut() {
                match item {
                    Item::Impl(block) if block.generics.params.is_empty() => {
                        let start = extra.len();
                        for method in &mut block.items {
                            if let syn::ImplItem::Fn(f) = method {
                                scan_helper(&f.sig, &mut f.block, &f.attrs, &roots, &mut extra);
                            }
                        }
                        calls::guard(&mut extra, start, &block.attrs);
                    }
                    Item::Fn(f) => scan_helper(&f.sig, &mut f.block, &f.attrs, &roots, &mut extra),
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
            check_binding(&alias)?;
            if !body.is_empty() {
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
        // Reload compares descriptors exactly. Sort only inferred topics,
        // preserving the explicit prefix and the callback order in apply.
        return Ok(quote! {
            #entry
            pub fn plugin_manifest() -> ::#sdk::services::Description {
                let __sdk_manifest = ::#sdk::services::Description::new(#name) #(#declarations)*;
                let __sdk_emits = __sdk_manifest.emits.len();
                let __sdk_observes = __sdk_manifest.observes.len();
                let __sdk_hooks = __sdk_manifest.hooks.len();
                #(#inferred)*
                let mut __sdk_manifest = __sdk_manifest;
                for __sdk_events in [
                    &mut __sdk_manifest.emits[__sdk_emits..],
                    &mut __sdk_manifest.observes[__sdk_observes..],
                    &mut __sdk_manifest.hooks[__sdk_hooks..],
                ] {
                    __sdk_events.sort_by(|__sdk_a, __sdk_b| __sdk_a.topic.cmp(&__sdk_b.topic));
                }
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
        if let Some(FnArg::Typed(config)) = config {
            entry
                .block
                .stmts
                .insert(0, parse_quote!(let #config = #ident.config_as()?;));
        }
        calls::expand(&mut entry.block, [(ident.clone(), Binding::Root)], inferred);
    } else if config.is_some() {
        return Err(Error::new_spanned(
            input,
            "typed config needs a named context",
        ));
    }
    if matches!(sig.output, syn::ReturnType::Default) {
        sig.output = parse_quote!(-> ::#sdk::StartResult);
        if ends_in_statements(&entry.block) {
            entry.block.stmts.push(syn::Stmt::Expr(
                parse_quote!(::core::result::Result::Ok(())),
                None,
            ));
        }
    }
    Ok(())
}

// A cfg block or a group of conditional registrations can itself be the
// last statement. Leave potential Result values (including labeled breaks)
// untouched so an error can never be converted into a successful startup.
fn ends_in_statements(block: &syn::Block) -> bool {
    fn statement(expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::ForLoop(_) | syn::Expr::While(_) => true,
            syn::Expr::Block(b) => b.label.is_none() && ends_in_statements(&b.block),
            syn::Expr::If(i) => match &i.else_branch {
                None => true,
                Some((_, other)) => ends_in_statements(&i.then_branch) && statement(other),
            },
            _ => false,
        }
    }
    match block.stmts.last() {
        Some(syn::Stmt::Expr(expr, None)) => statement(expr),
        _ => true,
    }
}

// Only aliases visible in the annotated module can identify a qualified
// SDK path. An unrelated crate can export a type named Ctx too.
fn sdk_roots(items: &[Item], sdk: &Ident) -> Vec<Ident> {
    fn aliases(tree: &syn::UseTree, source: &str, roots: &mut Vec<Ident>) {
        match tree {
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    aliases(item, source, roots);
                }
            }
            syn::UseTree::Path(p) if p.ident == source => aliases(&p.tree, "self", roots),
            syn::UseTree::Rename(r) if r.ident == source => roots.push(r.rename.clone()),
            _ => {}
        }
    }
    let mut roots = vec![sdk.clone()];
    let name = sdk.to_string();
    for item in items {
        match item {
            Item::Use(import) if !calls::conditional(&import.attrs) => {
                aliases(&import.tree, &name, &mut roots);
            }
            Item::ExternCrate(import)
                if import.ident == *sdk && !calls::conditional(&import.attrs) =>
            {
                if let Some((_, name)) = &import.rename {
                    roots.push(name.clone());
                }
            }
            _ => {}
        }
    }
    roots
}

fn is_context(ty: &Type, roots: &[Ident]) -> bool {
    let Type::Reference(r) = ty else { return false };
    let Type::Path(p) = &*r.elem else {
        return false;
    };
    if p.qself.is_some() || !p.path.segments.last().is_some_and(|s| s.ident == "Ctx") {
        return false;
    }
    let path = &p.path.segments;
    path.len() == 1 || roots.contains(&path[0].ident)
}

fn scan_helper(
    sig: &syn::Signature,
    body: &mut syn::Block,
    attrs: &[syn::Attribute],
    roots: &[Ident],
    inferred: &mut Vec<TokenStream>,
) {
    if !sig.generics.params.is_empty() {
        return;
    }
    let arguments = sig.inputs.iter().filter_map(|input| {
        if let FnArg::Typed(arg) = input
            && let Pat::Ident(ctx) = &*arg.pat
        {
            let kind = if is_context(&arg.ty, roots) {
                Binding::View
            } else {
                Binding::Other
            };
            Some((ctx.ident.clone(), kind))
        } else {
            None
        }
    });
    let start = inferred.len();
    calls::expand(body, arguments, inferred);
    calls::guard(inferred, start, attrs);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_blocks_accept_statements_without_discarding_results() {
        fn expanded(tail: TokenStream) -> usize {
            let mut entry = parse_quote!(fn apply(ctx: _) { #tail });
            prepare(&mut entry, &parse_quote!(plugin_sdk), &mut vec![]).unwrap();
            entry.block.stmts.len()
        }
        assert_eq!(
            expanded(quote!(
                #[cfg(all())]
                {
                    register()?;
                }
            )),
            2
        );
        assert_eq!(
            expanded(quote!(if a {
                one()?;
            } else {
                two()?;
            })),
            2
        );
        assert_eq!(expanded(quote!({ Err(failure) })), 1);
        assert_eq!(expanded(quote!(if a { Ok(()) } else { Err(failure) })), 1);
        assert_eq!(
            expanded(quote!('setup: {
                break 'setup Err(failure);
            })),
            1
        );
    }

    #[test]
    fn conditional_locals_cannot_change_the_grant_by_source_order() {
        let mut block = parse_quote!({
            let bus = Local;
            #[cfg(any())]
            let bus = ctx;
            bus.emit::<Hidden>(&id);
            #[cfg(all())]
            let (ctx, _) = (Local, 0);
            ctx.on::<Hidden>(|_| Ok(()));
        });
        let mut inferred = vec![];
        calls::expand(
            &mut block,
            [(parse_quote!(ctx), Binding::Root)],
            &mut inferred,
        );
        assert_eq!(inferred.len(), 2);
        for entry in inferred {
            let entry = entry.to_string();
            assert!(entry.contains("conditional binding"), "{entry}");
            assert!(!entry.contains("infer_"), "{entry}");
        }
    }

    #[test]
    fn cfg_scoped_binding_and_fields_keep_their_own_declarations() {
        let mut block = parse_quote!({
            let _ = State {
                #[cfg(any())]
                active: ctx.emit::<Hidden>(&id)?,
            };
            #[cfg(all())]
            {
                let ctx = Local;
                ctx.on::<NotAnEvent>(|_, _| ());
            }
            ctx.on::<Visible>(|| Ok(()))?;
        });
        let mut inferred = vec![];
        calls::expand(
            &mut block,
            [(parse_quote!(ctx), Binding::Root)],
            &mut inferred,
        );
        assert_eq!(inferred.len(), 2);
        assert!(inferred[0].to_string().contains("cfg (any ())"));
        assert!(inferred[1].to_string().contains("Visible"));
    }

    #[test]
    fn a_qualified_ctx_must_come_from_the_sdk_or_its_visible_alias() {
        let module = parse_quote! {
            mod plugin {
                use plugin_sdk::{self as api, prelude::*};
                fn apply(ctx: _) {}
                fn helper(ctx: &api::Ctx<'_, Call>, other: &other::Ctx) {
                    ctx.on::<Visible>(|ctx, id| ctx.emit::<Reply>(id));
                    other.on::<Hidden>(|_, _| ());
                    other.subscribe::<Hidden>();
                    other.emit::<Hidden>(&0);
                }
                fn register(ctx: &plugin_sdk::prelude::Ctx<'_, Call>) {
                    ctx.on::<Other>(|| Ok(()));
                }
            }
        };
        let expanded = expand(quote!(), module, true, &parse_quote!(plugin_sdk))
            .unwrap()
            .to_string();
        assert_eq!(expanded.matches("infer_listener").count(), 2);
        assert_eq!(expanded.matches("infer_emitter").count(), 1);
        assert_eq!(expanded.matches("on_with_ctx").count(), 1);
    }

    #[test]
    fn infer_properties_only_on_the_public_entry_context() {
        let mut block = parse_quote!({
            ctx.accessor::<Public>(read)?;
            ctx.accessor_with_handle::<Writable>(write)?;
            let mut local = ctx.isolate::<Private>(Some(label));
            local.accessor::<Private>(read)?;
            ctx.plugin(|child| child.accessor::<Nested>(read))?;
        });
        let ctx: Ident = parse_quote!(ctx);
        let mut inferred = vec![];
        calls::expand(&mut block, [(ctx, Binding::Root)], &mut inferred);
        assert_eq!(inferred.len(), 2);
        for (item, name) in inferred.iter().zip(["Public", "Writable"]) {
            let item = item.to_string();
            assert!(
                item.contains("infer_provider") && item.contains(name),
                "{item}"
            );
        }
    }

    #[test]
    fn invalid_inferred_names_fail_at_the_literal_before_describing_an_image() {
        for call in [
            quote!(ctx.provide_named::<Api>("bad name", value)),
            quote!(ctx.provide_named_with_handle::<Api>("0", value)),
            quote!(ctx.provide_factory::<Api>(Some("name#other"), build)),
        ] {
            let mut block = parse_quote!({ #call?; });
            let ctx: Ident = parse_quote!(ctx);
            let mut inferred = vec![];
            calls::expand(&mut block, [(ctx, Binding::Root)], &mut inferred);
            assert_eq!(inferred.len(), 1);
            assert!(
                inferred[0]
                    .to_string()
                    .contains("invalid service binding name")
            );
        }
    }
}
